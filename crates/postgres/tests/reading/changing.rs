//! Queries while something happens on the server: tables change, connections break, and the server stops.

use crate::common::{Postgres, ask, open, until, value};
use postgres::Postgres as Source;
use random::next;
use runtime::{Cancel, Engine, Options};
use std::{
    sync::{Arc, atomic::{AtomicBool, Ordering::Relaxed}, mpsc::{Receiver, channel}},
    thread,
    time::{Duration, Instant},
};
use tokio::runtime::Runtime;

type Rows = Vec<Vec<Option<String>>>;

/// Statements that run on a thread of their own. Nobody waits for that one, so a query that never ends is a test that fails.
struct Running(Receiver<Result<Vec<Rows>, String>>);

impl Running {
    fn start(engine: &Arc<Engine>, sql: String) -> Running {
        let (engine, (sender, result)) = (engine.clone(), channel());
        thread::spawn(move || {
            let mut all = vec![];
            let result = engine.run_all(&sql, &Cancel::new(), |result| all.push(result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect()));
            _ = sender.send(result.map(|()| all).map_err(|error| error.to_string()));
        });
        Running(result)
    }

    /// The rows of all statements that have some. An error doesn't have to come at once, but soon.
    fn wait(self) -> Result<Vec<Rows>, String> {
        self.0.recv_timeout(Duration::from_secs(60)).expect("it has to end")
    }
}

fn run(engine: &Arc<Engine>, sql: &str) -> Result<Vec<Rows>, String> {
    Running::start(engine, sql.into()).wait()
}

fn engine() -> Arc<Engine> {
    Arc::new(Engine::new(Options { threads: 4, ..Options::default() }).with_format(parquet::ParquetFormat::default()).with_source(Source::default()))
}

fn numbers(numbers: &[i64]) -> Rows {
    vec![numbers.iter().map(|number| Some(number.to_string())).collect()]
}

/// Money moves from one account to another all the time, and each time, there's another line in a list. So for every moment, the totals fit together.
#[test]
fn tables_that_change() {
    const ACCOUNTS: i64 = 100_000;
    let Some(server) = Postgres::start("ssl = off", |_| {}) else { return };
    let (runtime, url) = (Runtime::new().unwrap(), server.url("trusted"));
    let setup = [
        &format!("CREATE TABLE accounts AS SELECT n AS id, 100 AS balance, repeat('x', 100) AS filler FROM generate_series(1, {ACCOUNTS}) AS s(n)"),
        "ALTER TABLE accounts ADD PRIMARY KEY (id)",
        "CREATE TABLE moves (number integer)",
        "CREATE TABLE counter AS SELECT 0 AS moves",
    ];
    runtime.block_on(async {
        let mut connection = open(&url).await;
        for sql in setup {
            ask(&mut connection, sql).await.unwrap();
        }
    });
    let is_done = AtomicBool::new(false);
    let changes = |seed: u64| {
        runtime.block_on(async {
            let (mut connection, mut random, mut count) = (open(&url).await, seed, 0);
            while !is_done.load(Relaxed) {
                let mut account = || next(&mut random) % ACCOUNTS as u64 + 1;
                // The lower one comes first, so that two of these never wait for each other.
                let (a, b, c) = (account(), account(), account());
                let (first, last) = (a.min(b), a.max(b));
                let change = format!(
                    "WITH less AS (UPDATE accounts SET balance = balance + CASE id WHEN {first} THEN -5 ELSE 5 END WHERE id IN ({first}, {last}) AND {first} <> {last}),
                        moved AS (DELETE FROM accounts WHERE id = {c} AND {c} NOT IN ({first}, {last}) RETURNING *),
                        line AS (INSERT INTO moves VALUES ({count}))
                    UPDATE counter SET moves = moves + 1",
                );
                ask(&mut connection, "BEGIN").await.unwrap();
                ask(&mut connection, &change).await.unwrap();
                // It gets a new place, which is usually at the end.
                ask(&mut connection, &format!("INSERT INTO accounts SELECT {c}, {ACCOUNTS} * 100 - (SELECT sum(balance) FROM accounts), 'new' WHERE NOT EXISTS (SELECT FROM accounts WHERE id = {c})")).await.unwrap();
                ask(&mut connection, "COMMIT").await.unwrap();
                count += 1;
            }
            count
        })
    };
    /// Also if something fails before the end.
    struct Done<'a>(&'a AtomicBool);
    impl Drop for Done<'_> {
        fn drop(&mut self) {
            self.0.store(true, Relaxed);
        }
    }
    let changed = thread::scope(|scope| {
        let changes = scope.spawn(|| changes(1));
        let (engine, done) = (engine(), Done(&is_done));
        for round in 0..15 {
            for (sql, expected) in [
                ("SELECT count(*), sum(balance) FROM pg.accounts", vec![ACCOUNTS, 100 * ACCOUNTS]),
                ("SELECT count(DISTINCT id), min(id), max(id) FROM pg.accounts", vec![ACCOUNTS, 1, ACCOUNTS]),
                ("SELECT (SELECT sum(moves) FROM pg.counter) - (SELECT count(*) FROM pg.moves)", vec![0]),
                ("SELECT (SELECT sum(balance) FROM pg.accounts WHERE id <= 30000) + (SELECT sum(balance) FROM pg.accounts WHERE id > 30000)", vec![100 * ACCOUNTS]),
                ("SELECT count(*), sum(a.balance - b.balance) FROM pg.accounts AS a JOIN pg.accounts AS b ON a.id = b.id", vec![ACCOUNTS, 0]),
            ] {
                let found = run(&engine, &format!("ATTACH '{url}' AS pg; {sql}")).unwrap_or_else(|error| panic!("{sql}: {error}"));
                assert_eq!(found, [numbers(&expected)], "{sql} in round {round}");
            }
        }
        drop(done);
        changes.join().unwrap()
    });
    println!("{changed} changes");
    assert!(changed > 20, "{changed}");
}

/// Several statements in one call, each of which sees the tables as they are when it starts.
#[test]
fn several_statements() {
    let Some(server) = Postgres::start("ssl = off", |_| {}) else { return };
    let (runtime, url) = (Runtime::new().unwrap(), server.url("trusted"));
    runtime.block_on(async {
        let mut connection = open(&url).await;
        for sql in ["CREATE TABLE t AS SELECT n AS id, n % 10 AS part FROM generate_series(1, 200000) AS s(n)", "CREATE TABLE names AS SELECT n AS part, 'part ' || n AS name FROM generate_series(0, 9) AS s(n)"] {
            ask(&mut connection, sql).await.unwrap();
        }
    });
    let file = server.folder.join("result.parquet").display().to_string();
    let found = run(&engine(), &format!(
        "ATTACH '{url}' AS pg; ATTACH '{url}' AS other (CONNECTIONS 2);
        CREATE TEMP TABLE few AS SELECT * FROM pg.t WHERE id <= 100;
        CREATE VIEW named AS SELECT t.id, n.name FROM pg.public.t AS t JOIN other.public.names AS n ON t.part = n.part;
        SELECT count(*) FROM few;
        SELECT name, count(*) FROM named WHERE id <= 25 GROUP BY name ORDER BY name LIMIT 2;
        COPY (SELECT * FROM named) TO '{file}';
        SELECT count(*), count(DISTINCT name) FROM '{file}';
        SELECT count(*) FROM few JOIN pg.t ON few.id = t.id JOIN '{file}' AS f ON f.id = t.id;
        SELECT pg.public.t.id FROM pg.public.t WHERE t.id = 7"
    )).unwrap();
    let text = |rows: &[[&str; 2]]| rows.iter().map(|row| row.iter().map(|value| Some(value.to_string())).collect()).collect::<Rows>();
    assert_eq!(found, [numbers(&[100]), text(&[["part 0", "2"], ["part 1", "3"]]), numbers(&[200_000]), numbers(&[200_000, 10]), numbers(&[100]), numbers(&[7])]);
}

/// Connections break in the middle, or the server stops. That's an error, and not a wrong result, and nobody waits forever.
#[test]
fn servers_that_go_away() {
    let Some(server) = Postgres::start("ssl = off", |_| {}) else { return };
    let (runtime, url) = (Runtime::new().unwrap(), server.url("trusted"));
    runtime.block_on(async {
        let mut connection = open(&url).await;
        for sql in [
            "CREATE TABLE large AS SELECT n AS id, repeat('x', 200) AS filler FROM generate_series(1, 1000000) AS s(n)",
            "CREATE VIEW slow AS SELECT id, filler, CASE WHEN id > 100000 THEN pg_sleep(1000)::text END AS nothing FROM large",
        ] {
            ask(&mut connection, sql).await.unwrap();
        }
    });
    let ours = "FROM pg_stat_activity WHERE application_name = 'asmsql'";
    let slow = "SELECT count(nothing), max(filler) FROM pg.slow";
    // It takes long because of us, so all connections are busy with one table or wait.
    let busy = "SELECT count(*) FROM pg.large AS a JOIN pg.large AS b ON a.id % 3000 = b.id % 3000 WHERE a.filler <> b.filler OR a.id > 0";
    let engine = engine();
    for (sql, which) in [(slow, ""), (busy, ""), (busy, "ORDER BY backend_start DESC LIMIT 1"), (busy, "ORDER BY backend_start LIMIT 1")] {
        let running = Running::start(&engine, format!("ATTACH '{url}' AS pg; {sql}"));
        runtime.block_on(async {
            let mut connection = open(&url).await;
            until("it should run", async || value(&mut connection, &format!("SELECT count(*) {ours} AND query LIKE '%public%' AND state = 'active'")).await != "0").await;
            ask(&mut connection, &format!("SELECT pg_terminate_backend(pid) FROM (SELECT pid {ours} {which}) AS s")).await.unwrap();
        });
        // If everything was read from this one already, nothing is missing.
        match running.wait() {
            Err(error) => assert!(error.contains("terminating connection") || error.contains("the connection to PostgreSQL broke") || error.contains("snapshot"), "{sql}, {which}: {error}"),
            Ok(rows) => assert!(sql == busy && rows[0][0][0].as_deref() == Some("333334000"), "{sql}, {which}: {rows:?}"),
        }
        // The engine can still do everything else.
        assert_eq!(run(&engine, &format!("ATTACH '{url}' AS pg; SELECT count(*) FROM pg.large")).unwrap(), [numbers(&[1_000_000])]);
    }
    let running = Running::start(&engine, format!("ATTACH '{url}' AS pg; {slow}"));
    runtime.block_on(async {
        let mut connection = open(&url).await;
        until("it should run", async || value(&mut connection, &format!("SELECT count(*) {ours} AND state = 'active'")).await != "0").await;
    });
    let started = Instant::now();
    drop(server);
    let error = running.wait().unwrap_err();
    assert!(error.contains("terminating connection") || error.contains("the connection to PostgreSQL broke"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(20));
    let error = run(&engine, &format!("ATTACH '{url}' AS pg; SELECT count(*) FROM pg.large")).unwrap_err();
    assert!(error.contains("there's no connection to PostgreSQL"), "{error}");
}
