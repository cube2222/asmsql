//! Encrypting a connection, and finding out who is on the other side.

mod certificate;

use crate::{
    Result,
    settings::{Encryption, Mode, Roots, wrong},
};
use certificate::Certificate;
use std::{fmt, io, net::IpAddr, path::PathBuf, sync::Arc};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpStream};
use tokio_rustls::{
    TlsConnector,
    client::TlsStream,
    rustls::{
        self, CertificateError, ClientConfig, DigitallySignedStruct, NamedGroup, RootCertStore, SignatureScheme,
        client::{
            KeyShareSelection, KeyShareSelector,
            danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
            verify_server_cert_signed_by_trust_anchor, verify_server_name,
        },
        crypto::{SupportedKxGroup, WebPkiSupportedAlgorithms, aws_lc_rs::default_provider, verify_tls13_signature_with_raw_key},
        pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime, pem::PemObject},
        server::ParsedCertificate,
        version::{TLS12, TLS13},
    },
};

/// Asks whether the server can do it.
const REQUEST: [u8; 8] = [0, 0, 0, 8, 4, 210, 22, 47];

/// So that nobody can send us to a server for something else, with a certificate for the same name.
const PROTOCOL: &[u8] = b"postgresql";

/// The same for all hosts of some settings.
pub struct Config {
    client: Arc<ClientConfig>,
    is_checked: bool,
}

/// How to encrypt connections to one host.
#[derive(Clone)]
pub struct Tls {
    config: Arc<ClientConfig>,
    name: ServerName<'static>,
    /// Whether only somebody with a certificate from the right authority is fine.
    pub is_checked: bool,
    /// Without asking first.
    pub is_direct: bool,
}

impl fmt::Debug for Tls {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("Tls").field("name", &self.name).field("is_direct", &self.is_direct).finish_non_exhaustive()
    }
}

/// What we know about the other side.
pub struct Peer {
    /// A hash of its certificate that both sides know. `None` if there's none for this kind of certificate.
    pub hash: Option<Vec<u8>>,
    pub certificate: CertificateDer<'static>,
    /// Whether it has said that this is for PostgreSQL. So it's from version 17 on, and knows how to start [directly](crate::settings::Encryption::is_direct).
    pub knows_protocol: bool,
}

impl Config {
    pub fn new(encryption: &Encryption) -> Result<Config> {
        let provider = Arc::new(default_provider());
        let algorithms = provider.signature_verification_algorithms;
        let versions = [(encryption.versions.has_1_3, &TLS13), (encryption.versions.has_1_2, &TLS12)];
        let versions: Vec<_> = versions.into_iter().filter(|(has, _)| *has).map(|(_, version)| version).collect();
        let has_to_check = encryption.mode >= Mode::VerifyAuthority;
        let mut roots = RootCertStore::empty();
        let (mut trusted, mut from) = (vec![], None);
        match &encryption.roots {
            Roots::Public => roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
            Roots::File { path, is_given } if path.exists() || *is_given || has_to_check => {
                trusted = authorities(path)?;
                for certificate in &trusted {
                    if let Err(error) = roots.add(certificate.clone()) {
                        return wrong(format!("a certificate in `{}` can't be used: {error}", path.display()));
                    }
                }
                from = Some(path.clone());
            }
            Roots::None if has_to_check => return wrong("`sslmode` wants to know who the server is, and nothing says whose certificates are fine. There's `sslrootcert=system`, or `sslrootcert` with a file"),
            _ => {}
        }
        let roots = (!roots.is_empty()).then_some(roots);
        let is_checked = roots.is_some();
        let checker = Checker { roots, trusted, from, checks_name: encryption.mode == Mode::VerifyFull, algorithms };
        let builder = ClientConfig::builder_with_provider(provider).with_protocol_versions(&versions).expect("there's at least one version, and we know all of them");
        let mut config = builder.dangerous().with_custom_certificate_verifier(Arc::new(checker)).with_no_client_auth();
        config.alpn_protocols = vec![PROTOCOL.to_vec()];
        config.enable_sni = encryption.sends_name;
        config.kx_selector = &AllUsual;
        Ok(Config { client: Arc::new(config), is_checked })
    }
}

fn authorities(path: &PathBuf) -> Result<Vec<CertificateDer<'static>>> {
    let read = CertificateDer::pem_file_iter(path).and_then(|certificates| certificates.collect::<std::result::Result<Vec<_>, _>>());
    match read {
        Ok(certificates) if !certificates.is_empty() => Ok(certificates),
        Ok(_) => wrong(format!("there's no certificate in `{}`", path.display())),
        Err(error) => wrong(format!("can't read certificates from `{}`, which say who the server may be: {error}. There's also `sslrootcert=system`, for the same ones that browsers trust", path.display())),
    }
}

impl Tls {
    /// If the host isn't called like a host can be called, its address has to do. No certificate would be for such a name anyway.
    pub fn new(config: &Config, host: &str, address: IpAddr, is_direct: bool) -> Tls {
        let name = ServerName::try_from(host.to_string()).unwrap_or(ServerName::IpAddress(address.into()));
        Tls { config: config.client.clone(), name, is_checked: config.is_checked, is_direct }
    }

    /// Whether the server can do it. Without asking, it has to.
    ///
    /// Everybody in between could have sent the answer. So it only says yes or no, and there's nothing in an error that anybody should read. Only that byte is taken from the stream: whatever came
    /// with it has to be a part of the encryption, or fails there.
    pub async fn is_possible(&self, stream: &mut TcpStream) -> io::Result<bool> {
        if self.is_direct {
            return Ok(true);
        }
        stream.write_all(&REQUEST).await?;
        let mut answer = [0];
        match (stream.read(&mut answer).await?, answer) {
            (0, _) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the server has closed it")),
            (_, [b'S']) => Ok(true),
            (_, [b'N']) => Ok(false),
            (_, [b'E']) => Err(io::Error::other("the server has an error if it's asked for encryption")),
            _ => Err(io::Error::other("the server doesn't speak the protocol of PostgreSQL")),
        }
    }

    pub async fn encrypt(&self, stream: TcpStream) -> io::Result<(TlsStream<TcpStream>, Peer)> {
        let connected = TlsConnector::from(self.config.clone()).connect(self.name.clone(), stream).await;
        let stream = connected.map_err(|error| io::Error::other(format!("there's no encryption: {}", why(&error))))?;
        let session = stream.get_ref().1;
        let certificate = session.peer_certificates().and_then(|all| all.first()).expect("without a certificate, it fails").clone().into_owned();
        let knows_protocol = session.alpn_protocol() == Some(PROTOCOL);
        if self.is_direct && !knows_protocol {
            return Err(io::Error::other("the server doesn't say that it's PostgreSQL, as `sslnegotiation=direct` needs it. That's possible from version 17 on"));
        }
        let hash = Certificate::new(&certificate).and_then(Certificate::hash);
        Ok((stream, Peer { hash, certificate, knows_protocol }))
    }
}

/// In words that help, for what happens often.
fn why(error: &io::Error) -> String {
    let Some(rustls::Error::InvalidCertificate(reason)) = error.get_ref().and_then(|error| error.downcast_ref()) else { return error.to_string() };
    match reason {
        CertificateError::Other(other) => other.0.to_string(),
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => "the certificate of the server has expired".into(),
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => "the certificate of the server isn't good yet. Is the clock right?".into(),
        _ => error.to_string(),
    }
}

/// Before we know a server, it gets a key for each group that one of them wants. The versions before 18 only take P-256, and others prefer X25519. With the wrong one, it would take another round
/// trip. It's one of the few things that are cheaper to calculate than to wait for.
#[derive(Debug)]
struct AllUsual;

impl KeyShareSelector for AllUsual {
    fn select_key_shares(&self, hint: Option<usize>, supported: &[&'static dyn SupportedKxGroup]) -> KeyShareSelection {
        if let Some(hint) = hint {
            return KeyShareSelection::new().with(hint);
        }
        let usual = [NamedGroup::X25519MLKEM768, NamedGroup::X25519, NamedGroup::secp256r1];
        let positions = supported.iter().enumerate().filter(|(_, group)| usual.contains(&group.name()));
        positions.fold(KeyShareSelection::new(), |all, (position, _)| all.with(position))
    }
}

/// Decides whether a server is the right one.
#[derive(Debug)]
struct Checker {
    /// Whom we trust. `None` if we talk to anybody, as with `sslmode=require` and no file.
    roots: Option<RootCertStore>,
    /// The same, if they're from this file.
    trusted: Vec<CertificateDer<'static>>,
    from: Option<PathBuf>,
    checks_name: bool,
    algorithms: WebPkiSupportedAlgorithms,
}

fn other(what: impl Into<String>) -> rustls::Error {
    let error: Box<dyn std::error::Error + Send + Sync> = what.into().into();
    CertificateError::Other(rustls::OtherError(error.into())).into()
}

impl ServerCertVerifier for Checker {
    fn verify_server_cert(&self, server: &CertificateDer, between: &[CertificateDer], host: &ServerName, _: &[u8], now: UnixTime) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let Some(roots) = &self.roots else { return Ok(ServerCertVerified::assertion()) };
        let from = self.from.as_ref().map_or("public authorities".into(), |path| format!("`{}`", path.display()));
        let parsed = ParsedCertificate::try_from(server);
        let checked = parsed.as_ref().map_err(Clone::clone).and_then(|parsed| verify_server_cert_signed_by_trust_anchor(parsed, roots, between, now, self.algorithms.all));
        match checked {
            Ok(()) => {}
            // Somebody has made a certificate for only this server, and it's in the file. It's also its own authority then, or of version 1, which isn't how it should be. But nobody is trusted who isn't
            // in there, and only the dates are left to check.
            Err(rustls::Error::InvalidCertificate(CertificateError::Other(_))) if self.trusted.contains(server) => {
                let [start, end] = Certificate::new(server).and_then(Certificate::dates).ok_or(CertificateError::BadEncoding)?;
                match now.as_secs() as i64 {
                    now if now < start => return Err(CertificateError::NotValidYet.into()),
                    now if now > end => return Err(CertificateError::Expired.into()),
                    _ => {}
                }
            }
            Err(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer)) => {
                return Err(other(format!("the certificate of the server isn't from anybody in {from}")));
            }
            Err(rustls::Error::InvalidCertificate(CertificateError::Other(error))) => {
                return Err(other(match error.to_string() {
                    error if error == "CaUsedAsEndEntity" => format!("the certificate of the server is for an authority, and it isn't in {from} itself"),
                    error if error == "UnsupportedCertVersion" => "the certificate of the server can't be checked, because it's one of version 1. Newer versions of `openssl` make better ones".into(),
                    error => format!("the certificate of the server can't be checked: {error}"),
                }));
            }
            Err(error) => return Err(error),
        }
        if self.checks_name {
            let (name, is_address) = match host {
                ServerName::DnsName(name) => (name.as_ref().to_string(), false),
                ServerName::IpAddress(address) => (IpAddr::from(*address).to_string(), true),
                _ => return Err(other("the host has a name that no certificate can have")),
            };
            let is_right = parsed.is_ok_and(|parsed| verify_server_name(&parsed, host).is_ok()) || Certificate::new(server).is_some_and(|certificate| certificate.is_for(&name, is_address));
            if !is_right {
                return Err(other(format!("the certificate of the server isn't for `{name}`, as `sslmode=verify-full` wants it")));
            }
        }
        Ok(ServerCertVerified::assertion())
    }

    /// Not through `rustls`, because that would only take certificates that it can check. Without [`roots`](Self::roots), an older one is fine as well.
    fn verify_tls12_signature(&self, message: &[u8], server: &CertificateDer, signed: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let (algorithm, key) = Certificate::new(server).and_then(|certificate| certificate.key()).ok_or(CertificateError::BadEncoding)?;
        let possible = self.algorithms.mapping.iter().filter(|(scheme, _)| *scheme == signed.scheme).flat_map(|(_, algorithms)| *algorithms);
        let mut fitting = possible.filter(|possible| *possible.public_key_alg_id() == *algorithm);
        if fitting.any(|algorithm| algorithm.verify_signature(key, message, signed.signature()).is_ok()) { Ok(HandshakeSignatureValid::assertion()) } else { Err(CertificateError::BadSignature.into()) }
    }

    fn verify_tls13_signature(&self, message: &[u8], server: &CertificateDer, signed: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        let certificate = Certificate::new(server).ok_or(CertificateError::BadEncoding)?;
        verify_tls13_signature_with_raw_key(message, &SubjectPublicKeyInfoDer::from(certificate.whole_key), signed, &self.algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algorithms.supported_schemes()
    }
}
