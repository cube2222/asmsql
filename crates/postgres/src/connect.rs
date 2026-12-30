//! Finds a server that answers.

use crate::{
    Connection, Error, Query, Result, Settings,
    login::{Safety, log_in, scram::Bound},
    settings::{Host, Place, Wanted},
    stream::Stream,
    wire::Wire,
};
use std::{io, net::{IpAddr, SocketAddr}, path::PathBuf, time::Duration};
use tokio::{net::{TcpSocket, UnixStream, lookup_host}, time::timeout};

/// Where one server is, once its name is looked up.
#[derive(Clone, Debug)]
pub enum Address {
    Socket(PathBuf),
    Network(SocketAddr),
}

impl Address {
    pub(crate) async fn connect(&self) -> io::Result<Stream> {
        match self {
            Address::Socket(path) => UnixStream::connect(path).await.map(Stream::Socket),
            Address::Network(address) => {
                let socket = if address.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
                socket.set_nodelay(true)?;
                // So that we notice a server that's gone while a query takes long.
                socket.set_keepalive(true)?;
                socket.connect(*address).await.map(Stream::Network)
            }
        }
    }

    fn is_local(&self) -> bool {
        match self {
            Address::Socket(_) => true,
            Address::Network(address) => address.ip().is_loopback(),
        }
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
                    let attempt = attempt(settings, host, &address, wanted);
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

async fn attempt(settings: &Settings, host: &Host, address: &Address, wanted: Wanted) -> std::result::Result<Connection, Failed> {
    let stream = address.connect().await.map_err(|error| Failed::Here(error.to_string()))?;
    let mut wire = Wire::new(stream);
    let safety = Safety { is_encrypted: false, is_local: address.is_local(), bound: Bound::No };
    let session = log_in(&mut wire, settings, host, &safety).await.map_err(|error| match error {
        // It's starting, or stopping.
        Error::Server(error) if error.code == "57P03" => Failed::Here(error.to_string()),
        Error::Lost(error) => Failed::Here(error.to_string()),
        error => Failed::Everywhere(error),
    })?;
    let mut connection = Connection::new(wire, session, address.clone());
    if wanted != Wanted::Any && !is_right(&mut connection, wanted).await.map_err(Failed::Everywhere)? {
        connection.close().await;
        return Err(Failed::Here(format!("it isn't the kind of server that `target_session_attrs` wants")));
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
