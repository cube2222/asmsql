//! From the first message to the point where the server takes queries.

mod md5;
pub mod scram;

use crate::{
    Error, Result, Settings,
    connection::{Session, asynchronous},
    error::broken,
    messages::{Fields, server_error, write, write_text, write_without_kind},
    settings::{Binding, Host, Password},
    wire::{Next, Wire},
};
use scram::{Bound, Expected, Scram};

/// The version of the protocol. 3.2 only has longer keys for cancelling, and some programs between us and the server don't know it.
const VERSION: i32 = 3 << 16;

/// A server that's fine sends far less than this before it takes queries.
const MOST_MESSAGES: usize = 1000;

/// What a password can be sent over.
pub struct Safety {
    pub is_encrypted: bool,
    /// Nothing leaves this machine.
    pub is_local: bool,
    pub bound: Bound,
}

/// How far we are.
enum Stage {
    Start,
    /// After the first message of SCRAM.
    Challenged(Scram),
    /// The server still has to prove something.
    Proven(Expected),
    /// The server only has to say yes.
    Asked,
    Accepted,
}

pub async fn log_in(wire: &mut Wire, settings: &Settings, host: &Host, safety: &Safety) -> Result<Session> {
    write_without_kind(wire.outgoing(), |to| {
        to.extend(VERSION.to_be_bytes());
        let options = settings.options.iter().map(|options| ("options", options));
        for (name, value) in [("user", &settings.user), ("database", &settings.database), ("application_name", &settings.application)].into_iter().chain(options) {
            write_text(to, name.as_bytes());
            write_text(to, value.as_bytes());
        }
        [&b"client_encoding"[..], b"UTF8", b""].into_iter().for_each(|text| write_text(to, text));
    });
    let password = || host.password.as_ref().ok_or_else(|| Error::Login(format!("the server wants a password, and there's none. It can be in the URL, in `PGPASSWORD` or in `~/.pgpass`{}", ignored_file(settings))));
    let (mut session, mut stage, mut is_bound) = (Session::default(), Stage::Start, false);
    for _ in 0..MOST_MESSAGES {
        let Next::Message(kind, range) = wire.next(None).await? else { unreachable!("nobody has asked for rows") };
        let mut fields = wire.fields(range);
        if asynchronous(kind, &mut session, &mut fields)? {
            continue;
        }
        stage = match (kind, stage) {
            (b'E', _) => {
                let mut error = server_error(fields)?;
                // `28P01` is a wrong password. It isn't always clear which one was used.
                if error.code == "28P01" && let Some(Password { from, .. }) = &host.password {
                    error.hint.get_or_insert(format!("The password came from {from}."));
                }
                return Err(Error::Server(Box::new(error)));
            }
            (b'R', stage) => match (fields.int32()?, stage) {
                (0, Stage::Start) if !settings.logins.none => return refused("lets everybody in"),
                (0, Stage::Start | Stage::Asked) => {
                    fields.end()?;
                    if settings.binding == Binding::Require && !is_bound {
                        return Err(Error::Login("the server doesn't bind the password to the encrypted connection, as `channel_binding=require` wants it".into()));
                    }
                    Stage::Accepted
                }
                (0, _) => return broken("it lets us in before the login was over"),
                (3, Stage::Start) if !settings.logins.password => return refused("wants the password itself"),
                (3, Stage::Start) => {
                    fields.end()?;
                    if !safety.is_encrypted && !safety.is_local {
                        return Err(Error::Login("the server wants the password itself, but the connection isn't encrypted, so everybody in between could read it. `sslmode=require` encrypts it".into()));
                    }
                    let password = password()?.secret.clone();
                    write(wire.outgoing(), b'p', |to| write_text(to, password.bytes()));
                    Stage::Asked
                }
                (5, Stage::Start) if !settings.logins.md5 => return refused("wants the password with MD5"),
                (5, Stage::Start) => {
                    let salt = fields.bytes(4)?.try_into().expect("there are four");
                    fields.end()?;
                    let answer = md5::answer(password()?.secret.bytes(), &settings.user, salt);
                    write(wire.outgoing(), b'p', |to| write_text(to, answer.as_bytes()));
                    Stage::Asked
                }
                (10, Stage::Start) if !settings.logins.scram => return refused("wants SCRAM"),
                (10, Stage::Start) => {
                    let bound = mechanism(fields, safety, settings.binding)?;
                    password()?;
                    is_bound = matches!(bound, Bound::To(_));
                    let scram = Scram::new(bound);
                    let first = scram.first();
                    write(wire.outgoing(), b'p', |to| {
                        write_text(to, if is_bound { b"SCRAM-SHA-256-PLUS" } else { b"SCRAM-SHA-256" });
                        to.extend((first.len() as i32).to_be_bytes());
                        to.extend(first.as_bytes());
                    });
                    Stage::Challenged(scram)
                }
                (11, Stage::Challenged(scram)) => {
                    let (last, expected) = scram.last(password()?.secret.bytes(), fields.0)?;
                    write(wire.outgoing(), b'p', |to| to.extend(last.as_bytes()));
                    Stage::Proven(expected)
                }
                (12, Stage::Proven(expected)) => {
                    expected.check(fields.0)?;
                    Stage::Asked
                }
                (kind @ (2 | 7 | 9), Stage::Start) => {
                    let name = if kind == 2 { "Kerberos 5" } else { "GSSAPI or SSPI, which is mostly Kerberos" };
                    return Err(Error::Login(format!("the server wants {name}, which isn't supported. There are passwords, also with MD5 and SCRAM")));
                }
                (0..=12, _) => return broken("a message for logging in comes at the wrong time"),
                (other, _) => return Err(Error::Login(format!("the server wants a way to log in that we don't know, with the number {other}"))),
            },
            (b'K', Stage::Accepted) => {
                session.process = fields.int32()?;
                // Longer ones are from later versions of the protocol.
                if !(4..=256).contains(&fields.0.len()) {
                    return broken("the key for cancelling has a wrong length");
                }
                session.key = crate::Secret::new(fields.0);
                Stage::Accepted
            }
            // It doesn't know something new that we have asked for, but there's nothing like that.
            (b'v', stage) => stage,
            (b'Z', Stage::Accepted) => {
                fields.bytes(1)?;
                fields.end()?;
                return Ok(session);
            }
            _ => return broken("a message comes at the wrong time while logging in"),
        };
    }
    broken("logging in never ends")
}

/// If `require_auth` rules something out.
fn refused(what: &str) -> Result<Session> {
    Err(Error::Login(format!("the server {what}, and `require_auth` rules that out")))
}

fn ignored_file(settings: &Settings) -> String {
    settings.ignored_file.as_ref().map_or(String::new(), |path| format!(". `{0}` was ignored, because others can read it. `chmod 600 {0}` changes that", path.display()))
}

/// Which kind of SCRAM it is, from those that the server can do.
fn mechanism(mut fields: Fields, safety: &Safety, binding: Binding) -> Result<Bound> {
    let mut names = vec![];
    loop {
        match fields.text()? {
            name if name.is_empty() => break,
            name => names.push(name),
        }
    }
    fields.end()?;
    let has = |name: &str| names.iter().any(|other| other == name);
    match &safety.bound {
        Bound::To(hash) if has("SCRAM-SHA-256-PLUS") && binding != Binding::Disable => Ok(Bound::To(hash.clone())),
        _ if binding == Binding::Require => Err(Error::Login("the password can't be bound to the connection, as `channel_binding=require` wants it. That needs encryption, and a server from version 11 on".into())),
        _ if !has("SCRAM-SHA-256") => Err(Error::Login(format!("the server wants one of these ways to log in, and we don't know any of them: {}", names.join(", ")))),
        Bound::To(_) if binding == Binding::Prefer => Ok(Bound::Refused),
        _ => Ok(Bound::No),
    }
}
