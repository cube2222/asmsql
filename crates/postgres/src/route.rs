//! One address of a server, and how to get there.

use crate::{
    stream::Stream,
    tls::{Peer, Tls},
};
use std::{io, net::SocketAddr, os::fd::{AsRawFd, RawFd}, path::PathBuf, time::{Duration, Instant}};
use tokio::net::{TcpSocket, UnixStream};

/// Where one server is, once its name is looked up.
#[derive(Clone, Debug, PartialEq, Eq)]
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
    /// How long TCP took to connect, so that's a round trip, without anything that the server has to do for us.
    pub trip: Duration,
}

impl Safety {
    /// Whether nobody else can read what we send.
    pub fn is_safe(&self) -> bool {
        self.is_local || self.peer.is_some()
    }
}

#[cfg(target_os = "linux")]
const IDLE: libc::c_int = libc::TCP_KEEPIDLE;
#[cfg(not(target_os = "linux"))]
const IDLE: libc::c_int = libc::TCP_KEEPALIVE;

/// If nothing comes for a minute, the system asks the server whether it's still there, and gives up after another one. A query that takes long makes no difference, because it's the other system that answers.
/// Usually, that only happens after two hours, and until then, we'd wait for a server that has lost its power.
const SILENCE: [(libc::c_int, libc::c_int); 3] = [(IDLE, 60), (libc::TCP_KEEPINTVL, 10), (libc::TCP_KEEPCNT, 6)];

fn notice_silence(socket: &impl AsRawFd) -> io::Result<()> {
    let socket: RawFd = socket.as_raw_fd();
    for (option, value) in SILENCE {
        // It only reads the number.
        if unsafe { libc::setsockopt(socket, libc::IPPROTO_TCP, option, (&raw const value).cast(), size_of_val(&value) as libc::socklen_t) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

impl Route {
    pub async fn connect(&self) -> io::Result<Link> {
        let address = match &self.address {
            Address::Socket(path) => return Ok(Link { stream: Stream::Socket(UnixStream::connect(path).await?), safety: Safety { peer: None, is_local: true, trip: Duration::ZERO } }),
            Address::Network(address) => *address,
        };
        let socket = if address.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
        socket.set_nodelay(true)?;
        socket.set_keepalive(true)?;
        notice_silence(&socket)?;
        let start = Instant::now();
        let (mut stream, is_local) = (socket.connect(address).await?, address.ip().is_loopback());
        let trip = start.elapsed();
        if let Some(tls) = &self.tls {
            if tls.is_possible(&mut stream).await? {
                let (stream, peer) = tls.encrypt(stream).await?;
                return Ok(Link { stream: Stream::Encrypted(Box::new(stream)), safety: Safety { peer: Some(peer), is_local, trip } });
            }
            if !self.may_be_plain {
                return Err(io::Error::other("the server can't encrypt the connection, and `sslmode` wants that"));
            }
        }
        Ok(Link { stream: Stream::Network(stream), safety: Safety { peer: None, is_local, trip } })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn silence_is_noticed() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let route = Route { address: Address::Network(listener.local_addr().unwrap()), tls: None, may_be_plain: true };
        let Stream::Network(stream) = route.connect().await.unwrap().stream else { panic!("it isn't encrypted") };
        for (option, expected) in SILENCE {
            let (mut value, mut size) = (0, size_of::<libc::c_int>() as libc::socklen_t);
            assert_eq!(unsafe { libc::getsockopt(stream.as_raw_fd(), libc::IPPROTO_TCP, option, (&raw mut value).cast(), &mut size) }, 0);
            assert_eq!(value, expected);
        }
    }
}
