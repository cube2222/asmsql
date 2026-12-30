//! Finds a server that answers.

use crate::{
    Connection, Error, Query, Result, Settings,
    login::log_in,
    settings::{Host, Mode, Place, Wanted},
    stream::Stream,
    tls::{self, Peer, Tls},
    wire::Wire,
};
use std::{io, net::{IpAddr, SocketAddr}, path::PathBuf, sync::Arc, time::Duration};
use tokio::{net::{TcpSocket, UnixStream, lookup_host}, time::timeout};
use tokio_rustls::rustls::ClientConfig;

/// Where one server is, once its name is looked up.
#[derive(Clone, Debug)]
pub enum Address {
    Socket(PathBuf),
    Network(SocketAddr),
}

/// How to get there.
#[derive(Clone, Debug)]
pub struct Route {
    address: Address,
    tls: Option<Tls>,
    /// If the server can't encrypt anything, it's fine without.
    may_be_plain: bool,
}

/// A connection that nobody is logged in to.
pub struct Link {
    pub stream: Stream,
    pub safety: Safety,
}

/// What's known about a connection before logging in.
pub struct Safety {
    /// Who is on the other side, if it's encrypted.
    pub peer: Option<Peer>,
    /// Nothing leaves this machine.
    is_local: bool,
}

impl Safety {
    /// Whether nobody else can read what we send.
    pub fn is_safe(&self) -> bool {
        self.is_local || self.peer.is_some()
    }
}

impl Route {
    pub async fn connect(&self) -> io::Result<Link> {
        let address = match &self.address {
            Address::Socket(path) => return Ok(Link { stream: Stream::Socket(UnixStream::connect(path).await?), safety: Safety { peer: None, is_local: true } }),
            Address::Network(address) => *address,
        };
        let socket = if address.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
        socket.set_nodelay(true)?;
        // So that we notice a server that's gone while a query takes long.
        socket.set_keepalive(true)?;
        let (mut stream, is_local) = (socket.connect(address).await?, address.ip().is_loopback());
        if let Some(tls) = &self.tls {
            if tls.is_possible(&mut stream).await? {
                let (stream, peer) = tls.encrypt(stream).await?;
                return Ok(Link { stream: Stream::Encrypted(Box::new(stream)), safety: Safety { peer: Some(peer), is_local } });
            }
            if !self.may_be_plain {
                return Err(io::Error::other("the server can't encrypt the connection, and `sslmode` wants that"));
            }
        }
        Ok(Link { stream: Stream::Network(stream), safety: Safety { peer: None, is_local } })
    }
}

/// Why an address doesn't lead to a connection.
enum Failed {
    /// Another one may still do.
    Here(String),
    /// It would be the same with all others.
    Everywhere(Error),
}

impl Connection {
    /// Connects to the first of the servers that answers, and logs in.
    pub async fn open(settings: &Settings) -> Result<Connection> {
        let has_network = settings.hosts.iter().any(|host| matches!(host.place, Place::Network { .. }));
        let tls = if has_network && settings.encryption.mode != Mode::Disable { Some(tls::config(&settings.encryption)?) } else { None };
        let mut hosts: Vec<&Host> = settings.hosts.iter().collect();
        if settings.is_shuffled {
            shuffle(&mut hosts);
        }
        // Only if there's no standby at all, any other one is fine.
        let rounds = if settings.wanted == Wanted::PreferStandby { vec![Wanted::Standby, Wanted::Any] } else { vec![settings.wanted] };
        let mut reasons: Vec<String> = vec![];
        for wanted in rounds {
            reasons.clear();
            for host in &hosts {
                let mut addresses = match addresses(host, settings.patience).await {
                    Ok(addresses) => addresses,
                    Err(error) => {
                        reasons.push(format!("{}: {error}", host.place));
                        continue;
                    }
                };
                if settings.is_shuffled {
                    shuffle(&mut addresses);
                }
                for address in addresses {
                    let attempt = attempt(settings, host, &address, &tls, wanted);
                    let result = in_time(settings.patience, attempt).await.unwrap_or_else(|| Err(Failed::Here(format!("no answer within {} s", settings.patience.unwrap_or_default().as_secs()))));
                    match result {
                        Ok(connection) => return Ok(connection),
                        Err(Failed::Everywhere(error)) => return Err(error),
                        Err(Failed::Here(reason)) => {
                            // The name says nothing about which of its addresses it was.
                            let address = match (&host.place, &address) {
                                (Place::Network { name, .. }, Address::Network(address)) if *name != address.ip().to_string() => format!(" ({})", address.ip()),
                                _ => String::new(),
                            };
                            reasons.push(format!("{}{address}: {reason}", host.place));
                        }
                    }
                }
            }
        }
        Err(Error::NotConnected(reasons.join("; ")))
    }
}

async fn in_time<T>(patience: Option<Duration>, future: impl Future<Output = T>) -> Option<T> {
    match patience {
        Some(patience) => timeout(patience, future).await.ok(),
        None => Some(future.await),
    }
}

async fn addresses(host: &Host, patience: Option<Duration>) -> io::Result<Vec<Address>> {
    let (name, port) = match &host.place {
        Place::Socket(path) => return Ok(vec![Address::Socket(path.clone())]),
        Place::Network { address: Some(address), port, .. } => return Ok(vec![Address::Network((*address, *port).into())]),
        Place::Network { name, port, .. } => (name, *port),
    };
    // Brackets are only for URLs.
    if let Ok(address) = name.parse::<IpAddr>() {
        return Ok(vec![Address::Network((address, port).into())]);
    }
    let found = in_time(patience, lookup_host((&name[..], port))).await.ok_or(io::Error::new(io::ErrorKind::TimedOut, "looking up its address takes too long"))??;
    let addresses: Vec<Address> = found.map(Address::Network).collect();
    if addresses.is_empty() { Err(io::Error::new(io::ErrorKind::NotFound, "it has no address")) } else { Ok(addresses) }
}

/// One address, with and without encryption if both are fine. The server can also say after that that it only wants the other one from this user.
async fn attempt(settings: &Settings, host: &Host, address: &Address, tls: &Option<Arc<ClientConfig>>, wanted: Wanted) -> std::result::Result<Connection, Failed> {
    let tls = match (&host.place, address, tls) {
        (Place::Network { name, .. }, Address::Network(address), Some(tls)) => Some(Tls::new(tls.clone(), name, address.ip(), settings.encryption.is_direct)),
        _ => None,
    };
    let mode = settings.encryption.mode;
    let ways = match tls {
        None => vec![None],
        tls if mode == Mode::Allow => vec![None, tls],
        tls if mode == Mode::Prefer => vec![tls, None],
        tls => vec![tls],
    };
    let mut failed = None;
    for tls in ways {
        let route = Route { address: address.clone(), tls, may_be_plain: mode == Mode::Prefer };
        let link = match route.connect().await {
            Ok(link) => link,
            Err(error) => {
                failed.get_or_insert(Failed::Here(error.to_string()));
                continue;
            }
        };
        match open(settings, host, link, route, wanted).await {
            // That user can't log in from here in this way.
            Err(Failed::Everywhere(Error::Server(error))) if error.code == "28000" => _ = failed.get_or_insert(Failed::Everywhere(Error::Server(error))),
            result => return result,
        }
    }
    Err(failed.expect("there's at least one way"))
}

async fn open(settings: &Settings, host: &Host, Link { stream, safety }: Link, mut route: Route, wanted: Wanted) -> std::result::Result<Connection, Failed> {
    // Cancelling uses the same way later.
    (route.may_be_plain, route.tls) = (false, route.tls.filter(|_| safety.peer.is_some()));
    let mut wire = Wire::new(stream);
    let session = log_in(&mut wire, settings, host, &safety).await.map_err(|error| match error {
        // It's starting, or stopping.
        Error::Server(error) if error.code == "57P03" => Failed::Here(error.to_string()),
        Error::Lost(error) => Failed::Here(error.to_string()),
        error => Failed::Everywhere(error),
    })?;
    let mut connection = Connection::new(wire, session, route);
    if wanted != Wanted::Any && !is_right(&mut connection, wanted).await.map_err(Failed::Everywhere)? {
        connection.close().await;
        return Err(Failed::Here("it isn't the kind of server that `target_session_attrs` wants".into()));
    }
    Ok(connection)
}

/// Whether it's a server of this kind.
async fn is_right(connection: &mut Connection, wanted: Wanted) -> Result<bool> {
    let known = ["in_hot_standby", "default_transaction_read_only"].map(|name| connection.session().parameters.get(name).map(|value| value == "on"));
    let [is_standby, is_read_only] = match known {
        [Some(is_standby), Some(is_read_only)] => [is_standby, is_read_only],
        // Before version 14, it only says that if it's asked.
        _ => {
            connection.send(&[Query::new("SELECT pg_is_in_recovery(), current_setting('default_transaction_read_only')::boolean").as_text()])?;
            let tables = connection.tables(1000).await?;
            let row = tables.first().and_then(|table| table.rows.first()).filter(|row| row.len() == 2).ok_or(Error::Broken("it doesn't say what kind of server it is".into()))?;
            [0, 1].map(|column| row[column].as_deref() == Some(b"t"))
        }
    };
    Ok(match wanted {
        Wanted::Any | Wanted::PreferStandby => true,
        Wanted::ReadWrite => !is_standby && !is_read_only,
        Wanted::ReadOnly => is_standby || is_read_only,
        Wanted::Primary => !is_standby,
        Wanted::Standby => is_standby,
    })
}

fn shuffle<T>(items: &mut [T]) {
    for last in (1..items.len()).rev() {
        let mut random = [0; 8];
        aws_lc_rs::rand::fill(&mut random).expect("the system has random numbers");
        items.swap(last, u64::from_le_bytes(random) as usize % (last + 1));
    }
}
