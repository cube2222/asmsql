//! How servers have let us in, for the next call: which address has answered, whether it encrypts, and which way of logging in it wanted. That's a file with a line for each server and
//! `sslmode`.
//!
//! **Nobody gains anything by changing this file,** and nobody in between by knowing what's in it. It can only lead to a single attempt before all others, where we don't wait for some answers:
//!
//! - **It goes to an address that the name still has.** So a lookup comes first, as always. Otherwise, whoever has an old address now, or has written another one into the file, could ask for the password.
//! - **Nothing secret is sent early.** With SCRAM, that's only the first message, which has a random number. A password waits until the server asks for it, and then the same rules are checked as
//!   always. Queries only come early if the server lets everybody in, and somebody in between could have claimed that as well. It doesn't happen if `require_auth` or `channel_binding` rule it out.
//! - **Encryption can only start earlier.** If the last connection had none, we still ask for it, as `sslmode` says.
//! - **Everything that the server answers is checked as always.** With SCRAM, it has to offer exactly the same ways as before, and only then it gets a proof that we know the password.
//!
//! If that attempt fails, all others are as if there was no file, and then it's corrected. So at worst, we're slower. If a connection isn't encrypted anymore, there's a warning before we log in, which nobody would
//! get without the file.
//!
//! Certificates aren't in there, although that would save one more round trip with `sslmode=require`. Then a server would get our queries before it has proven that it knows the password, and it would be
//! this file that says who may.

use crate::login::Login;
use std::{
    fmt,
    fs::{self, DirBuilder, OpenOptions},
    io::{self, Write},
    net::IpAddr,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::PathBuf,
    sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}},
};

/// What's above all servers in the file.
const HEADER: &str = "# How PostgreSQL servers have let us in, so that the next connection is faster: host, port, sslmode, address, encryption and login. This file can be removed at any time.\n";

/// If there are more servers, those that haven't changed for the longest time are forgotten.
const MOST_SERVERS: usize = 1000;

/// A server says which ways of logging in it has, so that could be anything.
const LONGEST: usize = 1000;

/// Where to remember servers.
#[derive(Clone)]
pub struct Memory {
    file: PathBuf,
    warn: Arc<dyn Fn(&str) + Send + Sync>,
}

/// Which server it is, and what its settings say about encryption. With others, it could let us in in another way.
#[derive(Clone, Debug)]
pub(crate) struct Remembered {
    pub name: String,
    pub port: u16,
    pub mode: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Encrypted {
    No,
    /// After asking for it.
    Asked,
    /// It can also [start right away](crate::settings::Encryption::is_direct).
    Direct,
}

/// How a server has let us in.
#[derive(Clone, Debug)]
pub(crate) struct Way {
    pub address: IpAddr,
    pub encryption: Encrypted,
    pub login: Login,
}

const ENCRYPTED: [(&str, Encrypted); 3] = [("none", Encrypted::No), ("asked", Encrypted::Asked), ("direct", Encrypted::Direct)];

impl fmt::Display for Remembered {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}\t{}\t{}\t", self.name, self.port, self.mode)
    }
}

impl fmt::Display for Way {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let encryption = ENCRYPTED.iter().find(|(_, encryption)| *encryption == self.encryption).expect("all of them are there").0;
        write!(f, "{}\t{encryption}\t", self.address)?;
        match &self.login {
            Login::None => write!(f, "none"),
            Login::Password => write!(f, "password"),
            Login::Md5 => write!(f, "md5"),
            Login::Scram { offered, .. } => write!(f, "{}", offered.join(",")),
        }
    }
}

impl Way {
    fn read(text: &str) -> Option<Way> {
        let [address, encryption, login] = text.split('\t').collect::<Vec<_>>().try_into().ok()?;
        let login = match login {
            "none" => Login::None,
            "password" => Login::Password,
            "md5" => Login::Md5,
            names => Login::Scram { offered: names.split(',').map(String::from).collect(), salted: None },
        };
        Some(Way { address: address.parse().ok()?, encryption: ENCRYPTED.iter().find(|(name, _)| *name == encryption)?.1, login })
    }
}

/// Six values with tabs in between.
fn is_server(line: &str) -> bool {
    line.matches('\t').count() == 5
}

impl Memory {
    /// `warn` gets a sentence if a server doesn't encrypt anymore.
    pub fn new(file: impl Into<PathBuf>, warn: impl Fn(&str) + Send + Sync + 'static) -> Memory {
        Memory { file: file.into(), warn: Arc::new(warn) }
    }

    /// Without the header, and whatever else isn't a server. A file that isn't there or can't be read is like an empty one.
    fn lines(&self) -> Vec<String> {
        fs::read_to_string(&self.file).unwrap_or_default().lines().filter(|line| is_server(line)).map(String::from).collect()
    }

    pub(crate) fn way(&self, server: &Remembered) -> Option<Way> {
        let start = server.to_string();
        self.lines().iter().find_map(|line| Way::read(line.strip_prefix(&start)?))
    }

    /// That it doesn't encrypt anymore.
    pub(crate) fn warn(&self, Remembered { name, port, .. }: &Remembered) {
        (self.warn)(&format!("the connection to `{name}` on port {port} isn't encrypted, although the last one was. So everybody in between can read it. With `sslmode=require` in its URL, that's an error"));
    }

    /// Writes it down if it's new. If that isn't possible, the next call is as slow as this one.
    pub(crate) fn learn(&self, server: &Remembered, way: &Way) {
        let (start, mut lines) = (server.to_string(), self.lines());
        let line = format!("{start}{way}");
        if lines.contains(&line) || line.len() > LONGEST || line.contains('\n') || !is_server(&line) {
            return;
        }
        lines.retain(|line| !line.starts_with(&start));
        lines.push(line);
        _ = self.write(&lines[lines.len().saturating_sub(MOST_SERVERS)..]);
    }

    /// Others may read or write it at the same time. So it's always a complete one, and the last one counts.
    fn write(&self, lines: &[String]) -> io::Result<()> {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let folder = self.file.parent().ok_or(io::ErrorKind::InvalidInput)?;
        DirBuilder::new().recursive(true).mode(0o700).create(folder)?;
        let new = self.file.with_added_extension(format!("{}-{}", std::process::id(), COUNT.fetch_add(1, Relaxed)));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        let written = file.write_all((HEADER.to_string() + &lines.join("\n") + "\n").as_bytes()).and_then(|()| fs::rename(&new, &self.file));
        if written.is_err() {
            _ = fs::remove_file(new);
        }
        written
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn server(name: &str) -> Remembered {
        Remembered { name: name.into(), port: 5432, mode: "prefer" }
    }

    fn scram(names: &[&str]) -> Login {
        Login::Scram { offered: names.iter().map(|name| name.to_string()).collect(), salted: None }
    }

    fn way(encryption: Encrypted, login: Login) -> Way {
        Way { address: "2001:db8::1".parse().unwrap(), encryption, login }
    }

    #[test]
    fn what_is_in_the_file() {
        let folder = std::env::temp_dir().join(format!("pg-memory-{}", std::process::id()));
        _ = fs::remove_dir_all(&folder);
        let memory = Memory::new(folder.join("new/servers"), |_| {});
        assert!(memory.way(&server("a")).is_none());
        let ways = [
            way(Encrypted::Direct, scram(&["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"])), way(Encrypted::Asked, Login::Password), way(Encrypted::No, Login::None), way(Encrypted::No, Login::Md5),
        ];
        for way in &ways {
            memory.learn(&server("a"), way);
            assert_eq!(memory.way(&server("a")).unwrap().to_string(), way.to_string());
        }
        assert!(memory.way(&server("b")).is_none() && memory.way(&Remembered { mode: "disable", ..server("a") }).is_none());
        memory.learn(&server("b"), &ways[0]);
        assert_eq!(fs::read_to_string(&memory.file).unwrap(), format!("{HEADER}a\t5432\tprefer\t2001:db8::1\tnone\tmd5\nb\t5432\tprefer\t2001:db8::1\tdirect\tSCRAM-SHA-256-PLUS,SCRAM-SHA-256\n"));

        // A server can't write about others.
        for name in ["X\nc\t5432\tprefer\t::1\tnone\tnone", "X\tY", &"X".repeat(2000)] {
            memory.learn(&server("b"), &way(Encrypted::Direct, scram(&[name])));
            assert_eq!(memory.way(&server("b")).unwrap().to_string(), ways[0].to_string());
        }
        for broken in [&b""[..], b"\xff\xfe", b"b\t5432\tprefer", b"b\t5432\tprefer\tsomewhere\tnone\tnone", b"b\t5432\tprefer\t::1\tmaybe\tnone", b"b\t5432\tprefer\t::1\tnone\tnone\tnone"] {
            fs::write(&memory.file, broken).unwrap();
            assert!(memory.way(&server("b")).is_none(), "{broken:?}");
            memory.learn(&server("b"), &ways[2]);
            assert!(memory.way(&server("b")).is_some(), "{broken:?}");
        }

        // Many at the same time. Some can get lost, but what's there is complete.
        thread::scope(|scope| {
            for thread in 0..8 {
                let (memory, way) = (&memory, &ways[0]);
                scope.spawn(move || (0..50).for_each(|number| memory.learn(&server(&format!("{thread}-{number}")), way)));
            }
        });
        let lines = memory.lines();
        assert!(lines.len() > 50 && lines.iter().all(|line| line.split('\t').count() == 6));
        assert_eq!(fs::read_dir(folder.join("new")).unwrap().count(), 1);
        fs::write(&memory.file, (0..MOST_SERVERS).map(|number| format!("{}{}\n", server(&number.to_string()), ways[0])).collect::<String>()).unwrap();
        memory.learn(&server("new"), &ways[0]);
        assert!(memory.lines().len() == MOST_SERVERS && memory.way(&server("0")).is_none() && memory.way(&server("new")).is_some());
        fs::remove_dir_all(folder).unwrap();
    }
}
