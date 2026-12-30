//! Connections to one server, which are used again for later requests.

use super::messages::{Connection, Length};
use http::{Request, Response, Uri};
use std::{
    error, fmt, io,
    net::SocketAddr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, time::timeout};
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs::default_provider, pki_types::ServerName},
};

/// How long opening a connection may take before trying another address.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// How long to use the same addresses. S3 has many, and returns a few others every time.
const ADDRESS_AGE: Duration = Duration::from_secs(1);

static TLS: LazyLock<TlsConnector> = LazyLock::new(|| {
    let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    let versions = ClientConfig::builder_with_provider(Arc::new(default_provider())).with_safe_default_protocol_versions();
    let config = versions.expect("the provider supports these versions").with_root_certificates(roots).with_no_client_auth();
    TlsConnector::from(Arc::new(config))
});

/// There's no connection to the server, because it isn't there, or isn't who it says.
#[derive(Debug)]
pub struct NotConnected(io::Error);

impl fmt::Display for NotConnected {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "there's no connection to the server: {}", self.0)
    }
}

impl error::Error for NotConnected {}

pub struct Connections {
    tls: bool,
    host: String,
    port: u16,
    /// The one that was used last is used first, so that the others can time out.
    idle: Mutex<Vec<Connection>>,
    addresses: tokio::sync::Mutex<Option<(Instant, Arc<[SocketAddr]>)>>,
    opened: AtomicUsize,
    patience: Duration,
}

impl Connections {
    /// `None` if it isn't the URL of a server. `patience` is how long to wait for the next bytes of a
    /// response.
    pub fn new(url: &Uri, patience: Duration) -> Option<Self> {
        let tls = match url.scheme_str()? {
            "https" => true,
            "http" => false,
            _ => return None,
        };
        // IPv6 addresses are in brackets.
        let host = url.host()?.trim_matches(['[', ']']).to_string();
        let port = url.port_u16().unwrap_or(if tls { 443 } else { 80 });
        Some(Connections { tls, host, port, idle: Default::default(), addresses: Default::default(), opened: Default::default(), patience })
    }

    /// Sends a request over an idle connection, or a new one. The connection can be returned after
    /// reading the body.
    pub async fn send(&self, request: &Request<impl AsRef<[u8]>>) -> io::Result<(Connection, Response<Length>)> {
        loop {
            let idle = self.idle.lock().unwrap().pop();
            let Some(mut connection) = idle else { break };
            // It fails if the server has closed the connection in the meantime.
            if let Ok(response) = connection.send(request).await {
                return Ok((connection, response));
            }
        }
        let timed_out = |_| io::Error::new(io::ErrorKind::TimedOut, "connecting takes too long");
        let mut connection = timeout(CONNECT_TIMEOUT, self.open()).await.map_err(timed_out).flatten().map_err(|error| io::Error::new(error.kind(), NotConnected(error)))?;
        let response = connection.send(request).await?;
        Ok((connection, response))
    }

    pub fn put_back(&self, connection: Connection) {
        if connection.reusable {
            self.idle.lock().unwrap().push(connection);
        }
    }

    async fn open(&self) -> io::Result<Connection> {
        let addresses = self.addresses().await?;
        let stream = TcpStream::connect(addresses[self.opened.fetch_add(1, Relaxed) % addresses.len()]).await?;
        stream.set_nodelay(true)?;
        if !self.tls {
            return Ok(Connection::new(stream, self.patience));
        }
        let name = ServerName::try_from(self.host.clone()).map_err(io::Error::other)?;
        Ok(Connection::new(TLS.connect(name, stream).await?, self.patience))
    }

    async fn addresses(&self) -> io::Result<Arc<[SocketAddr]>> {
        let mut latest = self.addresses.lock().await;
        if let Some((since, addresses)) = &*latest
            && since.elapsed() < ADDRESS_AGE
        {
            return Ok(addresses.clone());
        }
        let addresses: Arc<[_]> = tokio::net::lookup_host((&self.host[..], self.port)).await?.collect();
        if addresses.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("`{}` has no address", self.host)));
        }
        *latest = Some((Instant::now(), addresses.clone()));
        Ok(addresses)
    }
}
