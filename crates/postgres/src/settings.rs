//! Where a server is, and how to log in there. As for `psql`, that comes from several places, and the first one that says something counts:
//!
//! 1. the URL, such as `postgres://anna:secret@db.example.com:5433/shop?sslmode=verify-full`
//! 2. a service in `~/.pg_service.conf`, if the URL or `PGSERVICE` has its name
//! 3. variables such as `PGHOST`
//! 4. the defaults: a server on the same machine, and a user and a database that are called like the user of this machine
//!
//! A password can also be in `~/.pgpass`. All names and rules are those of [libpq](https://www.postgresql.org/docs/18/libpq-connect.html). A few of its settings aren't supported, and
//! if leaving one out could be dangerous, it's an error.

mod parse;
mod password_file;
mod service;

use crate::{Environment, Error, Result, Secret};
use std::{fmt, net::IpAddr, path::PathBuf, time::Duration};

/// How long connecting to one address may take, unless something else is said. `psql` waits as long as the system does, which can be minutes.
const PATIENCE: Duration = Duration::from_secs(30);

/// Everything that it takes to connect.
#[derive(Clone, Debug)]
pub struct Settings {
    /// They are tried one after the other, until one of them answers.
    pub hosts: Vec<Host>,
    /// Whether they're tried in any order instead.
    pub is_shuffled: bool,
    pub wanted: Wanted,
    pub user: String,
    pub database: String,
    pub encryption: Encryption,
    /// Which ways to log in are fine. Without any setting, all of them are.
    pub logins: Logins,
    pub binding: Binding,
    /// For each address.
    pub patience: Option<Duration>,
    /// What the server calls us in its lists.
    pub application: String,
    /// Such as `-c statement_timeout=5s`.
    pub options: Option<String>,
    /// There's a file with passwords that wasn't used, because others can read it.
    pub ignored_file: Option<PathBuf>,
}

/// One of the servers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Host {
    pub place: Place,
    pub password: Option<Password>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Place {
    /// On the same machine, as a file such as `/tmp/.s.PGSQL.5432`.
    Socket(PathBuf),
    /// If the address is there, nobody has to look up the name. But it's still what a certificate has to be for.
    Network { name: String, address: Option<IpAddr>, port: u16 },
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Place::Socket(path) => write!(f, "`{}`", path.display()),
            Place::Network { name, port, .. } => write!(f, "`{name}` on port {port}"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Password {
    pub secret: Secret,
    pub from: Origin,
}

/// Which of the places a setting comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Origin {
    Url,
    Service { name: String, file: PathBuf },
    Variable(&'static str),
    PasswordFile(PathBuf),
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Origin::Url => write!(f, "the URL"),
            Origin::Service { name, file } => write!(f, "the service `{name}` in `{}`", file.display()),
            Origin::Variable(name) => write!(f, "`{name}`"),
            Origin::PasswordFile(path) => write!(f, "`{}`", path.display()),
        }
    }
}

/// Whether the connection has to be encrypted, and with whom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Encryption {
    pub mode: Mode,
    /// It starts right away, without asking for it first. That saves some time, and works from version 17 on.
    pub is_direct: bool,
    pub roots: Roots,
    pub versions: TlsVersions,
    /// Whether the server gets to know which of its names we want before anything is encrypted.
    pub sends_name: bool,
}

/// The `sslmode`. Later ones are safer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    Disable,
    /// Only if the server insists.
    Allow,
    /// Only if the server can do it. That's the default, although it doesn't protect from anybody in between.
    Prefer,
    /// Always, but with anybody, unless there are [`Roots`] in a file.
    Require,
    /// With somebody who has a certificate from one of the [`Roots`].
    VerifyAuthority,
    /// It also has to be for the name of the host.
    VerifyFull,
}

impl Mode {
    /// As they're called in settings. The first one is the default.
    pub(crate) const NAMES: [(&str, Mode); 6] =
        [("prefer", Mode::Prefer), ("disable", Mode::Disable), ("allow", Mode::Allow), ("require", Mode::Require), ("verify-ca", Mode::VerifyAuthority), ("verify-full", Mode::VerifyFull)];

    pub(crate) fn name(self) -> &'static str {
        Mode::NAMES.iter().find(|(_, mode)| *mode == self).expect("all of them are there").0
    }
}

/// Whose certificates are fine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Roots {
    /// Those in this file. If it's only the usual place and not in any setting, the file doesn't have to be there.
    File { path: PathBuf, is_given: bool },
    /// Everybody whom browsers trust: `sslrootcert=system`.
    Public,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TlsVersions {
    pub has_1_2: bool,
    pub has_1_3: bool,
}

/// Whether the password is only good for this encrypted connection. Then nobody in between can pass it on, also without any certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    Disable,
    Prefer,
    Require,
}

/// The ways to log in that are allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Logins {
    /// The server just lets us in.
    pub none: bool,
    /// The server gets the password itself.
    pub password: bool,
    pub md5: bool,
    pub scram: bool,
}

impl Logins {
    pub const ALL: Logins = Logins { none: true, password: true, md5: true, scram: true };
}

/// What kind of server it has to be, if there are several ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wanted {
    Any,
    ReadWrite,
    ReadOnly,
    Primary,
    Standby,
    /// Any other one if there's none.
    PreferStandby,
}

impl Settings {
    /// `application` is what the server calls us if no setting says anything else.
    pub fn new(url: &str, application: &str, environment: &Environment) -> Result<Settings> {
        let mut known = parse::Known::of_url(url)?;
        known.add_service(environment)?;
        known.add_variables(environment)?;
        known.settings(application, environment)
    }
}

pub(crate) fn wrong<T>(what: impl Into<String>) -> Result<T> {
    Err(Error::Settings(what.into()))
}
