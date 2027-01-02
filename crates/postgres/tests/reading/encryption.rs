//! TLS with a real server, and with others that shouldn't be trusted.

use crate::common::{ENCODED, PASSWORD, Postgres, Proxy, connect, open, settings, trips, value};
use postgres::{Connection, Environment, Error, Query, Result, Server, Settings};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command, sync::{Arc, LazyLock, Mutex}, time::Duration};
use tokio::{io::{AsyncReadExt, AsyncWriteExt, copy, split}, net::{TcpListener, TcpStream}, time::sleep};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{ServerConfig, crypto::aws_lc_rs::default_provider, pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject}},
};

/// Runs `openssl` in a folder.
fn openssl(folder: &Path, arguments: &str) {
    let output = Command::new("openssl").args(arguments.split_whitespace()).current_dir(folder).output().unwrap();
    assert!(output.status.success(), "{arguments}: {}", String::from_utf8_lossy(&output.stderr));
}

/// How a certificate is made: its key, for which name, and what else `openssl x509` or `openssl req -x509` should do.
const CERTIFICATES: [(&str, &str, &str, &str); 16] = [
    ("usual", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=other", "-extfile names -sha256"),
    ("rsa", "rsa:2048", "/CN=other", "-extfile names -sha512"),
    ("p-384", "ec -pkeyopt ec_paramgen_curve:P-384", "/CN=other", "-extfile names -sha384"),
    ("ed25519", "ed25519", "/CN=other", "-extfile names"),
    ("common", "ec -pkeyopt ec_paramgen_curve:P-256", "/O=Shop/CN=DB.test/OU=x", ""),
    ("common-wild", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=*.wild.test", ""),
    ("common-address", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=127.0.0.1", ""),
    ("as-text", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=x", "-extfile address"),
    ("expired", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=other", "-extfile names -not_before 20200101000000Z -not_after 20210101000000Z"),
    // Not from our authority.
    ("alone", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=db.test", "-x509"),
    ("alone-expired", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=db.test", "-x509 -not_before 20200101000000Z -not_after 20210101000000Z"),
    ("pss", "rsa:2048", "/CN=db.test", "-x509 -sigopt rsa_padding_mode:pss -sha384"),
    ("first-version", "rsa:2048", "/CN=db.test", "-x509v1 -config nothing"),
    ("first-expired", "rsa:2048", "/CN=db.test", "-x509v1 -config nothing -not_before 20200101000000Z -not_after 20210101000000Z"),
    ("first-later", "rsa:2048", "/CN=db.test", "-x509v1 -config nothing -not_before 21000101000000Z -not_after 21010101000000Z"),
    ("between", "ec -pkeyopt ec_paramgen_curve:P-256", "/CN=other", "-extfile names"),
];

fn make_certificates(folder: &Path) {
    fs::write(folder.join("names"), "subjectAltName=DNS:db.test,DNS:*.wild.test,IP:127.0.0.1\n").unwrap();
    fs::write(folder.join("address"), "subjectAltName=DNS:127.0.0.1\n").unwrap();
    fs::write(folder.join("nothing"), "[req]\ndistinguished_name=name\n[name]\n").unwrap();
    fs::write(folder.join("authority"), "basicConstraints=critical,CA:TRUE\n").unwrap();
    let new_key = |name: &str, kind: &str| format!("-newkey {kind} -noenc -keyout {name}.key");
    let p_256 = "ec -pkeyopt ec_paramgen_curve:P-256";
    openssl(folder, &format!("req -x509 {} -subj /CN=Authority -out root.crt", new_key("root", p_256)));
    openssl(folder, &format!("req {} -subj /CN=Middle -out middle.csr", new_key("middle", p_256)));
    openssl(folder, "x509 -req -in middle.csr -CA root.crt -CAkey root.key -out middle.crt -extfile authority");
    for (name, key, subject, options) in CERTIFICATES {
        if options.starts_with("-x509") {
            openssl(folder, &format!("req {options} {} -subj {subject} -out {name}.crt", new_key(name, key)));
            continue;
        }
        openssl(folder, &format!("req {} -subj {subject} -out {name}.csr", new_key(name, key)));
        let authority = if name == "between" { "middle" } else { "root" };
        openssl(folder, &format!("x509 -req -in {name}.csr -CA {authority}.crt -CAkey {authority}.key {options} -out {name}.crt"));
        fs::set_permissions(folder.join(format!("{name}.key")), fs::Permissions::from_mode(0o600)).unwrap();
    }
    let [end, middle] = ["between.crt", "middle.crt"].map(|name| fs::read_to_string(folder.join(name)).unwrap());
    fs::write(folder.join("between.crt"), end + &middle).unwrap();
}

/// Like the versions before 18, it only takes P-256 for the keys of a connection.
pub static SERVER: LazyLock<Option<Postgres>> = LazyLock::new(|| start("ssl_groups = 'prime256v1'"));

pub fn start(options: &str) -> Option<Postgres> {
    if Command::new("openssl").arg("version").output().is_err() {
        eprintln!("Left out, because there's no openssl for making certificates");
        return None;
    }
    Postgres::start(&format!("ssl = on\nssl_cert_file = 'usual.crt'\nssl_key_file = 'usual.key'\n{options}"), make_certificates)
}

/// The same host with a name, and with settings.
pub fn with(server: &Postgres, user: &str, host: &str, settings: &str) -> String {
    let password = if user == "trusted" { String::new() } else { format!(":{ENCODED}") };
    format!("postgres://{user}{password}@{host}/postgres?hostaddr=127.0.0.1&port={}&{settings}", server.port)
}

async fn attempt(url: &str) -> Result<Connection> {
    let result = connect(url).await;
    if let Err(error) = &result {
        assert!(!format!("{error} {error:?}").contains(PASSWORD), "{error}");
    }
    result
}

/// What the server says about the encryption.
async fn version(connection: &mut Connection) -> String {
    value(connection, "SELECT CASE WHEN ssl THEN version ELSE 'none' END FROM pg_stat_ssl WHERE pid = pg_backend_pid()").await
}

#[tokio::test(flavor = "multi_thread")]
async fn modes() {
    let (Some(server), Some(without)) = (&*SERVER, Postgres::start("ssl = off", |_| {})) else { return };
    let tls = Ok("TLSv1.3");
    let [checked, checked_name] = ["verify-ca", "verify-full&host=db.test"].map(|mode| format!("{mode}&sslrootcert={}/root.crt", server.folder.display()));
    for (user, mode, expected, expected_without) in [
        ("trusted", "disable", Ok("none"), Ok("none")),
        ("trusted", "allow", Ok("none"), Ok("none")),
        ("trusted", "prefer", tls, Ok("none")),
        ("trusted", "require", tls, Err("can't encrypt the connection")),
        ("trusted", &checked, tls, Err("can't encrypt the connection")),
        ("trusted", &checked_name, tls, Err("can't encrypt the connection")),
        // Only with encryption.
        ("encrypted", "disable", Err("no encryption (28000)"), Err("no encryption (28000)")),
        ("encrypted", "allow", tls, Err("no encryption (28000)")),
        ("encrypted", "prefer", tls, Err("no encryption (28000)")),
        ("encrypted", "require", tls, Err("can't encrypt the connection")),
        // Only without.
        ("open", "disable", Ok("none"), Ok("none")),
        ("open", "allow", Ok("none"), Ok("none")),
        ("open", "prefer", Ok("none"), Ok("none")),
        ("open", "require", Err("SSL encryption (28000)"), Err("can't encrypt the connection")),
        ("nobody", "prefer", Err("SSL encryption (28000)"), Err("no encryption (28000)")),
    ] {
        for (server, expected) in [(server, expected), (&without, expected_without)] {
            let result = match attempt(&with(server, user, "localhost", &format!("sslmode={mode}"))).await {
                Ok(mut connection) => Ok(version(&mut connection).await),
                Err(error) => Err(error.to_string()),
            };
            match (&result, expected) {
                (Ok(result), Ok(expected)) => assert_eq!(result, expected, "{user}, {mode}"),
                (Err(result), Err(expected)) => assert!(result.contains(expected), "{user}, {mode}: {result}"),
                _ => panic!("{user}, {mode}: {result:?}"),
            }
        }
    }
    let mut older = open(&with(server, "scram", "localhost", "sslmode=require&ssl_max_protocol_version=TLSv1.2&channel_binding=require")).await;
    assert_eq!(version(&mut older).await, "TLSv1.2");
    // A socket is never encrypted, and it doesn't have to be.
    assert_eq!(version(&mut open(&(server.local_url("scram") + "&sslmode=require")).await).await, "none");
    // Many rows, in both directions.
    let mut connection = open(&with(server, "trusted", "localhost", "sslmode=require")).await;
    connection.send(&[Query::new("SELECT repeat('x', 1000) FROM generate_series(1, 50000)"); 3]).unwrap();
    assert_eq!(connection.tables(200 << 20).await.unwrap().iter().map(|table| table.rows.len()).collect::<Vec<_>>(), [50_000; 3]);
}

/// Whoever knows the key can cancel everything on that connection, so nobody may be able to read it.
#[tokio::test(flavor = "multi_thread")]
async fn cancelling() {
    let Some(server) = &*SERVER else { return };
    let proxy = Proxy::start(server.port, Duration::ZERO).await;
    for (mode, is_encrypted) in [("disable", false), ("prefer", true), ("require", true), ("require&sslnegotiation=direct", true)] {
        let url = with(server, "scram", "localhost", &format!("sslmode={mode}")).replace(&server.port.to_string(), &proxy.port.to_string());
        let mut connection = open(&url).await;
        connection.send(&[Query::new("SELECT pg_sleep(60)")]).unwrap();
        connection.flush().await;
        sleep(Duration::from_millis(100)).await;
        proxy.seen.sent.lock().unwrap().clear();
        connection.canceller().cancel().await.unwrap();
        assert!(matches!(connection.tables(1000).await, Err(Error::Server(error)) if error.is_cancelled()), "{mode}");
        // The number that says what it is.
        let sent = proxy.seen.sent.lock().unwrap().clone();
        assert!(sent.windows(4).any(|window| window == 80_877_102i32.to_be_bytes()) != is_encrypted && !sent.is_empty(), "{mode}");
    }
}

/// All kinds of certificates, one after the other in the same server.
#[tokio::test(flavor = "multi_thread")]
async fn certificates() {
    let Some(server) = start("") else { return };
    let folder = server.folder.display();
    let mut control = open(&server.local_url("trusted")).await;
    let root = format!("sslrootcert={folder}/root.crt");
    let own = |name: &str| format!("sslrootcert={folder}/{name}.crt");
    let missing = format!("sslrootcert={folder}/missing.crt");
    // Who is allowed, for which host, and what happens with `verify-ca` and `verify-full`.
    let unknown = Err("the certificate of the server isn't from anybody in `");
    let name = Err("isn't for `");
    let cases: Vec<(&str, String, &str, [std::result::Result<(), &str>; 2])> = vec![
        ("usual", root.clone(), "db.test", [Ok(()), Ok(())]),
        ("usual", root.clone(), "DB.Test", [Ok(()), Ok(())]),
        ("usual", root.clone(), "a.wild.test", [Ok(()), Ok(())]),
        ("usual", root.clone(), "a.b.wild.test", [Ok(()), name]),
        ("usual", root.clone(), "wild.test", [Ok(()), name]),
        ("usual", root.clone(), "127.0.0.1", [Ok(()), Ok(())]),
        // The names count, and not the common one.
        ("usual", root.clone(), "other", [Ok(()), name]),
        ("usual", root.clone(), "not a name", [Ok(()), Ok(())]),
        ("usual", own("alone"), "db.test", [unknown, unknown]),
        ("usual", missing.clone(), "db.test", [Err("can't read certificates from"), Err("can't read certificates from")]),
        ("usual", format!("sslrootcert={folder}/usual.key"), "db.test", [Err("there's no certificate in"), Err("there's no certificate in")]),
        ("rsa", root.clone(), "db.test", [Ok(()), Ok(())]),
        ("p-384", root.clone(), "db.test", [Ok(()), Ok(())]),
        ("between", root.clone(), "db.test", [Ok(()), Ok(())]),
        ("common", root.clone(), "db.test", [Ok(()), Ok(())]),
        ("common", root.clone(), "shop", [Ok(()), name]),
        ("common-wild", root.clone(), "a.wild.test", [Ok(()), Ok(())]),
        ("common-wild", root.clone(), "a.b.wild.test", [Ok(()), name]),
        ("common-wild", root.clone(), "wild.test", [Ok(()), name]),
        ("common-address", root.clone(), "127.0.0.1", [Ok(()), Ok(())]),
        ("common-address", root.clone(), "db.test", [Ok(()), name]),
        ("as-text", root.clone(), "127.0.0.1", [Ok(()), Ok(())]),
        ("as-text", root.clone(), "x", [Ok(()), name]),
        ("expired", root.clone(), "db.test", [Err("has expired"), Err("has expired")]),
        ("alone", own("alone"), "db.test", [Ok(()), Ok(())]),
        ("alone", own("alone"), "a.test", [Ok(()), name]),
        ("alone", root.clone(), "db.test", [Err("is for an authority, and it isn't in `"), Err("is for an authority, and it isn't in `")]),
        ("alone-expired", own("alone-expired"), "db.test", [Err("has expired"), Err("has expired")]),
        ("pss", own("pss"), "db.test", [Ok(()), Ok(())]),
        ("first-version", root.clone(), "db.test", [Err("one of version 1"), Err("one of version 1")]),
        ("first-version", own("first-version"), "db.test", [Ok(()), Ok(())]),
        ("first-expired", own("first-expired"), "db.test", [Err("has expired"), Err("has expired")]),
        ("first-later", own("first-later"), "db.test", [Err("isn't good yet"), Err("isn't good yet")]),
        ("ed25519", root.clone(), "db.test", [Ok(()), Ok(())]),
    ];
    let mut current = "";
    for (certificate, roots, host, expected) in &cases {
        if current != *certificate {
            let loaded = "SELECT pg_conf_load_time()::text";
            let before = value(&mut control, loaded).await;
            for (setting, ending) in [("ssl_cert_file", "crt"), ("ssl_key_file", "key")] {
                crate::common::ask(&mut control, &format!("ALTER SYSTEM SET {setting} = '{certificate}.{ending}'")).await.unwrap();
            }
            value(&mut control, "SELECT pg_reload_conf()").await;
            crate::common::until("the server should read its settings again", async || value(&mut open(&server.local_url("trusted")).await, loaded).await != before).await;
            current = certificate;
            // Without a file, anybody is fine, and the password is still bound to the certificate. With Ed25519, that's not defined.
            for version in ["TLSv1.2", "TLSv1.3"] {
                let versions = format!("sslmode=require&ssl_min_protocol_version={version}&ssl_max_protocol_version={version}");
                let bound = attempt(&with(&server, "scram", "localhost", &format!("{versions}&channel_binding=require"))).await;
                match bound {
                    Ok(mut connection) => assert_eq!(crate::common::value(&mut connection, "SELECT version FROM pg_stat_ssl WHERE pid = pg_backend_pid()").await, version, "{certificate}"),
                    Err(error) => assert!(*certificate == "ed25519" && error.to_string().contains("a certificate that isn't for Ed25519"), "{certificate}: {error}"),
                }
                attempt(&with(&server, "scram", "localhost", &versions)).await.unwrap_or_else(|error| panic!("{certificate}: {error}"));
            }
        }
        for (mode, expected) in ["verify-ca", "verify-full"].into_iter().zip(expected) {
            let result = attempt(&with(&server, "scram", &host.replace(' ', "%20"), &format!("sslmode={mode}&{roots}"))).await;
            match (result, expected) {
                (Ok(_), Ok(())) => {}
                (Err(error), Err(expected)) if error.to_string().contains(expected) => {}
                (result, _) => panic!("{certificate}, {roots}, {host}, {mode}: {:?}", result.map(|_| ())),
            }
        }
    }
    // With a file, `require` looks at it as well, and with public authorities, it can only be a server that everybody knows.
    let error = attempt(&with(&server, "scram", "db.test", &format!("sslmode=require&{}", own("usual")))).await.err().unwrap().to_string();
    assert!(error.contains("isn't from anybody in"), "{error}");
    let home = server.folder.join("home");
    fs::create_dir_all(home.join(".postgresql")).unwrap();
    let environment = Environment { home: Some(home.clone()), ..Environment::default() };
    for (file, is_right) in [("root.crt", true), ("usual.crt", false)] {
        fs::copy(server.folder.join(file), home.join(".postgresql/root.crt")).unwrap();
        for mode in ["require", "verify-ca"] {
            // No name is checked in both of them.
            let settings = Settings::new(&with(&server, "scram", "nobody.test", &format!("sslmode={mode}")), "tests", &environment).unwrap();
            let result = Server::new(settings).unwrap().connect(&[]).await.map(|_| ()).map_err(|error| error.to_string());
            assert!(if is_right { result.is_ok() } else { result.as_ref().is_err_and(|error| error.contains("isn't from anybody in")) }, "{file}, {mode}: {result:?}");
        }
    }
    let error = attempt(&with(&server, "scram", "db.test", "sslrootcert=system")).await.err().unwrap().to_string();
    assert!(error.contains("isn't from anybody in public authorities"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn round_trips() {
    let Some(server) = &*SERVER else { return };
    let proxy = Proxy::start(server.port, Duration::from_millis(10)).await;
    for (user, settings, expected) in [
        // Asking for encryption, encrypting, and logging in.
        ("trusted", "sslmode=require", 3),
        ("trusted", "sslmode=require&sslnegotiation=direct", 2),
        ("trusted", "sslmode=require&ssl_max_protocol_version=TLSv1.2", 4),
        ("scram", "sslmode=require", 5),
        ("scram", "sslmode=require&sslnegotiation=direct", 4),
    ] {
        let url = with(server, user, "localhost", settings).replace(&server.port.to_string(), &proxy.port.to_string());
        let connection = attempt(&url).await.unwrap();
        assert_eq!(proxy.seen.take(), (1, expected), "{user}, {settings}");
        connection.close().await;
        sleep(Duration::from_millis(50)).await;
        proxy.seen.take();
    }
    // Together with a query, and then again when the server is known already. If we don't know yet who it is, it doesn't get the query before it has proven that.
    // These numbers are in `docs/research/20261230-postgresql.md`.
    let root = format!("sslmode=verify-ca&sslrootcert={}/root.crt", server.folder.display());
    for (user, settings, first, later) in [
        ("trusted", "sslmode=require", 4, 2),
        ("plain", "sslmode=require", 4, 2),
        ("md5", "sslmode=require", 4, 3),
        ("scram", "sslmode=require", 6, 3),
        ("scram", &root, 5, 3),
        ("scram", "sslmode=require&sslnegotiation=direct", 5, 3),
        ("scram", "sslmode=require&ssl_max_protocol_version=TLSv1.2", 7, 4),
    ] {
        let url = with(server, user, "localhost", settings);
        assert_eq!(trips(&proxy, server.port, &url).await, [(1, first), (1, later), (1, later)], "{user}, {settings}");
    }
}

/// Somebody in between with a certificate of their own, who passes on everything else. They can also say that encryption may start without asking. Returns their port, and what they have read.
pub async fn in_between(server: &Postgres, is_direct: bool) -> (u16, Arc<Mutex<Vec<u8>>>) {
    let certificate = CertificateDer::from_pem_file(server.folder.join("alone.crt")).unwrap();
    let key = PrivateKeyDer::from_pem_file(server.folder.join("alone.key")).unwrap();
    let provider = Arc::new(default_provider());
    let mut config = ServerConfig::builder_with_provider(provider.clone()).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(vec![certificate], key).unwrap();
    if is_direct {
        config.alpn_protocols = vec![b"postgresql".to_vec()];
    }
    let mut roots = tokio_rustls::rustls::RootCertStore::empty();
    roots.add(CertificateDer::from_pem_file(server.folder.join("root.crt")).unwrap()).unwrap();
    let client = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (own, port) = (listener.local_addr().unwrap().port(), server.port);
    let read = Arc::new(Mutex::new(Vec::<u8>::new()));
    let seen = read.clone();
    tokio::spawn(async move {
        while let Ok((mut from, _)) = listener.accept().await {
            let mut to = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            let (mut request, mut answer) = ([0, 0, 0, 8, 4, 210, 22, 47], [0]);
            // That's how encryption starts.
            from.peek(&mut answer).await.unwrap();
            let is_asked = answer != [22];
            if is_asked {
                from.read_exact(&mut request).await.unwrap();
            }
            to.write_all(&request).await.unwrap();
            to.read_exact(&mut answer).await.unwrap();
            if is_asked {
                from.write_all(&answer).await.unwrap();
            }
            let from = TlsAcceptor::from(Arc::new(config.clone())).accept(from).await.unwrap();
            let to = TlsConnector::from(Arc::new(client.clone())).connect(ServerName::try_from("db.test").unwrap(), to).await.unwrap();
            let ((mut from_client, mut to_client), (mut from_server, mut to_server)) = (split(from), split(to));
            let there = async {
                let mut buffer = vec![0; 10_000];
                while let Ok(count @ 1..) = from_client.read(&mut buffer).await {
                    seen.lock().unwrap().extend(&buffer[..count]);
                    to_server.write_all(&buffer[..count]).await.unwrap();
                }
            };
            tokio::select! {
                _ = there => {}
                _ = copy(&mut from_server, &mut to_client) => {}
            }
        }
    });
    (own, read)
}

/// Without a file, we can't know that it isn't the server, but the password only works for that certificate.
#[tokio::test(flavor = "multi_thread")]
async fn somebody_in_between() {
    let Some(server) = &*SERVER else { return };
    let ((own, read), port) = (in_between(server, false).await, server.port);
    let through = |settings: &str| with(server, "scram", "db.test", settings).replace(&port.to_string(), &own.to_string());
    let remote = Server::new(settings(&through("sslmode=require"))).unwrap();
    let error = remote.connect(&[Query::new("SELECT 'something private'")]).await.err().unwrap();
    assert!(matches!(&error, Error::Server(error) if error.message.contains("SCRAM channel binding check failed")), "{error}");
    // They could read our name, but not what we want to know.
    let has = |text: &str| read.lock().unwrap().windows(text.len()).any(|window| window == text.as_bytes());
    assert!(has("SCRAM-SHA-256-PLUS") && !has("private"));
    // That's what it protects from.
    let remote = Server::new(settings(&through("sslmode=require&channel_binding=disable"))).unwrap();
    // The second time, it has to ask for encryption again, because this one hasn't said that it can start directly. Servers before version 17 don't either.
    for _ in 0..2 {
        remote.connect(&[]).await.unwrap();
    }
    let error = attempt(&through(&format!("sslmode=verify-ca&sslrootcert={}/root.crt", server.folder.display()))).await.err().unwrap();
    assert!(error.to_string().contains("it isn't in `"), "{error}");
}

/// Everybody in between could have written what comes before the encryption.
#[tokio::test]
async fn before_encryption() {
    for (answer, expected) in [
        (&b"E\0\0\0\x20SFATAL\0Mcall this number\0\0"[..], "the server has an error if it's asked for encryption"),
        (b"HTTP/1.1 400 Bad Request", "doesn't speak the protocol"),
        (b"N", "can't encrypt the connection"),
        (b"", "the server has closed it"),
        // Something that wasn't encrypted, right after the answer.
        (b"SR\0\0\0\x08\0\0\0\0Z\0\0\0\x05I", "there's no encryption"),
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("postgres://anna:{ENCODED}@127.0.0.1:{}/x?sslmode=require", listener.local_addr().unwrap().port());
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 8];
            stream.read_exact(&mut request).await.unwrap();
            stream.write_all(answer).await.unwrap();
            stream.shutdown().await.unwrap();
            // Nothing in here was readable.
            let mut rest = vec![];
            _ = stream.read_to_end(&mut rest).await;
            assert!(!rest.windows(4).any(|window| window == b"anna"));
        };
        let (_, result) = tokio::join!(server, attempt(&url));
        let error = result.err().unwrap().to_string();
        assert!(error.contains(expected) && !error.contains("number"), "{answer:?}: {error}");
    }
}
