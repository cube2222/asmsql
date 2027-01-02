//! Several statements in one call. They share connections, but each of them sees the newest data.

use crate::common::{Postgres, ask, fragile, open, settings, until, value};
use postgres::{Postgres as Source, Server, catalog::Name, scan::Snapshot};
use runtime::{Cancel, Engine, Options};
use std::{sync::{Arc, atomic::Ordering::SeqCst, mpsc::channel}, thread, time::{Duration, Instant}};
use tokio::runtime::Runtime;

type Rows = Vec<Vec<Option<String>>>;

/// Runs statements, and calls something after each of them that returns rows. It has to end soon.
fn run(sql: String, mut after: impl FnMut(usize) + Send + 'static) -> Result<Vec<Rows>, String> {
    let (sender, result) = channel();
    thread::spawn(move || {
        let (engine, mut all) = (Engine::new(Options { threads: 4, ..Options::default() }).with_source(Source::default()), vec![]);
        let result = engine.run_all(&sql, &Cancel::new(), |result| {
            all.push(result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect());
            after(all.len());
        });
        _ = sender.send(result.map(|()| all).map_err(|error| error.to_string()));
    });
    result.recv_timeout(Duration::from_secs(60)).expect("it has to end")
}

fn one(number: i64) -> Rows {
    vec![vec![Some(number.to_string())]]
}

/// A server with a table, and how to run something there.
fn start() -> Option<(Arc<Postgres>, impl Fn(&str) -> String + Clone + Send + 'static)> {
    let server = Arc::new(Postgres::start("ssl = off\nlog_connections = on", |_| {})?);
    let (runtime, url) = (Arc::new(Runtime::new().unwrap()), server.url("trusted"));
    let on_server = move |sql: &str| {
        runtime.block_on(async {
            let rows = ask(&mut open(&url).await, sql).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
            rows.into_iter().flatten().next().flatten().unwrap_or_default()
        })
    };
    on_server("CREATE TABLE t AS SELECT n AS id, n % 1000 AS part, repeat('x', 100) AS filler FROM generate_series(1, 300000) AS s(n)");
    on_server("CREATE TABLE few AS SELECT n AS id FROM generate_series(1, 100) AS s(n)");
    on_server("ANALYZE");
    Some((server, on_server))
}

/// How many connections of ours there were so far.
fn connected(server: &Postgres) -> usize {
    server.log().lines().filter(|line| line.contains("connection authorized") && line.contains("application_name=asmsql")).count()
}

/// What the server writes down if somebody just leaves, or stops something.
fn complaints(server: &Postgres) -> Vec<String> {
    let log = server.log();
    // At the start, somebody asks whether it's there already.
    log.lines().filter(|line| !line.contains("starting up") && ["FATAL", "unexpected EOF", "could not", "canceling"].iter().any(|text| line.contains(text))).map(String::from).collect()
}

/// After a call, the server has nothing of ours anymore. It can take a moment until it has read that.
fn goes_away(on_server: &impl Fn(&str) -> String) {
    let start = Instant::now();
    while on_server(OURS) != "0" {
        assert!(start.elapsed() < Duration::from_secs(5), "the server still has connections of ours");
        thread::sleep(Duration::from_millis(5));
    }
}

const OURS: &str = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'asmsql'";

#[test]
fn newest_data_over_one_connection() {
    let Some((server, on_server)) = start() else { return };
    let (url, change) = (server.url("trusted"), on_server.clone());
    let count = "SELECT count(*) FROM pg.few";
    let found = run(format!("ATTACH '{url}' AS pg; {count}; {count}; SELECT id FROM pg.few WHERE id = 7; {count}; {count}"), move |number| {
        // Its transaction is over, so nobody has to wait for it.
        change("DO $$ BEGIN SET LOCAL lock_timeout = '5s'; LOCK TABLE few IN ACCESS EXCLUSIVE MODE; END $$");
        change(&format!("INSERT INTO few VALUES ({})", 1000 + number));
    });
    assert_eq!(found.unwrap(), [one(100), one(101), one(7), one(103), one(104)]);
    assert_eq!((connected(&server), complaints(&server)), (1, vec![]));
    goes_away(&on_server);

    // Several connections, and two databases that take turns.
    let all = "SELECT count(DISTINCT id) FROM";
    let found = run(format!("ATTACH '{url}' AS a; ATTACH '{url}' AS b (CONNECTIONS 1); {all} a.t; {all} b.t; {all} a.t; {all} b.t; SELECT count(*) FROM a.t JOIN b.few ON t.id = few.id"), |_| {});
    assert_eq!(found.unwrap()[..4], [one(300_000), one(300_000), one(300_000), one(300_000)]);
    assert!((3..=6).contains(&connected(&server)), "{}", connected(&server));
    goes_away(&on_server);
    assert_eq!(complaints(&server), [""; 0]);
}

/// Whoever only wants the first rows usually has nothing to stop, and the next statement can use the connection.
/// In a session, the connection stays for the next script, which also sees the newest data.
#[test]
fn several_scripts() {
    let Some((server, on_server)) = start() else { return };
    on_server("CREATE SCHEMA \"Other\"");
    on_server("CREATE VIEW \"Other\".\"Some\" AS SELECT id FROM few");
    on_server("CREATE TABLE parts (id int) PARTITION BY RANGE (id)");
    on_server("CREATE TABLE parts_1 PARTITION OF parts FOR VALUES FROM (1) TO (10)");
    let engine = Engine::new(Options { threads: 4, ..Options::default() }).with_source(Source::default());
    let mut session = engine.session();
    let mut rows = |sql: &str| {
        let result = session.query_with(sql, &Cancel::new()).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>()
    };
    let before = connected(&server);
    assert_eq!(rows(&format!("ATTACH '{}' AS pg; SELECT count(*) FROM pg.few", server.url("trusted"))), ["100"]);
    on_server("INSERT INTO few VALUES (1000)");
    assert_eq!(rows("SELECT count(*) FROM pg.few"), ["101"]);
    assert_eq!(rows("SHOW TABLES"), ["pg.\"Other\".\"Some\" view", "pg.public.few table", "pg.public.parts table", "pg.public.t table"]);
    assert_eq!(rows("SELECT count(*) FROM pg.\"Other\".\"Some\""), ["101"]);
    assert_eq!(connected(&server), before + 1);
    drop(session);
    goes_away(&on_server);
    assert_eq!(complaints(&server), [""; 0]);
}

/// Whoever runs a server gets to know about everything that it calls fatal. So nothing of that may be left after a call.
#[test]
fn goodbye() {
    let Some((server, on_server)) = start() else { return };
    on_server("CREATE TABLE numbers AS SELECT n FROM generate_series(1, 10000) AS s(n)");
    let socket = format!("postgres://trusted@/postgres?host={}&port={}", server.folder.display(), server.port);
    for url in [socket, server.url("trusted")] {
        for _ in 0..30 {
            assert_eq!(run(format!("ATTACH '{url}' AS pg; SELECT count(*) FROM pg.numbers"), |_| {}), Ok(vec![one(10000)]), "{url}");
            // The server has far more rows for this one, and has to be stopped.
            let few = run(format!("ATTACH '{url}' AS pg; SELECT count(*) FROM (SELECT id FROM pg.t WHERE id % 3 = 1 LIMIT 5)"), |_| {});
            assert_eq!(few, Ok(vec![one(5)]), "{url}");
        }
    }
    thread::sleep(Duration::from_millis(200));
    // That it was stopped is normal.
    assert_eq!(complaints(&server).into_iter().filter(|line| !line.contains("canceling")).collect::<Vec<_>>(), [""; 0]);
}

#[test]
fn after_the_first_rows() {
    let Some((server, on_server)) = start() else { return };
    let url = server.url("trusted");
    let few = "SELECT count(*) FROM (SELECT id FROM pg.t WHERE part = 5 LIMIT 2) AS s";
    assert_eq!(run(format!("ATTACH '{url}' AS pg; {few}; {few}; {few}"), |_| {}).unwrap(), [one(2), one(2), one(2)]);
    // Giving a connection back takes a moment, and a statement doesn't wait for that.
    assert!(connected(&server) <= 2 && complaints(&server).is_empty(), "{}, {:?}", connected(&server), complaints(&server));
    // Here, it takes more than a few ranges, so there can be something to cancel. That's fine, and everything still works after it.
    let many = "SELECT count(*) FROM (SELECT id FROM pg.t WHERE part = 5 LIMIT 150) AS s";
    assert_eq!(run(format!("ATTACH '{url}' AS pg; {many}; SELECT count(*) FROM pg.t; {many}; SELECT count(*) FROM pg.few"), |_| {}).unwrap(), [one(150), one(300_000), one(150), one(100)]);
    goes_away(&on_server);
}

/// Connections that are gone by the time that somebody needs them again.
#[test]
fn broken_in_between() {
    let Some((server, on_server)) = start() else { return };
    let (url, count) = (server.url("trusted"), "SELECT count(*) FROM pg.t");
    let end = on_server.clone();
    let found = run(format!("ATTACH '{url}' AS pg; {count}; {count}; {count}"), move |_| {
        assert_ne!(end("SELECT count(pg_terminate_backend(pid)) FROM pg_stat_activity WHERE application_name = 'asmsql'"), "0");
    });
    assert_eq!(found.unwrap(), [one(300_000), one(300_000), one(300_000)]);

    // Nothing comes back anymore, and nobody says why.
    let runtime = Runtime::new().unwrap();
    let (port, broken) = runtime.block_on(fragile(server.port));
    let (url, start) = (url.replace(&server.port.to_string(), &port.to_string()), Instant::now());
    // Also if the end of the last transaction was answered before that.
    for answered in [false, true] {
        let broken = broken.clone();
        let (url, before) = (url.clone(), broken.load(SeqCst));
        let found = run(format!("ATTACH '{url}' AS pg (CONNECTIONS 1); {count}; {count}"), move |number| {
            if answered {
                thread::sleep(Duration::from_millis(100));
            }
            broken.store(before + number, SeqCst);
        });
        assert_eq!(found.unwrap(), [one(300_000), one(300_000)]);
    }
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
}

/// Nobody needs them for a while, so the server gets them back.
#[tokio::test(flavor = "multi_thread")]
async fn kept_for_a_while() {
    let Some(server) = Postgres::start("ssl = off", |_| {}) else { return };
    let mut other = open(&server.url("trusted")).await;
    ask(&mut other, "CREATE TABLE t (id integer)").await.unwrap();
    let ours = "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'tests' AND pid <> pg_backend_pid()";
    let knows = Arc::new(Server::new(settings(&server.url("trusted"))).unwrap().keeping_for(Duration::from_millis(300)));
    for _ in 0..2 {
        let (snapshot, _) = Snapshot::open(knows.clone(), &[Name { schema: None, table: "t".into() }], 1).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        // It's in use.
        assert_eq!(value(&mut other, ours).await, "1");
        drop(snapshot);
        until("it should be closed", async || value(&mut other, ours).await == "0").await;
    }
}
