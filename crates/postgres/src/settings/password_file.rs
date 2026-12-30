//! `~/.pgpass`, or another file with a password in each line: `host:port:database:user:password`. The first four can be `*` for all of them.

use super::{Origin, Password};
use crate::Secret;
use std::{fs, os::unix::fs::MetadataExt, path::{Path, PathBuf}};

pub struct Entry {
    /// Host, port, database and user. `None` stands for any.
    for_whom: [Option<Vec<u8>>; 4],
    password: Password,
}

/// All of its lines, or the path if it's [ignored](super::Settings::ignored_file). If the file isn't there, or a line has another form, that's no error, as in `psql`.
pub fn read(path: PathBuf) -> (Vec<Entry>, Option<PathBuf>) {
    let Ok(about) = fs::metadata(&path) else { return (vec![], None) };
    if !about.is_file() || about.mode() & 0o077 != 0 {
        return (vec![], Some(path));
    }
    let content = fs::read(&path).unwrap_or_default();
    let lines = content.split(|byte| *byte == b'\n').map(|line| line.strip_suffix(b"\r").unwrap_or(line)).filter(|line| !line.starts_with(b"#"));
    (lines.filter_map(|line| entry(line, &path)).collect(), None)
}

fn entry(line: &[u8], path: &Path) -> Option<Entry> {
    let mut parts = parts(line).into_iter();
    let for_whom = [parts.next()?, parts.next()?, parts.next()?, parts.next()?];
    let password = Password { secret: Secret::new(parts.next()??), from: Origin::PasswordFile(path.into()) };
    Some(Entry { for_whom, password })
}

/// What's between the colons, and `None` for a `*`. If a colon, a backslash or a `*` belongs to it, there's another backslash before that.
fn parts(line: &[u8]) -> Vec<Option<Vec<u8>>> {
    let (mut parts, mut part, mut start) = (vec![], vec![], 0);
    let mut bytes = line.iter().copied().enumerate();
    while let Some((at, byte)) = bytes.next() {
        match byte {
            b':' => {
                parts.push((&line[start..at] != b"*").then(|| std::mem::take(&mut part)));
                (part, start) = (vec![], at + 1);
            }
            b'\\' => part.push(bytes.next().map_or(byte, |(_, next)| next)),
            _ => part.push(byte),
        }
    }
    // As a password, it's just that character.
    parts.push(Some(part));
    parts
}

/// The password in the first line that's about this host, port, database and user.
pub fn find(entries: &[Entry], who: [&str; 4]) -> Option<Password> {
    let fits = |entry: &&Entry| entry.for_whom.iter().zip(who).all(|(part, who)| part.as_ref().is_none_or(|part| part == who.as_bytes()));
    entries.iter().find(fits).map(|entry| entry.password.clone()).filter(|password| !password.secret.bytes().is_empty())
}
