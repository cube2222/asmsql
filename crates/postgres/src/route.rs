//! One address of a server, and how to get there.

use crate::{
    stream::Stream,
    tls::{Peer, Tls},
};
use std::{io, net::SocketAddr, path::PathBuf};
use tokio::net::{TcpSocket, UnixStream};

/// Where one server is, once its name is looked up.
#[derive(Clone, Debug)]
pub enum Address {
    Socket(PathBuf),
    Network(SocketAddr),
}

/// How to get there.
#[derive(Clone, Debug)]
pub struct Route {
    pub address: Address,
    pub tls: Option<Tls>,
    /// If the server can't encrypt anything, it's fine without.
    pub may_be_plain: bool,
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
