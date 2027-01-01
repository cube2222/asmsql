use crate::{
    Connection, Error, Query, Result, Settings, Table,
    connection::{Early, Expected, encode},
    login::{Haste, Login, log_in},
    route::{Address, Link, Route},
    settings::{Host, Mode, Place, Wanted},
    tls::{self, Tls},
    wire::Wire,
};
use std::{
    collections::VecDeque,
    io,
    net::IpAddr,
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering::Relaxed}},
    time::Duration,
};
use futures_util::{FutureExt, future::join_all};
use tokio::{net::lookup_host, runtime::Handle, task::JoinHandle, time::{Instant, sleep, timeout}};
use tokio_rustls::rustls::pki_types::CertificateDer;

/// A server that we connect to, usually several times.
///
/// The first connection finds out which address answers, whether that can encrypt, and how it lets us in. All others start with that right away, without waiting until the server asks for it. So
/// with TLS and SCRAM, the first rows come after 3 round trips instead of 6, without counting the one for TCP. If that ever fails, it's done step by step.
pub struct Server {
    settings: Settings,
    /// If there could be any encryption.
    tls: Option<tls::Config>,
    /// From the last connection.
    known: Mutex<Option<Arc<Known>>>,
    /// Being quick has failed. Some programs between us and the server only expect one message at a time.
    is_careful: Arc<AtomicBool>,
    /// What still has to be done, such as cancelling.
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Connections that nobody uses since then. Their last transaction is over as soon as the server has read that.
    spare: Mutex<Vec<(Instant, Connection)>>,
    /// Nothing comes after this, so nobody needs a connection anymore.
    is_over: AtomicBool,
    keeps_for: Duration,
}

/// How long a connection stays open without any use. A statement can take long for other reasons, and a server only has so many of them.
const KEPT: Duration = Duration::from_secs(60);

/// A server is nearby if a round trip doesn't take longer than this, and it has let us in within the other time. With a tunnel in between, only the second one says something. How long to wait for its last
/// answers then, which usually takes less than a millisecond.
const NEARBY: [Duration; 2] = [Duration::from_millis(10), Duration::from_millis(150)];
const LAST_ANSWER: Duration = Duration::from_millis(100);

/// What we know about a server that has let us in.
struct Known {
    /// Which of the [hosts](Settings::hosts) it is.
    host: usize,
    route: Route,
    login: Login,
    certificate: Option<CertificateDer<'static>>,
    /// How long it took until it had let us in, and how long a round trip takes.
    time: Duration,
    trip: Duration,
}

/// Queries that are sent as soon as possible.
struct First {
    messages: Vec<u8>,
    expected: VecDeque<Expected>,
}

/// Why an address doesn't lead to a connection.
enum Failed {
    /// Another one may still do.
    Here(String),
    /// It would be the same with all others.
    Everywhere(Error),
    /// Maybe only because we didn't wait for the server.
    TooQuick(String),
}

type Attempt<T> = std::result::Result<T, Failed>;

impl Server {
    /// Only looks at files with certificates, and doesn't connect yet.
    pub fn new(settings: Settings) -> Result<Server> {
        let has_network = settings.hosts.iter().any(|host| matches!(host.place, Place::Network { .. }));
        let tls = if has_network && settings.encryption.mode != Mode::Disable { Some(tls::Config::new(&settings.encryption)?) } else { None };
        Ok(Server { settings, tls, known: Mutex::default(), is_careful: Arc::default(), tasks: Mutex::default(), spare: Mutex::default(), is_over: AtomicBool::new(false), keeps_for: KEPT })
    }

    /// Starts something that nobody waits for right now.
    pub(crate) fn start(&self, runtime: &Handle, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = self.tasks.lock().unwrap();
        tasks.retain(|task| !task.is_finished());
        tasks.push(runtime.spawn(task));
    }

    /// Waits for everything that still has to be done on the server after a query, such as cancelling, and closing connections after that. All of it has a limit of its own. If the process ended before that,
    /// the server would only notice it later.
    pub async fn finish(&self) {
        self.is_over.store(true, Relaxed);
        let spare = std::mem::take(&mut *self.spare.lock().unwrap());
        join_all(spare.into_iter().map(|(_, connection)| connection.close_after(self.last_answer()))).await;
        // The last one of a snapshot closes its connections, which is one more.
        self.settle().await;
    }

    /// How long to wait for the end of a transaction, or of a query that was stopped, before we leave. If a server can't send that, it writes it down as something fatal, and somebody may get an alert. That only happens with one nearby. Further
    /// away, it gets our goodbye together with everything before, and has sent its answer before it knows that we're gone.
    pub(crate) fn last_answer(&self) -> Duration {
        let is_nearby = self.known.lock().unwrap().as_ref().is_some_and(|known| known.trip < NEARBY[0] && known.time < NEARBY[1]);
        if is_nearby { LAST_ANSWER } else { Duration::ZERO }
    }

    /// Another connection should be there after this, with its snapshot. It takes about as long as the last one, or less.
    pub(crate) fn time_for_opening(&self) -> Duration {
        3 * self.known.lock().unwrap().as_ref().map_or(Duration::ZERO, |known| known.time) + Duration::from_millis(50)
    }

    /// The same, but others can still come after that.
    pub async fn settle(&self) {
        while let Some(task) = { self.tasks.lock().unwrap().pop() } {
            _ = task.await;
        }
    }

    pub(crate) fn is_over(&self) -> bool {
        self.is_over.load(Relaxed)
    }

    /// Closes connections that nobody has used for so long, instead of after a minute.
    pub fn keeping_for(self, time: Duration) -> Server {
        Server { keeps_for: time, ..self }
    }

    /// Takes a connection back whose transaction nobody needs anymore. The next one who connects gets it, which saves all round trips for that.
    pub(crate) fn take_back(self: &Arc<Self>, mut connection: Connection, runtime: &Handle) {
        if connection.is_over() {
            return;
        }
        if self.is_over() || !connection.is_idle() || connection.send(&[Query::new("ROLLBACK")]).is_err() {
            return self.start(runtime, connection.close_after(self.last_answer()));
        }
        // That's so little that the system takes it right away. If it doesn't, it's sent with whatever comes next.
        _ = connection.flush().now_or_never();
        connection.is_used = true;
        self.spare.lock().unwrap().push((Instant::now(), connection));
        let (server, time) = (Arc::downgrade(self), self.keeps_for);
        runtime.spawn(async move {
            sleep(time).await;
            let Some(server) = server.upgrade() else { return };
            let old: Vec<_> = server.spare.lock().unwrap().extract_if(.., |(since, _)| since.elapsed() >= time).collect();
            join_all(old.into_iter().map(|(_, connection)| connection.close_after(server.last_answer()))).await;
        });
    }

    /// One that's still open, after sending it these queries.
    async fn spare(&self, first: &[Query<'_>]) -> Result<Option<Connection>> {
        while let Some((_, mut connection)) = { self.spare.lock().unwrap().pop() } {
            connection.send(first)?;
            let time = self.known.lock().unwrap().as_ref().map_or(Duration::ZERO, |known| known.time);
            // The end of its last transaction comes first, but that can be there for a while already. So if there's nothing after that, the connection is gone, and nobody has told us. All of these queries
            // only read, so they can be sent again. At worst, the server just took long, and then it's only slower.
            let is_alive = async {
                connection.tables(1 << 20).await?;
                if first.is_empty() { Ok(()) } else { connection.arrival().await }
            };
            if let Ok(Ok(())) = timeout(self.patience(time), is_alive).await {
                return Ok(Some(connection));
            }
        }
        Ok(None)
    }

    /// Connects, and returns the answers to these queries, which are small.
    pub async fn ask(&self, queries: &[Query<'_>]) -> Result<(Connection, Result<Vec<Table>>)> {
        loop {
            let mut connection = self.connect(queries).await?;
            // Thousands of columns with their statistics have a few MB.
            let results = connection.tables(256 << 20).await;
            // Somebody may have ended it since the last statement. There are only a few of those, and then it's a new one.
            if results.is_ok() || !connection.is_used || !connection.is_over() {
                return Ok((connection, results));
            }
        }
    }

    /// How long to wait for something that usually takes this long. After that, something is wrong.
    fn patience(&self, time: Duration) -> Duration {
        (5 * time).max(Duration::from_secs(1)).min(self.settings.patience.unwrap_or(Duration::MAX))
    }

    /// Connects to the first of the servers that answers, and logs in, or goes on with a connection that's still open. The queries are sent as soon as that's possible, as if they were the first ones for [`Connection::send`]. Their results still
    /// have to be read, also if they are errors.
    pub async fn connect(&self, first: &[Query<'_>]) -> Result<Connection> {
        if let Some(connection) = self.spare(first).await? {
            return Ok(connection);
        }
        let mut messages = First { messages: vec![], expected: VecDeque::new() };
        encode(first, &mut messages.messages, &mut messages.expected)?;
        let known = self.known.lock().unwrap().clone();
        if let Some(known) = known {
            // If this takes far longer than the last time, something in between has probably forgotten a part of what we've sent.
            match timeout(self.patience(known.time), self.again(&known, &messages)).await.unwrap_or_else(|_| Err(Failed::TooQuick("no answer".into()))) {
                Ok(connection) => return Ok(connection),
                Err(Failed::Everywhere(error)) => return Err(error),
                Err(Failed::Here(_)) => {}
                Err(Failed::TooQuick(_)) => self.is_careful.store(true, Relaxed),
            }
            *self.known.lock().unwrap() = None;
        }
        self.search(&messages).await
    }

    /// Tries all addresses, one after the other.
    async fn search(&self, first: &First) -> Result<Connection> {
        let settings = &self.settings;
        let mut hosts: Vec<usize> = (0..settings.hosts.len()).collect();
        if settings.is_shuffled {
            shuffle(&mut hosts);
        }
        // Only if there's no standby at all, any other one is fine.
        let rounds = if settings.wanted == Wanted::PreferStandby { vec![Wanted::Standby, Wanted::Any] } else { vec![settings.wanted] };
        let mut reasons: Vec<String> = vec![];
        for wanted in rounds {
            reasons.clear();
            for &number in &hosts {
                let host = &settings.hosts[number];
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
                    match self.in_time(self.attempt(number, &address, wanted, first)).await {
                        Ok(connection) => return Ok(connection),
                        Err(Failed::Everywhere(error)) => return Err(error),
                        Err(Failed::Here(reason) | Failed::TooQuick(reason)) => {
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

    async fn in_time<T>(&self, attempt: impl Future<Output = Attempt<T>>) -> Attempt<T> {
        let patience = self.settings.patience;
        in_time(patience, attempt).await.unwrap_or_else(|| Err(Failed::Here(format!("no answer within {} s", patience.unwrap_or_default().as_secs()))))
    }

    /// One address, with and without encryption if both are fine. The server can also say after that that it only wants the other one from this user.
    async fn attempt(&self, host: usize, address: &Address, wanted: Wanted, first: &First) -> Attempt<Connection> {
        let encryption = &self.settings.encryption;
        let tls = match (&self.settings.hosts[host].place, address, &self.tls) {
            (Place::Network { name, .. }, Address::Network(address), Some(config)) => Some(Tls::new(config, name, address.ip(), encryption.is_direct)),
            _ => None,
        };
        let ways = match tls {
            None => vec![None],
            tls if encryption.mode == Mode::Allow => vec![None, tls],
            tls if encryption.mode == Mode::Prefer => vec![tls, None],
            tls => vec![tls],
        };
        let mut failed = None;
        for tls in ways {
            let route = Route { address: address.clone(), tls, may_be_plain: encryption.mode == Mode::Prefer };
            let mut result = self.open(host, &route, None, wanted, first).await;
            if matches!(result, Err(Failed::TooQuick(_))) {
                self.is_careful.store(true, Relaxed);
                result = self.open(host, &route, None, wanted, first).await;
            }
            match result {
                // That user can't log in from here in this way.
                Err(Failed::Everywhere(Error::Server(error))) if error.code == "28000" => _ = failed.get_or_insert(Failed::Everywhere(Error::Server(error))),
                Err(Failed::Here(reason)) => _ = failed.get_or_insert(Failed::Here(reason)),
                result => return result,
            }
        }
        Err(failed.expect("there's at least one way"))
    }

    /// In the same way as last time.
    async fn again(&self, known: &Known, first: &First) -> Attempt<Connection> {
        self.open(known.host, &known.route, Some(known), self.settings.wanted, first).await
    }

    async fn open(&self, host: usize, route: &Route, known: Option<&Known>, wanted: Wanted, first: &First) -> Attempt<Connection> {
        let (is_careful, start) = (self.is_careful.load(Relaxed), Instant::now());
        let Link { stream, safety } = route.connect().await.map_err(|error| if known.is_some() { Failed::TooQuick(error.to_string()) } else { Failed::Here(error.to_string()) })?;
        let is_checked = route.tls.as_ref().is_some_and(|tls| tls.is_checked);
        let mut wire = Wire::new(stream);

        // Some servers have to be asked first what they are, and only the right one gets our queries.
        let is_certain = known.is_some() || wanted == Wanted::Any;
        let queries: &[u8] = if is_certain { &first.messages } else { &[] };
        let certificate = safety.peer.as_ref().map(|peer| &peer.certificate);
        let same = known.filter(|known| known.certificate.as_ref() == certificate);
        // Without encryption, everybody can read them anyway. And whoever had this certificate the last time has got our queries then.
        let is_proven = certificate.is_none() || is_checked || same.is_some();
        let haste = Haste { login: same.map(|known| &known.login).filter(|_| !is_careful), is_early: !is_careful, is_proven };
        let is_quick = haste.login.is_some() || haste.is_early && !queries.is_empty();
        let (session, login, is_early) = log_in(&mut wire, &self.settings, &self.settings.hosts[host], &safety, haste, queries).await.map_err(|error| match error {
            // It's starting, or stopping.
            Error::Server(error) if error.code == "57P03" => Failed::Here(error.to_string()),
            // A message that the server didn't expect.
            Error::Server(error) if is_quick && error.code == "08P01" => Failed::TooQuick(error.to_string()),
            Error::Broken(_) | Error::Lost(_) if is_quick => Failed::TooQuick(error.to_string()),
            Error::Lost(error) => Failed::Here(error.to_string()),
            error => Failed::Everywhere(error),
        })?;

        // Later connections go the same way, and so does cancelling. If the server knows how, encryption starts without asking.
        let mut route = Route { may_be_plain: false, ..route.clone() };
        match (&mut route.tls, &safety.peer) {
            (Some(tls), Some(peer)) => tls.is_direct |= peer.knows_protocol && !is_careful,
            (tls, _) => *tls = None,
        }
        let time = start.elapsed();
        let expected = if is_certain { first.expected.clone() } else { VecDeque::new() };
        let early = is_early.then(|| Early {
            messages: first.messages.clone(),
            ask_at: Instant::now() + (2 * time).max(Duration::from_millis(200)),
            is_careful: self.is_careful.clone(),
            has_asked: false,
            held: vec![],
            held_expected: VecDeque::new(),
        });
        let mut connection = Connection::new(wire, session, route.clone(), expected, early);
        if !is_certain {
            if !is_right(&mut connection, wanted).await.map_err(Failed::Everywhere)? {
                connection.close().await;
                return Err(Failed::Here("it isn't the kind of server that `target_session_attrs` wants".into()));
            }
            connection.send_encoded(&first.messages, &first.expected);
        }
        *self.known.lock().unwrap() = Some(Arc::new(Known { host, route, login, trip: safety.trip, certificate: safety.peer.map(|peer| peer.certificate), time }));
        Ok(connection)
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
