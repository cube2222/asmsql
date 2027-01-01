//! Servers of our own, and somebody in between who counts how often we wait for them.

#![allow(dead_code)]

use postgres::{Connection, Environment, Query, Result, Server, Settings};
use std::{
    fs,
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst}},
    time::{Duration, Instant},
};
use tokio::{io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional}, net::{TcpStream, UnixStream}, sync::{Semaphore, mpsc}, task::JoinHandle, time::{sleep, sleep_until}};

/// The same PostgreSQL that other tests compare with.
fn tools() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/tools/postgres/root/usr/lib")
}

fn tool(name: &str) -> Command {
    let mut command = Command::new(tools().join("postgresql/18/bin").join(name));
    command.env("LD_LIBRARY_PATH", tools().join("aarch64-linux-gnu")).stdin(Stdio::null());
    command
}

/// A server with a folder and a port of its own. It ends together with the tests, whichever way they end.
pub struct Postgres {
    pub folder: PathBuf,
    pub port: u16,
    /// Waits until nobody can write to it anymore, and then stops the server and removes the folder.
    _guard: Child,
}

/// Everybody has this password.
pub const PASSWORD: &str = "p@ss:w/ord";
/// The same in a URL.
pub const ENCODED: &str = "p%40ss%3Aw%2ford";

/// The name of a user says how they log in.
const LOGINS: &str = "
local all trusted trust
local all all scram-sha-256
host all trusted 127.0.0.1/32 trust
host all scram 127.0.0.1/32 scram-sha-256
host all md5 127.0.0.1/32 md5
host all plain 127.0.0.1/32 password
hostssl all encrypted 127.0.0.1/32 scram-sha-256
hostnossl all open 127.0.0.1/32 scram-sha-256
host all all 127.0.0.1/32 reject
";

/// Whoever ends the tests can also end what tidies up after them. So the next ones remove what's left of processes that are gone.
fn remove_old() {
    for entry in fs::read_dir(std::env::temp_dir()).unwrap().flatten() {
        let name = entry.file_name();
        let process = name.to_str().and_then(|name| name.strip_prefix("pg-")?.split_once('-')?.0.parse().ok());
        // This only asks whether there is such a process.
        if process.is_some_and(|process| unsafe { libc::kill(process, 0) } != 0) {
            _ = fs::remove_dir_all(entry.path());
        }
    }
}

impl Postgres {
    /// `None` if PostgreSQL isn't there. `options` are more lines for its settings, and `prepare` can put files into its folder.
    pub fn start(options: &str, prepare: impl FnOnce(&Path)) -> Option<Postgres> {
        if !tools().exists() {
            eprintln!("Left out, because there's no PostgreSQL in local/tools/postgres");
            return None;
        }
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        if COUNT.load(SeqCst) == 0 {
            remove_old();
        }
        // The path of a socket can't have more than 107 bytes.
        let folder = std::env::temp_dir().join(format!("pg-{}-{}", std::process::id(), COUNT.fetch_add(1, SeqCst)));
        _ = fs::remove_dir_all(&folder);
        let output = tool("initdb").args(["--no-sync", "-A", "trust", "-U", "trusted", "-E", "UTF8", "--locale=C", "-D"]).arg(&folder).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        fs::write(folder.join("pg_hba.conf"), LOGINS).unwrap();
        prepare(&folder);
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let usual = format!("\nlisten_addresses = '127.0.0.1'\nport = {port}\nunix_socket_directories = '{}'\nfsync = off\nshared_buffers = 32MB\nmax_connections = 60\n{options}\n", folder.display());
        let config = folder.join("postgresql.conf");
        fs::write(&config, fs::read_to_string(&config).unwrap() + &usual).unwrap();

        let mut shell = Command::new("sh");
        shell.args(["-c", "\"$0\" -D \"$1\" > \"$1/log\" 2>&1 < /dev/null & read _; kill -QUIT $!; wait $!; rm -rf \"$1\""]).arg(tools().join("postgresql/18/bin/postgres")).arg(&folder);
        let guard = shell.env("LD_LIBRARY_PATH", tools().join("aarch64-linux-gnu")).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let server = Postgres { folder, port, _guard: guard };
        server.create_users();
        Some(server)
    }

    pub fn log(&self) -> String {
        fs::read_to_string(self.folder.join("log")).unwrap_or_default()
    }

    fn create_users(&self) {
        let user = |name: &str| format!("CREATE USER {name} PASSWORD '{PASSWORD}'");
        let users = ["scram", "plain", "encrypted", "open"].map(user);
        let sql = [&users[..], &["SET password_encryption = 'md5'".into(), user("md5")]].concat().join("; ");
        let start = Instant::now();
        loop {
            let mut psql = tool("psql");
            let output = psql.args(["-X", "-v", "ON_ERROR_STOP=1", "-U", "trusted", "-d", "postgres", "-p", &self.port.to_string(), "-c", &sql, "-h"]).arg(&self.folder).output().unwrap();
            if output.status.success() {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "{}\n{}", String::from_utf8_lossy(&output.stderr), self.log());
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn url(&self, user: &str) -> String {
        let password = if user == "trusted" { String::new() } else { format!(":{ENCODED}") };
        format!("postgres://{user}{password}@127.0.0.1:{}/postgres", self.port)
    }

    /// Without the network.
    pub fn local_url(&self, user: &str) -> String {
        let password = if user == "trusted" { String::new() } else { format!(":{ENCODED}") };
        format!("postgres://{user}{password}@/postgres?host={}&port={}", self.folder.display(), self.port)
    }
}

/// Settings that only come from the URL.
pub fn settings(url: &str) -> Settings {
    let environment = Environment { user: Some("nobody".into()), ..Environment::default() };
    Settings::new(url, "tests", &environment).unwrap_or_else(|error| panic!("{url}: {error}"))
}

/// Connects without knowing anything about the server.
pub async fn connect(url: &str) -> Result<Connection> {
    Server::new(settings(url))?.connect(&[]).await
}

pub async fn open(url: &str) -> Connection {
    connect(url).await.unwrap_or_else(|error| panic!("{url}: {error}"))
}

/// The only result of some queries that has columns, as text.
pub async fn ask(connection: &mut Connection, sql: &str) -> Result<Vec<Vec<Option<String>>>> {
    connection.send(&[Query::new(sql).as_text()])?;
    let tables = connection.tables(100 << 20).await?;
    let rows = tables.into_iter().flat_map(|table| table.rows);
    Ok(rows.map(|row| row.into_iter().map(|value| value.map(|value| String::from_utf8(value).unwrap())).collect()).collect())
}

/// The only value of a result.
pub async fn value(connection: &mut Connection, sql: &str) -> String {
    ask(connection, sql).await.unwrap_or_else(|error| panic!("{sql}: {error}")).concat().single()
}

trait One {
    fn single(self) -> String;
}

impl One for Vec<Option<String>> {
    fn single(mut self) -> String {
        assert_eq!(self.len(), 1, "{self:?}");
        self.pop().unwrap().unwrap_or("null".into())
    }
}

/// Stands between us and the server. Whatever it gets, it passes on a bit later.
pub struct Proxy {
    pub port: u16,
    pub seen: Arc<Seen>,
}

#[derive(Default)]
pub struct Seen {
    /// How many connections there were.
    pub connections: AtomicUsize,
    /// How often we have sent something after the server had sent something, or at the start. So that's how often we had to wait for it, without connecting itself.
    pub trips: AtomicUsize,
    /// The first bytes of what we have sent, as everybody in between can read them.
    pub sent: Mutex<Vec<u8>>,
    /// Whether the last thing on a connection came from the server.
    has_answered: AtomicBool,
    /// How many sides of connections can still send something.
    open: AtomicUsize,
}

/// One side of a connection.
struct Side(Arc<Seen>);

impl Side {
    fn new(seen: &Arc<Seen>) -> Side {
        seen.open.fetch_add(1, SeqCst);
        Side(seen.clone())
    }
}

impl Drop for Side {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, SeqCst);
    }
}

impl Seen {
    /// Connections and trips since the last time.
    pub fn take(&self) -> (usize, usize) {
        (self.connections.swap(0, SeqCst), self.trips.swap(0, SeqCst))
    }

    /// Waits until something was sent since the last [`take`](Self::take), and answered.
    pub async fn answer(&self) {
        until("the server should answer", async || self.trips.load(SeqCst) > 0 && self.has_answered.load(SeqCst)).await;
    }

    /// Waits until all connections are closed. What they send before that would count for the next one, and nobody else waits for it.
    pub async fn end(&self) {
        until("connections should be closed", async || self.open.load(SeqCst) == 0).await;
    }
}

impl Proxy {
    /// Only counts right if there's one connection at a time.
    pub async fn start(port: u16, delay: Duration) -> Proxy {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (own, seen) = (listener.local_addr().unwrap().port(), Arc::new(Seen::default()));
        let shared = seen.clone();
        // Opening a connection takes no time here.
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                [&client, &server].into_iter().for_each(|stream| stream.set_nodelay(true).unwrap());
                shared.connections.fetch_add(1, SeqCst);
                shared.has_answered.store(true, SeqCst);
                let ((from_client, to_client), (from_server, to_server)) = (client.into_split(), server.into_split());
                let (before, after) = (Side::new(&shared), Side::new(&shared));
                pass_on(from_client, to_server, delay, move |bytes| {
                    before.0.has_answered.swap(false, SeqCst).then(|| before.0.trips.fetch_add(1, SeqCst));
                    let mut sent = before.0.sent.lock().unwrap();
                    if sent.len() < 1 << 20 {
                        sent.extend(bytes);
                    }
                });
                pass_on(from_server, to_client, delay, move |_| after.0.has_answered.store(true, SeqCst));
            }
        });
        Proxy { port: own, seen }
    }
}

/// As if the server was so far away: how long a round trip takes, also the one for opening a connection. Returns the port.
pub async fn far_away(port: u16, trip: Duration) -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let own = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(async move {
                sleep(trip).await;
                let Ok(server) = TcpStream::connect(("127.0.0.1", port)).await else { return };
                [&client, &server].into_iter().for_each(|stream| stream.set_nodelay(true).unwrap());
                let ((from_client, to_client), (from_server, to_server)) = (client.into_split(), server.into_split());
                pass_on(from_client, to_server, trip / 2, |_| {});
                pass_on(from_server, to_client, trip / 2, |_| {});
            });
        }
    });
    own
}

/// Stands in between, and can silently stop to pass anything on, as if a network was gone: the first so many connections. Returns the port, and that number.
pub async fn fragile(port: u16) -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (own, broken) = (listener.local_addr().unwrap().port(), Arc::new(AtomicUsize::new(0)));
    let shared = broken.clone();
    tokio::spawn(async move {
        for number in 0.. {
            let Ok((client, _)) = listener.accept().await else { return };
            let server = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            for (mut from, mut to) in {
                let ((from_client, to_client), (from_server, to_server)) = (client.into_split(), server.into_split());
                [(from_client, to_server), (from_server, to_client)]
            } {
                let broken = shared.clone();
                tokio::spawn(async move {
                    let mut buffer = vec![0; 64 << 10];
                    while let Ok(count @ 1..) = from.read(&mut buffer).await {
                        // Nobody gets to know, not even that the connection is gone.
                        while number < broken.load(SeqCst) {
                            sleep(Duration::from_secs(1000)).await;
                        }
                        if to.write_all(&buffer[..count]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (own, broken)
}

/// Has only so many connections to the server. Everybody else gets in, but then waits until one is free. PgBouncer does the same.
pub struct Pool {
    pub port: u16,
    /// How many are waiting.
    pub waiting: Arc<AtomicUsize>,
    /// Without this, nobody gets in anymore.
    pub listens: JoinHandle<()>,
}

pub async fn small_pool(port: u16, most: usize) -> Pool {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (own, waiting, free) = (listener.local_addr().unwrap().port(), Arc::new(AtomicUsize::new(0)), Arc::new(Semaphore::new(most)));
    let shared = waiting.clone();
    let listens = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let (waiting, free) = (shared.clone(), free.clone());
            tokio::spawn(async move {
                let mut start = vec![0; 4];
                client.read_exact(&mut start).await?;
                start.resize(i32::from_be_bytes(start[..].try_into().unwrap()) as usize, 0);
                client.read_exact(&mut start[4..]).await?;
                // Cancelling something takes no place.
                if start[4..8] == 80_877_102i32.to_be_bytes() {
                    let mut server = TcpStream::connect(("127.0.0.1", port)).await?;
                    server.write_all(&start).await?;
                    return copy_bidirectional(&mut client, &mut server).await.map(|_| ());
                }
                let is_first = free.available_permits() > 0;
                if !is_first {
                    client.write_all(&[message(b'R', &[0; 4]), message(b'Z', b"I")].concat()).await?;
                }
                waiting.fetch_add(1, SeqCst);
                let mut early = vec![0; 64 << 10];
                let turn = async {
                    let mut sent = 0;
                    loop {
                        tokio::select! {
                            biased;
                            turn = free.acquire() => return Some((turn.unwrap(), sent)),
                            count = client.read(&mut early[sent..]) => match count {
                                Ok(count @ 1..) => sent += count,
                                _ => return None,
                            },
                        }
                    }
                }.await;
                waiting.fetch_sub(1, SeqCst);
                let Some((_turn, sent)) = turn else { return Ok(()) };
                let mut server = TcpStream::connect(("127.0.0.1", port)).await?;
                server.write_all(&start).await?;
                // The client has been let in already, so it doesn't get to see this.
                while !is_first {
                    let mut header = [0; 5];
                    server.read_exact(&mut header).await?;
                    let size = i32::from_be_bytes(header[1..].try_into().unwrap()) as usize - 4;
                    server.read_exact(&mut vec![0; size]).await?;
                    if header[0] == b'Z' {
                        break;
                    }
                }
                server.write_all(&early[..sent]).await?;
                copy_bidirectional(&mut client, &mut server).await.map(|_| ())
            });
        }
    });
    Pool { port: own, waiting, listens }
}

/// `seen` is called as soon as something comes.
fn pass_on(mut from: impl AsyncReadExt + Unpin + Send + 'static, mut to: impl AsyncWriteExt + Unpin + Send + 'static, delay: Duration, seen: impl Fn(&[u8]) + Send + 'static) {
    let (sender, mut receiver) = mpsc::channel::<(tokio::time::Instant, Vec<u8>)>(1000);
    tokio::spawn(async move {
        let mut buffer = vec![0; 64 << 10];
        while let Ok(count @ 1..) = from.read(&mut buffer).await {
            seen(&buffer[..count]);
            if sender.send((tokio::time::Instant::now() + delay, buffer[..count].to_vec())).await.is_err() {
                break;
            }
        }
    });
    tokio::spawn(async move {
        while let Some((when, bytes)) = receiver.recv().await {
            sleep_until(when).await;
            if to.write_all(&bytes).await.is_err() {
                break;
            }
        }
        _ = to.shutdown().await;
    });
}

/// Connects several times, asks something each time, and returns how many connections and round trips that took. `url` leads to the server, without anybody in between.
pub async fn trips(proxy: &Proxy, port: u16, url: &str) -> Vec<(usize, usize)> {
    let server = Server::new(settings(&url.replace(&port.to_string(), &proxy.port.to_string()))).unwrap();
    let mut all = vec![];
    for _ in 0..3 {
        proxy.seen.take();
        let mut connection = server.connect(&[Query::new("SELECT 5").as_text()]).await.unwrap_or_else(|error| panic!("{url}: {error}"));
        assert_eq!(connection.tables(1000).await.unwrap()[0].rows, [[Some(b"5".to_vec())]]);
        all.push(proxy.seen.take());
        // And after that, as always.
        assert_eq!(value(&mut connection, "SELECT 6").await, "6");
        connection.close().await;
        proxy.seen.end().await;
    }
    all
}

/// Waits until something is true, which it has to be soon.
pub async fn until(what: &str, mut is_true: impl AsyncFnMut() -> bool) {
    let start = Instant::now();
    while !is_true().await {
        assert!(start.elapsed() < Duration::from_secs(20), "{what}");
        sleep(Duration::from_millis(5)).await;
    }
}

/// For servers that aren't real: a message.
pub fn message(kind: u8, content: &[u8]) -> Vec<u8> {
    [&[kind][..], &(content.len() as i32 + 4).to_be_bytes(), content].concat()
}

pub async fn read_some(stream: &mut UnixStream) -> Vec<u8> {
    let mut buffer = vec![0; 64 << 10];
    let count = stream.read(&mut buffer).await.unwrap_or(0);
    buffer.truncate(count);
    buffer
}
