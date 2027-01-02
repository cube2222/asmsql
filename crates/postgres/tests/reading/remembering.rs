//! What's remembered about servers between two calls. Each call is a [`Server`] of its own here, and they only share the file.

use crate::{
    common::{ENCODED, PASSWORD, Postgres, Proxy, ask, open, settings, until, value},
    encryption::{SERVER, in_between, start, with},
};
use postgres::{Connection, Error, Memory, Postgres as Source, Query, Result, Server};
use runtime::{Cancel, Engine, Options};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering::SeqCst}},
    time::{Duration, Instant},
};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener};

/// A file in a folder of its own, and all warnings.
struct File {
    path: PathBuf,
    memory: Memory,
    warnings: Arc<Mutex<Vec<String>>>,
}

impl File {
    fn new() -> File {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        // Whatever starts with `pg-` and a number is removed together with the servers.
        let path = std::env::temp_dir().join(format!("pg-{}-memory-{}/servers", std::process::id(), COUNT.fetch_add(1, SeqCst)));
        let warnings = Arc::new(Mutex::new(vec![]));
        let all = warnings.clone();
        File { memory: Memory::new(&path, move |text| all.lock().unwrap().push(text.to_string())), path, warnings }
    }

    fn folder(&self) -> &Path {
        self.path.parent().unwrap()
    }

    /// Without the header.
    fn text(&self) -> String {
        fs::read_to_string(&self.path).unwrap_or_default().lines().skip(1).collect::<Vec<_>>().join("\n")
    }

    /// As if somebody else had written it: everything about a server on this port.
    fn write(&self, port: u16, mode: &str, way: &str) {
        fs::create_dir_all(self.folder()).unwrap();
        fs::write(&self.path, ["127.0.0.1", "localhost", "db.test"].map(|name| format!("{name}\t{port}\t{mode}\t{way}\n")).concat()).unwrap();
    }

    fn warnings(&self) -> usize {
        std::mem::take(&mut *self.warnings.lock().unwrap()).len()
    }

    /// Connects as a new call would, and asks something. Everything is written after that.
    async fn open(&self, url: &str, sql: &str) -> Result<(Connection, String)> {
        let server = Server::new(settings(url))?.with_memory(Some(self.memory.clone()));
        let connected = server.connect(&[Query::new(sql).as_text()]).await;
        server.settle().await;
        let mut connection = connected?;
        let found = connection.tables(1000).await?[0].rows[0][0].clone().unwrap();
        Ok((connection, String::from_utf8(found).unwrap()))
    }

    async fn call(&self, url: &str, sql: &str) -> Result<String> {
        let (connection, found) = self.open(url, sql).await?;
        connection.close().await;
        Ok(found)
    }

    /// How many connections and round trips it takes until the result is there.
    async fn trips(&self, proxy: &Proxy, url: &str) -> (usize, usize) {
        proxy.seen.take();
        let (connection, found) = self.open(url, "SELECT 5").await.unwrap_or_else(|error| panic!("{url}: {error}"));
        assert_eq!(found, "5");
        let trips = proxy.seen.take();
        connection.close().await;
        proxy.seen.end().await;
        trips
    }
}

impl Drop for File {
    fn drop(&mut self) {
        _ = fs::remove_dir_all(self.folder());
    }
}

/// The first call and the two after it. These numbers are in `docs/research/20261230-postgresql.md`.
#[tokio::test(flavor = "multi_thread")]
async fn round_trips() {
    let (Some(server), Some(without)) = (&*SERVER, Postgres::start("ssl = off", |_| {})) else { return };
    let root = format!("sslmode=verify-ca&sslrootcert={}/root.crt", server.folder.display());
    for (server, user, settings, first, later) in [
        (&without, "trusted", "sslmode=disable", 2, 1),
        (&without, "plain", "sslmode=disable", 2, 2),
        (&without, "md5", "sslmode=disable", 2, 2),
        (&without, "scram", "sslmode=disable", 3, 2),
        // It could encrypt by now, so it's always asked.
        (&without, "trusted", "sslmode=prefer", 3, 2),
        (&without, "scram", "sslmode=prefer", 4, 3),
        (server, "trusted", "sslmode=require", 4, 2),
        (server, "plain", "sslmode=require", 4, 3),
        (server, "md5", "sslmode=require", 4, 3),
        (server, "scram", "sslmode=require", 6, 4),
        (server, "scram", "sslmode=prefer", 6, 4),
        (server, "scram", &root, 5, 3),
        (server, "scram", "sslmode=require&sslnegotiation=direct", 5, 4),
        (server, "scram", "sslmode=require&ssl_max_protocol_version=TLSv1.2", 7, 5),
    ] {
        let (proxy, file) = (Proxy::start(server.port, Duration::from_millis(10)).await, File::new());
        let url = with(server, user, "localhost", settings).replace(&server.port.to_string(), &proxy.port.to_string());
        for expected in [first, later, later] {
            assert_eq!(file.trips(&proxy, &url).await, (1, expected), "{user}, {settings}");
        }
        let text = fs::read_to_string(&file.path).unwrap();
        assert!(!text.contains(PASSWORD) && !text.contains(ENCODED) && !text.contains("trusted"), "{text}");
        assert_eq!((file.warnings(), fs::metadata(&file.path).unwrap().permissions().mode() & 0o777, fs::metadata(file.folder()).unwrap().permissions().mode() & 0o777), (0, 0o600, 0o700));
    }
    // With `sslmode=allow`, it starts without encryption, which this server doesn't want from everybody.
    let (proxy, file) = (Proxy::start(server.port, Duration::from_millis(10)).await, File::new());
    let url = with(server, "encrypted", "localhost", "sslmode=allow").replace(&server.port.to_string(), &proxy.port.to_string());
    assert_eq!([file.trips(&proxy, &url).await, file.trips(&proxy, &url).await], [(2, 7), (1, 4)]);
}

/// Everything about a server can change between two calls. Then it takes one more connection, and the one after that is as quick as before.
#[tokio::test(flavor = "multi_thread")]
async fn servers_that_change() {
    let Some(server) = start("") else { return };
    let mut control = open(&server.local_url("trusted")).await;
    let mut change = async |(login, encrypts): (&str, bool)| {
        let loaded = "SELECT pg_conf_load_time()::text";
        let before = value(&mut control, loaded).await;
        fs::write(server.folder.join("pg_hba.conf"), format!("local all trusted trust\nhost all scram 127.0.0.1/32 {login}\n")).unwrap();
        ask(&mut control, &format!("ALTER SYSTEM SET ssl = {encrypts}")).await.unwrap();
        value(&mut control, "SELECT pg_reload_conf()").await;
        until("the server should read its settings again", async || value(&mut open(&server.local_url("trusted")).await, loaded).await != before).await;
    };
    let proxy = Proxy::start(server.port, Duration::from_millis(1)).await;
    let url = |mode: &str| with(&server, "scram", "localhost", &format!("sslmode={mode}")).replace(&server.port.to_string(), &proxy.port.to_string());
    let states = [(("trust", true), 2), (("password", true), 3), (("scram-sha-256", true), 4), (("trust", false), 2), (("password", false), 3), (("scram-sha-256", false), 3)];
    for (before, _) in states {
        for (after, trips) in states.into_iter().filter(|(after, _)| *after != before) {
            let file = File::new();
            change(before).await;
            file.trips(&proxy, &url("prefer")).await;
            change(after).await;
            proxy.seen.sent.lock().unwrap().clear();
            let (connections, _) = file.trips(&proxy, &url("prefer")).await;
            assert!(connections <= 2, "{before:?}, {after:?}");
            // Nobody gets the password who hasn't asked for it.
            let sent = proxy.seen.sent.lock().unwrap().clone();
            assert_eq!(sent.windows(PASSWORD.len()).any(|window| window == PASSWORD.as_bytes()), after == ("password", false), "{before:?}, {after:?}");
            // Only if it used to encrypt.
            assert_eq!(file.warnings(), (before.1 && !after.1) as usize, "{before:?}, {after:?}");
            assert_eq!(file.trips(&proxy, &url("prefer")).await, (1, trips), "{before:?}, {after:?}");
            assert_eq!(file.warnings(), 0);
        }
    }
    // That's what the settings are for.
    let file = File::new();
    change(("scram-sha-256", true)).await;
    file.trips(&proxy, &url("require")).await;
    change(("scram-sha-256", false)).await;
    let error = file.call(&url("require"), "SELECT 5").await.unwrap_err();
    assert!(error.to_string().contains("can't encrypt the connection") && file.warnings() == 0, "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn files_that_are_no_use() {
    let Some(server) = &*SERVER else { return };
    let (proxy, file) = (Proxy::start(server.port, Duration::from_millis(1)).await, File::new());
    let url = with(server, "scram", "localhost", "sslmode=require").replace(&server.port.to_string(), &proxy.port.to_string());
    assert_eq!(file.trips(&proxy, &url).await, (1, 6));
    let right = file.text();
    assert_eq!(right, format!("localhost\t{}\trequire\t127.0.0.1\tdirect\tSCRAM-SHA-256-PLUS,SCRAM-SHA-256", proxy.port));
    for broken in [&b"\xff\0\xff"[..], b"", b"localhost", &right.as_bytes()[..right.len() / 2]] {
        fs::write(&file.path, broken).unwrap();
        assert_eq!([file.trips(&proxy, &url).await, file.trips(&proxy, &url).await], [(1, 6), (1, 4)]);
        assert_eq!(file.text(), right);
    }
    // It makes sense, but is wrong.
    for (way, connections) in [
        ("127.0.0.1\tdirect\tnone", 2), ("127.0.0.1\tdirect\tSCRAM-SHA-256", 2), ("127.0.0.1\tdirect\tSCRAM-SHA-1", 2), ("127.0.0.1\tnone\tpassword", 1), ("127.0.0.1\tasked\tmd5", 1),
    ] {
        file.write(proxy.port, "require", way);
        assert_eq!(file.trips(&proxy, &url).await.0, connections, "{way}");
        assert_eq!(file.trips(&proxy, &url).await, (1, 4), "{way}");
    }
    // Nobody may write there, or there's no such place.
    let text = fs::read_to_string(&file.path).unwrap();
    fs::set_permissions(file.folder(), fs::Permissions::from_mode(0o500)).unwrap();
    file.write(proxy.port, "prefer", "127.0.0.1\tdirect\tnone");
    assert_eq!([file.trips(&proxy, &url).await, file.trips(&proxy, &url).await], [(1, 6); 2]);
    fs::set_permissions(file.folder(), fs::Permissions::from_mode(0o700)).unwrap();
    assert_ne!(fs::read_to_string(&file.path).unwrap(), text);
    let nowhere = File { path: "/proc/nothing/servers".into(), memory: Memory::new("/proc/nothing/servers", |_| {}), warnings: Arc::default() };
    assert_eq!(nowhere.trips(&proxy, &url).await, (1, 6));
}

/// A wrong password is only tried once, and a server of the wrong kind is only asked once.
#[tokio::test(flavor = "multi_thread")]
async fn no_second_attempt() {
    let Some(server) = &*SERVER else { return };
    let (proxy, file) = (Proxy::start(server.port, Duration::ZERO).await, File::new());
    let url = with(server, "scram", "localhost", "sslmode=require").replace(&server.port.to_string(), &proxy.port.to_string());
    file.trips(&proxy, &url).await;
    let error = file.call(&url.replace(ENCODED, "wrong-one"), "SELECT 5").await.unwrap_err();
    assert!(matches!(error, Error::Server(error) if error.code == "28P01"));
    assert_eq!(proxy.seen.take().0, 1);
    let error = file.call(&format!("{url}&target_session_attrs=standby"), "SELECT 5").await.unwrap_err();
    assert!(error.to_string().contains("it isn't the kind of server"), "{error}");
    assert_eq!(proxy.seen.take().0, 1);
}

/// Somebody has changed the file, or has an address now that used to be the server's. They don't get anything that they wouldn't get without the file.
#[tokio::test(flavor = "multi_thread")]
async fn somebody_else() {
    let Some(server) = &*SERVER else { return };
    // It's an address that the name doesn't have, so nobody goes there.
    let (elsewhere, file) = (TcpListener::bind(("127.0.0.2", server.port)).await.unwrap(), File::new());
    for way in ["127.0.0.2\tdirect\tnone", "127.0.0.2\tnone\tpassword"] {
        file.write(server.port, "require", way);
        let url = format!("postgres://scram:{ENCODED}@localhost:{}/postgres?sslmode=require", server.port);
        assert_eq!(file.call(&url, "SELECT 5").await.unwrap(), "5");
        assert!(file.text().contains("\t127.0.0.1\t"));
    }
    assert!(tokio::time::timeout(Duration::from_millis(50), elsewhere.accept()).await.is_err());

    // Somebody reads everything and never answers. Without the file, they'd get the first message, which has no password. If the settings want more than that, they get no queries either.
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = silent.local_addr().unwrap().port();
    let read = Arc::new(Mutex::new(Vec::<u8>::new()));
    let seen = read.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = silent.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut buffer = vec![0; 10_000];
                while let Ok(count @ 1..) = stream.read(&mut buffer).await {
                    seen.lock().unwrap().extend(&buffer[..count]);
                }
            });
        }
    });
    for (login, more, gets_queries) in [
        ("password", "", false),
        ("md5", "", false),
        ("SCRAM-SHA-256", "", false),
        ("none", "", true),
        ("none", "&require_auth=scram-sha-256", false),
        ("none", "&channel_binding=require", false),
        ("SCRAM-SHA-256", "&require_auth=none", false),
    ] {
        let file = File::new();
        file.write(port, "disable", &format!("127.0.0.1\tdirect\t{login}"));
        read.lock().unwrap().clear();
        file.call(&format!("postgres://anna:{ENCODED}@localhost:{port}/x?sslmode=disable&connect_timeout=1{more}"), "SELECT 'private'").await.unwrap_err();
        let all = read.lock().unwrap().clone();
        let has = |text: &str| all.windows(text.len()).any(|window| window == text.as_bytes());
        assert!(has("anna") && !has(PASSWORD), "{login}, {more}");
        assert_eq!((has("private"), has("SCRAM")), (gets_queries, login.starts_with("SCRAM") && more.is_empty()), "{login}, {more}");
    }

    // Somebody claims that there's no encryption, and then only wants to know how we log in. There's a warning, although it never becomes a connection.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (port, file) = (listener.local_addr().unwrap().port(), File::new());
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut buffer = [0; 10_000];
            _ = stream.read(&mut buffer).await;
            // Only if somebody asks for encryption.
            if buffer[4..8] == [4, 210, 22, 47] {
                _ = stream.write_all(b"N").await;
                _ = stream.read(&mut buffer).await;
            }
        }
    });
    for way in ["direct", "asked"] {
        let way = format!("127.0.0.1\t{way}\tSCRAM-SHA-256-PLUS,SCRAM-SHA-256");
        file.write(port, "prefer", &way);
        for _ in 0..2 {
            file.call(&format!("postgres://anna:{ENCODED}@localhost:{port}/x"), "SELECT 5").await.unwrap_err();
            assert_eq!(file.warnings(), 1);
        }
        assert!(file.text().contains(&way));
    }

    // After a good connection, somebody is in between with another certificate. The password is only good for the right one, and they don't get our queries.
    for (way, is_direct) in [("direct", true), ("asked", false)] {
        let ((port, read), file) = (in_between(server, is_direct).await, File::new());
        file.write(port, "require", &format!("127.0.0.1\t{way}\tSCRAM-SHA-256-PLUS,SCRAM-SHA-256"));
        let url = with(server, "scram", "db.test", "sslmode=require").replace(&server.port.to_string(), &port.to_string());
        let error = file.call(&url, "SELECT 'private'").await.unwrap_err();
        assert!(matches!(&error, Error::Server(error) if error.message.contains("SCRAM channel binding check failed")), "{error}");
        let all = read.lock().unwrap().clone();
        let has = |text: &str| all.windows(text.len()).any(|window| window == text.as_bytes());
        assert!(has("SCRAM-SHA-256-PLUS") && !has("private"));
    }
}

/// Something in between that can't handle what we send early.
#[tokio::test(flavor = "multi_thread")]
async fn no_answer() {
    let Some(server) = &*SERVER else { return };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (own, port, file) = (listener.local_addr().unwrap().port(), server.port, File::new());
    tokio::spawn(async move {
        for number in 0.. {
            let (mut client, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut server = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                match number {
                    0 => tokio::time::sleep(Duration::from_secs(100)).await,
                    _ => _ = tokio::io::copy_bidirectional(&mut client, &mut server).await,
                }
            });
        }
    });
    file.write(own, "disable", "127.0.0.1\tnone\tSCRAM-SHA-256");
    let begin = Instant::now();
    let url = with(server, "scram", "localhost", "sslmode=disable").replace(&port.to_string(), &own.to_string());
    assert_eq!(file.call(&url, "SELECT 5").await.unwrap(), "5");
    assert!((3..6).contains(&begin.elapsed().as_secs()), "{:?}", begin.elapsed());
}

/// With the whole engine, which only remembers anything if it's told where.
#[test]
fn attached() {
    let Some(server) = Postgres::start("ssl = off", |_| {}) else { return };
    let file = File::new();
    let engine = Engine::new(Options { threads: 2, ..Options::default() }).with_source(Source { memory: Some(file.memory.clone()) });
    for (options, is_there) in [("(REMEMBER false)", false), ("(REMEMBER 0, CONNECTIONS 2)", false), ("(CONNECTIONS 2, REMEMBER true)", true), ("", true)] {
        let sql = format!("ATTACH '{}' AS pg {options}; SELECT count(*) > 100 FROM pg.pg_catalog.pg_class", server.url("scram"));
        engine.run_all(&sql, &Cancel::new(), |_| {}).unwrap_or_else(|error| panic!("{options}: {error}"));
        assert_eq!(file.path.exists(), is_there, "{options}");
    }
    assert_eq!(file.text(), format!("127.0.0.1\t{}\tprefer\t127.0.0.1\tnone\tSCRAM-SHA-256", server.port));
}
