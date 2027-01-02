//! From the first message to the point where the server takes queries.

mod md5;
pub mod scram;

use crate::{
    Error, Result, Settings,
    connection::{Session, asynchronous},
    error::broken,
    messages::{Fields, server_error, write, write_text, write_without_kind},
    route::Safety,
    settings::{Binding, Host, Password},
    wire::{Next, Wire},
};
use scram::{Bound, Expected, Salted, Scram};
use std::{mem::take, sync::Arc};
use tokio::task::spawn_blocking;

/// The version of the protocol. 3.2 only has longer keys for cancelling, and some programs between us and the server don't know it.
const VERSION: i32 = 3 << 16;

/// A server that's fine sends far less than this before it takes queries.
const MOST_MESSAGES: usize = 1000;

/// How a server has let us in. For another connection to the same one, we can do the same before it asks for it.
#[derive(Clone, Debug)]
pub enum Login {
    /// It lets everybody in.
    None,
    Password,
    Md5,
    /// With everything that it offered, and what was calculated from the password, if that was in this process.
    Scram { offered: Vec<String>, salted: Option<Arc<Salted>> },
}

/// What we do before it's clear that the server is fine with it. Each of these saves a round trip.
pub struct Haste<'a> {
    /// What the server wanted last time. Only if it's certainly the same one, or if anybody could get what's sent then.
    pub login: Option<&'a Login>,
    /// Whether queries go along with the last message, instead of after the answer to it.
    pub is_early: bool,
    /// With SCRAM, the server has to prove as well who it is. If that's certain already, it can get queries before that. Otherwise, somebody else could read them.
    pub is_proven: bool,
}

/// How far we are.
enum Stage<'a> {
    Start,
    /// We have sent what the server wanted last time, and it hasn't asked for it yet.
    Ahead(Ahead<'a>),
    /// After the first message of SCRAM.
    Challenged(Scram, Vec<String>),
    /// The server still has to prove something.
    Proven(Expected),
    /// The server only has to say yes.
    Asked,
    Accepted,
}

enum Ahead<'a> {
    None,
    Password,
    Scram(Scram, &'a [String]),
}

fn send_first(wire: &mut Wire, scram: &Scram) {
    let first = scram.first();
    write(wire.outgoing(), b'p', |to| {
        write_text(to, if scram.is_bound() { b"SCRAM-SHA-256-PLUS" } else { b"SCRAM-SHA-256" });
        to.extend((first.len() as i32).to_be_bytes());
        to.extend(first.as_bytes());
    });
}

/// `queries` are sent as soon as possible. In any case, it's the caller who reads their results. Also returns whether they went out before the server had let us in.
pub async fn log_in(wire: &mut Wire, settings: &Settings, host: &Host, safety: &Safety, haste: Haste<'_>, mut queries: &[u8]) -> Result<(Session, Login, bool)> {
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
    let send_password = |wire: &mut Wire, password: &Password| write(wire.outgoing(), b'p', |to| write_text(to, password.secret.bytes()));
    let early = |wire: &mut Wire, queries: &mut &[u8], is_fine: bool| {
        if haste.is_early && is_fine {
            wire.outgoing().extend(take(queries));
        }
    };
    let all = queries;
    let (mut session, mut login, mut is_bound) = (Session::default(), Login::None, false);
    let mut stage = match haste.login {
        Some(Login::None) => {
            early(wire, &mut queries, true);
            Stage::Ahead(Ahead::None)
        }
        Some(Login::Password) => {
            send_password(wire, password()?);
            early(wire, &mut queries, true);
            Stage::Ahead(Ahead::Password)
        }
        Some(Login::Scram { offered, .. }) => {
            let scram = Scram::new(mechanism(offered, safety, settings.binding)?);
            send_first(wire, &scram);
            Stage::Ahead(Ahead::Scram(scram, offered))
        }
        Some(Login::Md5) | None => Stage::Start,
    };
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
            (b'R', Stage::Ahead(ahead)) => match (fields.int32()?, ahead) {
                (0, Ahead::None) => Stage::Accepted,
                (3, Ahead::Password) => {
                    login = Login::Password;
                    Stage::Asked
                }
                (10, Ahead::Scram(scram, offered)) if names(fields)? == offered => Stage::Challenged(scram, offered.to_vec()),
                _ => return broken("it wants another way to log in than before"),
            },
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
                    if !safety.is_safe() {
                        return Err(Error::Login("the server wants the password itself, but the connection isn't encrypted, so everybody in between could read it. `sslmode=require` encrypts it".into()));
                    }
                    send_password(wire, password()?);
                    early(wire, &mut queries, true);
                    login = Login::Password;
                    Stage::Asked
                }
                (5, Stage::Start) if !settings.logins.md5 => return refused("wants the password with MD5"),
                (5, Stage::Start) => {
                    let salt = fields.bytes(4)?.try_into().expect("there are four");
                    fields.end()?;
                    let answer = md5::answer(password()?.secret.bytes(), &settings.user, salt);
                    write(wire.outgoing(), b'p', |to| write_text(to, answer.as_bytes()));
                    early(wire, &mut queries, true);
                    login = Login::Md5;
                    Stage::Asked
                }
                (10, Stage::Start) if !settings.logins.scram => return refused("wants SCRAM"),
                (10, Stage::Start) => {
                    let offered = names(fields)?;
                    let scram = Scram::new(mechanism(&offered, safety, settings.binding)?);
                    password()?;
                    send_first(wire, &scram);
                    Stage::Challenged(scram, offered)
                }
                (11, Stage::Challenged(scram, offered)) => {
                    let challenge = scram.challenge(fields.0)?;
                    let salted = match haste.login {
                        Some(Login::Scram { salted: Some(salted), .. }) if salted.is_for(&challenge) => salted.clone(),
                        _ => {
                            let (password, salt, rounds) = (password()?.secret.clone(), challenge.salt.clone(), challenge.rounds);
                            Arc::new(spawn_blocking(move || Salted::new(&password, salt, rounds)).await.expect("this can't fail"))
                        }
                    };
                    let (last, expected) = scram.last(&salted, &challenge);
                    write(wire.outgoing(), b'p', |to| to.extend(last.as_bytes()));
                    early(wire, &mut queries, haste.is_proven);
                    (login, is_bound) = (Login::Scram { offered, salted: Some(salted) }, scram.is_bound());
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
                wire.outgoing().extend(queries);
                return Ok((session, login, queries.is_empty() && !all.is_empty()));
            }
            _ => return broken("a message comes at the wrong time while logging in"),
        };
    }
    broken("logging in never ends")
}

/// If `require_auth` rules something out.
fn refused<T>(what: &str) -> Result<T> {
    Err(Error::Login(format!("the server {what}, and `require_auth` rules that out")))
}

fn ignored_file(settings: &Settings) -> String {
    settings.ignored_file.as_ref().map_or(String::new(), |path| format!(". `{0}` was ignored, because others can read it. `chmod 600 {0}` changes that", path.display()))
}

/// The kinds of SCRAM that a server can do.
fn names(mut fields: Fields) -> Result<Vec<String>> {
    let mut names = vec![];
    loop {
        match fields.text()? {
            name if name.is_empty() => break,
            name => names.push(name),
        }
    }
    fields.end()?;
    Ok(names)
}

/// Which of them it is.
fn mechanism(names: &[String], safety: &Safety, binding: Binding) -> Result<Bound> {
    let has = |name: &str| names.iter().any(|other| other == name);
    // Not every certificate has a hash that both sides would calculate in the same way.
    match safety.peer.as_ref().and_then(|peer| peer.hash.as_ref()) {
        Some(hash) if has("SCRAM-SHA-256-PLUS") && binding != Binding::Disable => Ok(Bound::To(hash.clone())),
        _ if binding == Binding::Require => Err(Error::Login("the password can't be bound to the connection, as `channel_binding=require` wants it. That needs encryption, a server from version 11 on, and a certificate that isn't for Ed25519".into())),
        _ if !has("SCRAM-SHA-256") => Err(Error::Login(format!("the server wants one of these ways to log in, and we don't know any of them: {}", names.join(", ")))),
        Some(_) if binding == Binding::Prefer => Ok(Bound::Refused),
        _ => Ok(Bound::No),
    }
}
