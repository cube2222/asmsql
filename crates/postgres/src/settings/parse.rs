//! From a URL and all the other places to [`Settings`].

use super::{Binding, Encryption, Host, Logins, Mode, Origin, PATIENCE, Password, Place, Roots, Settings, TlsVersions, Wanted, password_file, service, wrong};
use crate::{Environment, Result, Secret};
use std::{collections::BTreeMap, ffi::OsStr, net::IpAddr, os::unix::ffi::OsStrExt, path::PathBuf, time::Duration};

const PORT: u16 = 5432;

/// What we do with a setting of libpq.
#[derive(Clone, Copy, PartialEq)]
enum Use {
    Yes,
    /// It makes no difference here, and nothing gets worse without it.
    Left,
    /// It can't work.
    No,
    /// Without it, a connection would be less safe than somebody wants it to be. So it's an error in variables as well.
    Unsafe,
}

/// All of them, with the variables that they can come from.
const KEYWORDS: &[(&str, &str, Use)] = &[
    ("host", "PGHOST", Use::Yes),
    ("hostaddr", "PGHOSTADDR", Use::Yes),
    ("port", "PGPORT", Use::Yes),
    ("dbname", "PGDATABASE", Use::Yes),
    ("user", "PGUSER", Use::Yes),
    ("password", "PGPASSWORD", Use::Yes),
    ("passfile", "PGPASSFILE", Use::Yes),
    ("service", "PGSERVICE", Use::Yes),
    ("servicefile", "PGSERVICEFILE", Use::Yes),
    ("require_auth", "PGREQUIREAUTH", Use::Yes),
    ("channel_binding", "PGCHANNELBINDING", Use::Yes),
    ("connect_timeout", "PGCONNECT_TIMEOUT", Use::Yes),
    ("options", "PGOPTIONS", Use::Yes),
    ("application_name", "PGAPPNAME", Use::Yes),
    ("sslmode", "PGSSLMODE", Use::Yes),
    ("sslnegotiation", "PGSSLNEGOTIATION", Use::Yes),
    ("sslrootcert", "PGSSLROOTCERT", Use::Yes),
    ("sslsni", "PGSSLSNI", Use::Yes),
    ("ssl_min_protocol_version", "PGSSLMINPROTOCOLVERSION", Use::Yes),
    ("ssl_max_protocol_version", "PGSSLMAXPROTOCOLVERSION", Use::Yes),
    ("target_session_attrs", "PGTARGETSESSIONATTRS", Use::Yes),
    ("load_balance_hosts", "PGLOADBALANCEHOSTS", Use::Yes),
    ("gssencmode", "PGGSSENCMODE", Use::Yes),
    // Texts are always in UTF-8, whatever this says.
    ("client_encoding", "PGCLIENTENCODING", Use::Left),
    ("fallback_application_name", "", Use::Left),
    ("keepalives", "", Use::Left),
    ("keepalives_idle", "", Use::Left),
    ("keepalives_interval", "", Use::Left),
    ("keepalives_count", "", Use::Left),
    ("tcp_user_timeout", "", Use::Left),
    ("sslcompression", "PGSSLCOMPRESSION", Use::Left),
    ("max_protocol_version", "PGMAXPROTOCOLVERSION", Use::Left),
    ("krbsrvname", "PGKRBSRVNAME", Use::Left),
    ("gsslib", "PGGSSLIB", Use::Left),
    ("gssdelegation", "PGGSSDELEGATION", Use::Left),
    ("sslcert", "PGSSLCERT", Use::No),
    ("sslkey", "PGSSLKEY", Use::No),
    ("sslpassword", "", Use::No),
    ("sslcertmode", "PGSSLCERTMODE", Use::No),
    ("replication", "", Use::No),
    ("scram_client_key", "", Use::No),
    ("scram_server_key", "", Use::No),
    ("oauth_issuer", "", Use::No),
    ("oauth_client_id", "", Use::No),
    ("oauth_client_secret", "", Use::No),
    ("oauth_scope", "", Use::No),
    ("sslkeylogfile", "", Use::No),
    ("min_protocol_version", "PGMINPROTOCOLVERSION", Use::Unsafe),
    ("sslcrl", "PGSSLCRL", Use::Unsafe),
    ("sslcrldir", "PGSSLCRLDIR", Use::Unsafe),
    ("requirepeer", "PGREQUIREPEER", Use::Unsafe),
];

/// Everything that was said about the connection, by the name of the setting. A place that comes later doesn't replace what's there already.
#[derive(Default)]
pub struct Known(BTreeMap<&'static str, (Vec<u8>, Origin)>);

/// Some characters mean something else in a URL.
const ENCODING: &str = "In a name or a password, `%`, `@`, `/`, `:`, `?`, `&` and `#` have to be written as `%25`, `%40`, `%2F`, `%3A`, `%3F`, `%26` and `%23`";

/// `%40` becomes `@`. `None` if it's something else after the `%`.
fn decoded(text: &str) -> Option<Vec<u8>> {
    let digit = |byte: u8| (byte as char).to_digit(16);
    let (mut bytes, mut all) = (text.bytes(), vec![]);
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            all.push(byte);
            continue;
        }
        let number = (digit(bytes.next()?)? * 16 + digit(bytes.next()?)?) as u8;
        // Each text that we send ends with a zero.
        all.push(Some(number).filter(|number| *number != 0)?);
    }
    Some(all)
}

impl Known {
    /// `postgres://user:password@host:port,host:port/database?setting=value&setting=value`, where everything but the start can be missing.
    ///
    /// If a password has characters that need another form, parts of it can end up anywhere. So errors don't show what's in the URL.
    pub fn of_url(url: &str) -> Result<Known> {
        let mut known = Known::default();
        let Some(rest) = ["postgres://", "postgresql://"].iter().find_map(|start| url.strip_prefix(start)) else { return wrong("a URL for PostgreSQL has to start with `postgres://`") };
        let part = |text: &str, what: &str| decoded(text).map_or_else(|| wrong(format!("{what} in the URL has a `%` that isn't followed by two hexadecimal digits. {ENCODING}")), Ok);
        let rest = match rest.find(['@', '/']) {
            Some(at) if rest[at..].starts_with('@') => {
                let (user, password) = rest[..at].split_once(':').unwrap_or((&rest[..at], ""));
                if user.contains(['?', '&', '=']) {
                    return wrong(format!("the URL has a `?` before an `@`. {ENCODING}"));
                }
                known.set_unless_empty("user", part(user, "the name of the user")?);
                known.set_unless_empty("password", part(password, "the password")?);
                &rest[at + 1..]
            }
            _ => rest,
        };
        let (rest, settings) = rest.split_once('?').unwrap_or((rest, ""));
        if rest.contains('@') {
            return wrong(format!("the URL has an `@` in the wrong place. {ENCODING}"));
        }
        let (hosts, database) = rest.split_once('/').unwrap_or((rest, ""));
        let (mut names, mut ports) = (vec![], vec![]);
        for host in hosts.split(',') {
            let (name, port) = match host.strip_prefix('[').map(|rest| rest.split_once(']')) {
                Some(Some((name, ""))) => (name, ""),
                Some(Some((name, port))) if port.starts_with(':') => (name, &port[1..]),
                Some(_) => return wrong("an IPv6 address in the URL needs brackets around it, as in `[::1]:5432`"),
                None => host.split_once(':').unwrap_or((host, "")),
            };
            if port.contains(':') {
                return wrong(format!("a host in the URL has more than one `:`. An IPv6 address needs brackets around it, as in `[::1]:5432`. {ENCODING}"));
            }
            names.push(part(name, "a host")?);
            ports.push(port.as_bytes().to_vec());
        }
        for (keyword, list) in [("host", names), ("port", ports)] {
            if list.iter().any(|value| !value.is_empty()) {
                known.set(keyword, list.join(&b','));
            }
        }
        known.set_unless_empty("dbname", part(database, "the name of the database")?);
        for setting in settings.split('&').filter(|setting| !setting.is_empty()) {
            let Some((name, value)) = setting.split_once('=') else { return wrong(format!("something after the `?` in the URL has no value. {ENCODING}")) };
            let value = part(value, "a setting")?;
            // From drivers for Java.
            if name == "ssl" && value == b"true" {
                known.set("sslmode", b"require".to_vec());
                continue;
            }
            let Some((keyword, _, usage)) = KEYWORDS.iter().find(|(keyword, ..)| *keyword == name) else {
                // With an `&` in it, a password goes on here.
                let name = if settings.contains("password") { String::new() } else { format!(" called `{name}`") };
                return wrong(format!("the URL has a setting{name} that PostgreSQL doesn't know. {ENCODING}"));
            };
            check(keyword, *usage, &value, &Origin::Url)?;
            known.set(keyword, value);
        }
        Ok(known)
    }

    /// What comes last in the URL counts.
    fn set(&mut self, keyword: &'static str, value: Vec<u8>) {
        self.0.insert(keyword, (value, Origin::Url));
    }

    fn set_unless_empty(&mut self, keyword: &'static str, value: Vec<u8>) {
        if !value.is_empty() {
            self.set(keyword, value);
        }
    }

    pub fn add_service(&mut self, environment: &Environment) -> Result<()> {
        let Some(name) = self.text("service")?.or(environment.variable("PGSERVICE").and_then(|name| name.to_str()).map(String::from)) else { return Ok(()) };
        let given = self.path("servicefile", environment).or(environment.variable("PGSERVICEFILE").map(PathBuf::from));
        let (settings, origin) = service::read(&name, given, environment)?;
        for (keyword, value, line) in settings {
            // Whatever is written there could be a part of a password.
            let Some((keyword, _, usage)) = KEYWORDS.iter().find(|(other, ..)| *other == keyword).filter(|(keyword, ..)| !keyword.starts_with("service")) else {
                return wrong(format!("{origin} has something in line {line} that isn't a setting for a service"));
            };
            check(keyword, *usage, &value, &origin)?;
            self.0.entry(keyword).or_insert((value, origin.clone()));
        }
        Ok(())
    }

    pub fn add_variables(&mut self, environment: &Environment) -> Result<()> {
        for (keyword, variable, usage) in KEYWORDS.iter().filter(|(_, _, usage)| *usage != Use::No) {
            let Some(value) = environment.variable(variable) else { continue };
            let (value, origin) = (value.as_bytes().to_vec(), Origin::Variable(variable));
            check(keyword, *usage, &value, &origin)?;
            self.0.entry(keyword).or_insert((value, origin));
        }
        Ok(())
    }

    /// Something empty counts as nothing, but still comes before what other places say.
    fn value(&self, keyword: &str) -> Option<&(Vec<u8>, Origin)> {
        self.0.get(keyword).filter(|(value, _)| !value.is_empty())
    }

    fn text(&self, keyword: &str) -> Result<Option<String>> {
        let Some((value, origin)) = self.value(keyword) else { return Ok(None) };
        String::from_utf8(value.clone()).map(Some).or_else(|_| wrong(format!("`{keyword}` from {origin} isn't valid UTF-8")))
    }

    /// A shell knows what `~` is in a variable, but nobody else does for a URL.
    fn path(&self, keyword: &str, environment: &Environment) -> Option<PathBuf> {
        let path = PathBuf::from(OsStr::from_bytes(&self.value(keyword)?.0));
        Some(match (path.strip_prefix("~"), &environment.home) {
            (Ok(rest), Some(home)) => home.join(rest),
            _ => path,
        })
    }

    /// One of a few words, or the first of them if nothing is said.
    fn choice<T: Copy>(&self, keyword: &str, choices: &[(&str, T)]) -> Result<T> {
        let Some(text) = self.text(keyword)? else { return Ok(choices[0].1) };
        match choices.iter().find(|(name, _)| *name == text) {
            Some((_, choice)) => Ok(*choice),
            None => wrong(format!("`{keyword}` from {} has to be one of {}", self.0[keyword].1, choices.iter().map(|(name, _)| format!("`{name}`")).collect::<Vec<_>>().join(", "))),
        }
    }

    pub fn settings(self, application: &str, environment: &Environment) -> Result<Settings> {
        let Some(user) = self.text("user")?.or(environment.user.clone()) else { return wrong("nothing says as which user to log in. It can be in the URL, as in `postgres://user@host/database`") };
        let database = self.text("dbname")?.unwrap_or(user.clone());
        let (hosts, ignored_file) = self.hosts(&user, &database, environment)?;
        let patience = match self.text("connect_timeout")?.map(|text| text.trim().parse::<i64>()) {
            None => Some(PATIENCE),
            Some(Ok(seconds)) => u64::try_from(seconds).ok().filter(|seconds| *seconds > 0).map(Duration::from_secs),
            Some(Err(_)) => return wrong(format!("`connect_timeout` from {} has to be a number of seconds", self.0["connect_timeout"].1)),
        };
        if self.choice("gssencmode", &[("prefer", false), ("disable", false), ("require", true)])? {
            return wrong(format!("`gssencmode=require` from {} isn't supported, because we can't encrypt anything with Kerberos. There's `sslmode`", self.0["gssencmode"].1));
        }
        let wanted = [
            ("any", Wanted::Any), ("read-write", Wanted::ReadWrite), ("read-only", Wanted::ReadOnly), ("primary", Wanted::Primary), ("standby", Wanted::Standby), ("prefer-standby", Wanted::PreferStandby),
        ];
        Ok(Settings {
            is_shuffled: self.choice("load_balance_hosts", &[("disable", false), ("random", true)])?,
            wanted: self.choice("target_session_attrs", &wanted)?,
            encryption: self.encryption(environment)?,
            logins: self.logins()?,
            binding: self.choice("channel_binding", &[("prefer", Binding::Prefer), ("disable", Binding::Disable), ("require", Binding::Require)])?,
            application: self.text("application_name")?.unwrap_or(application.into()),
            options: self.text("options")?,
            hosts,
            user,
            database,
            patience,
            ignored_file,
        })
    }

    /// The hosts, and the file with passwords if it was [ignored](Settings::ignored_file).
    fn hosts(&self, user: &str, database: &str, environment: &Environment) -> Result<(Vec<Host>, Option<PathBuf>)> {
        let list = |keyword| Ok(self.text(keyword)?.map(|text| text.split(',').map(String::from).collect::<Vec<_>>()));
        let (names, addresses, ports) = (list("host")?, list("hostaddr")?, list("port")?);
        let count = addresses.as_ref().or(names.as_ref()).map_or(1, Vec::len);
        for (keyword, list) in [("host", &names), ("port", &ports)] {
            if list.as_ref().is_some_and(|list| list.len() != count && (keyword == "host" || list.len() > 1)) {
                return wrong(format!("there are {count} servers, so there have to be as many values for `{keyword}`"));
            }
        }
        // A single port is for all of them.
        let of = |list: &Option<Vec<String>>, number: usize| list.as_ref().and_then(|list| list.get(number.min(list.len() - 1))).filter(|text| !text.is_empty()).cloned();
        let password = self.value("password").map(|(value, from)| Password { secret: Secret::new(value.clone()), from: from.clone() });
        let file = self.path("passfile", environment).or_else(|| Some(environment.home.as_ref()?.join(".pgpass"))).filter(|_| password.is_none());
        let (passwords, ignored) = file.map_or((vec![], None), password_file::read);
        let mut hosts = vec![];
        for number in 0..count {
            let port = match of(&ports, number).map(|port| port.trim().parse::<u16>()) {
                None => PORT,
                Some(Ok(port)) if port > 0 => port,
                Some(_) => return wrong(format!("a port from {} isn't a number from 1 to 65535. {ENCODING}", self.0["port"].1)),
            };
            let address: Option<IpAddr> = match of(&addresses, number).map(|address| address.parse()).transpose() {
                Ok(address) => address,
                Err(_) => return wrong(format!("`hostaddr` from {} has to be an IP address", self.0["hostaddr"].1)),
            };
            let socket = |folder: PathBuf| folder.join(format!(".s.PGSQL.{port}"));
            // And what the host is called in the file with passwords.
            let (place, called) = match (of(&names, number), address) {
                (Some(name), None) if name.starts_with('/') => {
                    let is_usual = environment.sockets.contains(&PathBuf::from(&name));
                    (Place::Socket(socket(name.clone().into())), if is_usual { "localhost".into() } else { name })
                }
                (Some(name), None) if name.starts_with('@') => return wrong("sockets that aren't files, whose names start with `@`, aren't supported"),
                (None, None) => {
                    let paths: Vec<PathBuf> = environment.sockets.iter().cloned().map(socket).collect();
                    let Some(path) = paths.iter().find(|path| path.exists()).or(paths.first()) else { return wrong("the URL has no host") };
                    (Place::Socket(path.clone()), "localhost".into())
                }
                (name, address) => {
                    let name = name.or(address.map(|address| address.to_string())).expect("one of them is there");
                    (Place::Network { name: name.clone(), address, port }, name)
                }
            };
            let password = password.clone().or_else(|| password_file::find(&passwords, [&called, &port.to_string(), database, user]));
            hosts.push(Host { place, password });
        }
        Ok((hosts, ignored))
    }

    fn encryption(&self, environment: &Environment) -> Result<Encryption> {
        let is_public = self.value("sslrootcert").is_some_and(|(value, _)| value == b"system");
        let modes = [
            ("prefer", Mode::Prefer), ("disable", Mode::Disable), ("allow", Mode::Allow), ("require", Mode::Require), ("verify-ca", Mode::VerifyAuthority), ("verify-full", Mode::VerifyFull),
        ];
        let mode = if is_public && self.value("sslmode").is_none() { Mode::VerifyFull } else { self.choice("sslmode", &modes)? };
        if is_public && mode != Mode::VerifyFull {
            return wrong("`sslrootcert=system` needs `sslmode=verify-full`, because anybody can get a certificate from these authorities, for a host of their own");
        }
        let is_direct = self.choice("sslnegotiation", &[("postgres", false), ("direct", true)])?;
        if is_direct && mode < Mode::Require {
            return wrong("`sslnegotiation=direct` needs `sslmode=require` or more. Otherwise, a server that can't do it would get everything without encryption");
        }
        let roots = match (self.path("sslrootcert", environment), &environment.home) {
            _ if is_public => Roots::Public,
            (Some(path), _) => Roots::File { path, is_given: true },
            (None, Some(home)) => Roots::File { path: home.join(".postgresql/root.crt"), is_given: false },
            (None, None) => Roots::None,
        };
        let versions = [("TLSv1.2", 2), ("TLSv1", 0), ("TLSv1.1", 1), ("TLSv1.3", 3)];
        let least = self.choice("ssl_min_protocol_version", &versions)?;
        let most = if self.value("ssl_max_protocol_version").is_some() { self.choice("ssl_max_protocol_version", &versions)? } else { 3 };
        let [has_1_2, has_1_3] = [2, 3].map(|version| (least..=most).contains(&version));
        if !has_1_2 && !has_1_3 {
            return wrong("there's no version of TLS left. We have 1.2 and 1.3, because all before that aren't safe");
        }
        Ok(Encryption { mode, is_direct, roots, versions: TlsVersions { has_1_2, has_1_3 }, sends_name: self.choice("sslsni", &[("1", true), ("0", false)])? })
    }

    /// With `md5,scram-sha-256`, only these are fine, and with `!password,!none`, all others.
    fn logins(&self) -> Result<Logins> {
        const NAMES: [&str; 7] = ["none", "password", "md5", "scram-sha-256", "gss", "sspi", "oauth"];
        let Some(text) = self.text("require_auth")? else { return Ok(Logins::ALL) };
        let origin = &self.0["require_auth"].1;
        let all: Vec<&str> = text.split(',').map(str::trim).collect();
        if all.iter().any(|name| !NAMES.contains(&name.strip_prefix('!').unwrap_or(name))) {
            return wrong(format!("`require_auth` from {origin} has something that isn't a way to log in. These are {}", NAMES.join(", ")));
        }
        let excludes = all[0].starts_with('!');
        if all.iter().any(|name| name.starts_with('!') != excludes) {
            return wrong(format!("`require_auth` from {origin} has names with and without a `!`, and only one of both is possible"));
        }
        let is_fine = |name: &str| all.iter().any(|other| other.trim_start_matches('!') == name) != excludes;
        let logins = Logins { none: is_fine("none"), password: is_fine("password"), md5: is_fine("md5"), scram: is_fine("scram-sha-256") };
        if logins == (Logins { none: false, password: false, md5: false, scram: false }) {
            return wrong(format!("`require_auth` from {origin} leaves no way to log in that's supported. These are none, password, md5 and scram-sha-256"));
        }
        Ok(logins)
    }
}

/// Whether we can do something with a setting.
fn check(keyword: &str, usage: Use, value: &[u8], origin: &Origin) -> Result<()> {
    let is_usual = matches!((keyword, value), (_, b"") | ("replication", b"0" | b"false" | b"off" | b"no") | ("sslcertmode", b"allow" | b"disable") | ("min_protocol_version", b"3.0"));
    let why = match keyword {
        _ if is_usual || matches!(usage, Use::Yes | Use::Left) => return Ok(()),
        "sslcert" | "sslkey" | "sslpassword" | "sslcertmode" => ", because we can't log in with a certificate",
        "sslcrl" | "sslcrldir" => ", because we don't check whether a certificate was revoked",
        _ => "",
    };
    wrong(format!("`{keyword}` from {origin} isn't supported{why}"))
}
