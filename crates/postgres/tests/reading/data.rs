//! The same tables on a server and as files, and random conditions about them.

#![allow(dead_code)]

use crate::common::{Postgres, ask, open, value};
use extension::Zone;
use postgres::Postgres as Source;
use runtime::{Cancel, Engine, Optimization, OptimizerOptions, Options};
use std::{collections::BTreeSet, sync::{Arc, LazyLock, mpsc::channel}, thread, time::Duration};
use tokio::runtime::Runtime;

pub type Rows = Vec<Vec<Option<String>>>;

/// How many orders there are. That's enough for several ranges and connections.
pub const ORDERS: usize = 300_000;

/// The same tables on a server and as files.
pub struct Data {
    pub server: Postgres,
    pub runtime: Runtime,
}

/// The name of a table, our query that makes its rows, and what it is on the server. Sums of these floats are exact.
pub const TABLES: [(&str, &str, &str); 3] = [
    (
        "orders",
        "SELECT i AS id, (i * 7919 % 2003)::INTEGER AS customer, CASE i % 5 WHEN 0 THEN 'open' WHEN 1 THEN 'paid' WHEN 2 THEN 'sent' WHEN 3 THEN '' END AS status, (i * 31 % 100000)::DECIMAL(10, 2) / 100 AS price_as_float,
            ((i * 31 % 100000) / 100.0)::DECIMAL(10, 2) AS price, TIMESTAMP '2024-01-01' + i * INTERVAL '97 seconds' AS placed, DATE '2024-01-01' + (i // 900)::INTEGER AS day, (i % 1000) / 8 AS ratio,
            'order ' || i || repeat(' x', (i % 40)::INTEGER) AS note, (i * 12345678901)::DECIMAL(30, 3) AS large, i % 3 = 0 AS urgent, (i % 200)::SMALLINT AS small, CASE WHEN i % 10 > 0 THEN i * 1000000007 % 9000001 END AS number,
            CASE WHEN i % 5000 = 0 THEN TIMESTAMPTZ 'infinity' WHEN i % 1000 = 1 THEN TIMESTAMPTZ '1890-01-01 00:00:07+00' + i * INTERVAL '31 minutes' WHEN i % 1000 > 2 THEN TIMESTAMPTZ '2024-01-01 00:00:00+00' + i * INTERVAL '97 seconds' END AS moment,
            CASE i % 8 WHEN 0 THEN 'NaN'::DOUBLE WHEN 1 THEN -(0.0::DOUBLE) WHEN 2 THEN 0.0 WHEN 3 THEN 'infinity'::DOUBLE WHEN 4 THEN '-infinity'::DOUBLE WHEN 6 THEN i % 5 WHEN 7 THEN -(i % 3) END AS odd,
            CASE i % 6 WHEN 0 THEN DATE 'infinity' WHEN 1 THEN DATE '-infinity' WHEN 2 THEN NULL ELSE DATE '2024-01-01' + (i % 400)::INTEGER END AS due,
            CASE i % 5 WHEN 0 THEN INTERVAL '24 hours' WHEN 1 THEN INTERVAL '1 day' WHEN 2 THEN INTERVAL '1 month' WHEN 3 THEN INTERVAL '30 days' END AS lasts
            FROM generate_series(1, 300000) AS s(i)",
        "id bigint PRIMARY KEY, customer integer NOT NULL, status text, price_as_float float8, price numeric(10, 2), placed timestamp, day date, ratio float8, note text, large numeric(30, 3), urgent boolean, small smallint, number bigint, moment timestamptz, odd float8, due date, lasts interval",
    ),
    (
        "customers",
        "SELECT i::INTEGER AS id, 'customer ' || i AS name, CASE i % 7 WHEN 0 THEN NULL WHEN 1 THEN 'PL' WHEN 2 THEN 'DE' ELSE 'US' END AS country, DATE '2020-01-01' + (i % 1000)::INTEGER AS since FROM generate_series(0, 1999) AS s(i)",
        "id integer PRIMARY KEY, name varchar(100), country char(2), since date",
    ),
    ("nothing", "SELECT i AS id, 'x' AS name FROM generate_series(1, 1) AS s(i) WHERE i > 1", "id bigint, name text"),
];

pub static DATA: LazyLock<Option<Data>> = LazyLock::new(|| {
    let server = Postgres::start("ssl = off", |_| {})?;
    let runtime = Runtime::new().unwrap();
    let engine = Engine::new(Options::default()).with_format(lines::CsvFormat::default()).with_format(parquet::ParquetFormat::default());
    let mut sql = vec![];
    for (name, query, columns) in TABLES {
        let path = |format: &str| server.folder.join(format!("{name}.{format}")).display().to_string();
        for format in ["parquet", "csv"] {
            engine.run_all(&format!("COPY ({query}) TO '{}'", path(format)), &Cancel::new(), |_| {}).unwrap_or_else(|error| panic!("{name}: {error}"));
        }
        sql.extend([format!("CREATE TABLE {name} ({columns})"), format!("COPY {name} FROM '{}' CSV HEADER", path("csv"))]);
    }
    sql.extend(["CREATE INDEX ON orders (customer)", "CREATE INDEX ON orders (placed)", "CREATE INDEX ON orders (status)", "CREATE VIEW recent AS SELECT * FROM orders WHERE day > '2024-06-01'"].map(String::from));
    sql.push("CREATE TABLE by_day (LIKE orders) PARTITION BY RANGE (day)".into());
    sql.extend(["'2024-01-01') TO ('2024-04-01'", "'2024-04-01') TO ('2024-05-01'", "'2024-05-01') TO ('2025-06-01'"].iter().enumerate().map(|(number, range)| format!("CREATE TABLE by_day_{number} PARTITION OF by_day FOR VALUES FROM ({range})")));
    sql.push("INSERT INTO by_day SELECT * FROM orders".into());
    sql.push("ANALYZE".into());
    runtime.block_on(async {
        let mut connection = open(&server.url("trusted")).await;
        for sql in sql {
            ask(&mut connection, &sql).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
        }
    });
    Some(Data { server, runtime })
});

impl Data {
    pub fn engine(&self, threads: usize) -> Arc<Engine> {
        self.engine_without(threads, BTreeSet::new())
    }

    /// Without some optimizations. It says what it decides.
    pub fn engine_without(&self, threads: usize, without: BTreeSet<Optimization>) -> Arc<Engine> {
        self.engine_in("UTC", threads, without)
    }

    /// For somebody in this time zone.
    pub fn engine_in(&self, zone: &str, threads: usize, without: BTreeSet<Optimization>) -> Arc<Engine> {
        let optimizer = OptimizerOptions { without, ..OptimizerOptions::default() };
        Arc::new(Engine::new(Options { threads, record: true, optimizer, time_zone: Zone::named(zone).unwrap(), ..Options::default() }).with_format(lines::CsvFormat::default()).with_format(parquet::ParquetFormat::default()).with_source(Source::default()))
    }

    /// Replaces names such as `{orders}`, and attaches the server.
    pub fn on_server(&self, sql: &str) -> String {
        format!("ATTACH '{}?application_name={}' AS pg; {}", self.server.url("trusted"), test(), sql.replace('{', "pg.public.").replace('}', ""))
    }

    /// The same with files. A view and partitions are just orders there.
    pub fn in_files(&self, sql: &str) -> String {
        let recent = "(SELECT * FROM {orders} WHERE day > '2024-06-01')";
        let sql = sql.replace("{recent} AS", &format!("{recent} AS")).replace("{recent}", &format!("{recent} AS r")).replace("{by_day}", "{orders}");
        sql.replace('{', &format!("'{}/", self.server.folder.display())).replace('}', ".parquet'")
    }

    /// The rows of a query, in any order.
    pub fn compare(&self, engine: &Arc<Engine>, sql: &str) -> Rows {
        self.compare_mixed(engine, sql, &[])
    }

    /// The same, but only those of its tables are on the server for which it says so.
    pub fn compare_mixed(&self, engine: &Arc<Engine>, sql: &str, places: &[bool]) -> Rows {
        let mut mixed = sql.to_string();
        // From the last one on, so that the others stay where they are.
        for (at, _) in sql.match_indices('{').zip(places).filter(|(_, on_server)| !**on_server).map(|(found, _)| found).collect::<Vec<_>>().into_iter().rev() {
            let end = at + sql[at..].find('}').unwrap() + 1;
            let end = if sql[end..].starts_with(" AS ") { end + sql[end + 4..].find(' ').map_or(sql.len() - end, |len| len + 4) } else { end };
            mixed.replace_range(at..end, &self.in_files(&sql[at..end]));
        }
        let [found, expected] = [self.on_server(&mixed), self.in_files(sql)].map(|sql_there| {
            let mut rows = rows(engine, &sql_there).unwrap_or_else(|error| panic!("{sql}: {error}"));
            rows.sort();
            rows
        });
        if found != expected {
            let row = found.iter().zip(&expected).position(|(found, expected)| found != expected);
            let of = |rows: &Rows| format!("{} rows, {:?}", rows.len(), row.map(|row| &rows[row]));
            panic!("{sql}\n{}\ninstead of\n{}", of(&found), of(&expected));
        }
        found
    }

    /// Runs something on the server itself.
    pub fn ask(&self, sql: &str) {
        self.runtime.block_on(async {
            let mut connection = open(&self.server.url("trusted")).await;
            for sql in sql.split("; ") {
                ask(&mut connection, sql).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
            }
        });
    }

    /// How many connections this test has at the moment.
    pub fn connections(&self) -> usize {
        let sql = format!("SELECT count(*) FROM pg_stat_activity WHERE application_name = '{}'", test());
        self.runtime.block_on(async { value(&mut open(&self.server.url("trusted")).await, &sql).await }).parse().unwrap()
    }
}

/// The test that runs on this thread. The server knows its connections by that name, because others use it at the same time.
fn test() -> String {
    thread::current().name().unwrap_or("asmsql").replace("::", "-")
}

/// On a thread that nobody waits for, so a query that never ends is a test that fails.
pub fn rows(engine: &Arc<Engine>, sql: &str) -> Result<Rows, String> {
    let (engine, whole, (sender, result)) = (engine.clone(), sql.to_string(), channel());
    thread::spawn(move || {
        let result = engine.query(&whole).map_err(|error| error.to_string());
        _ = sender.send(result.map(|result| result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect()));
    });
    result.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| panic!("it goes on: {}", sql.split_once("; ").map_or(sql, |(_, query)| query)))
}

pub struct Random(pub u64);

impl Random {
    pub fn below(&mut self, most: usize) -> usize {
        (random::next(&mut self.0) % most as u64) as usize
    }

    pub fn one_of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }
}

/// The columns of orders, with constants that some, all or none of their values are close to.
pub const COLUMNS: [(&str, &[&str]); 12] = [
    ("id", &["5", "77777", "299990", "300000", "3000000000", "150000.5", "-1"]),
    ("customer", &["0", "7", "1999", "2002", "1000", "5000000000"]),
    ("status", &["'open'", "'paid'", "''", "'zzz'", "'Open'", "'p'"]),
    ("price_as_float", &["0", "9.99", "500.5", "999.99", "1e300"]),
    ("price", &["0", "999.99", "500.005", "1000", "12.3"]),
    ("placed", &["TIMESTAMP '2024-01-01 00:01:37'", "TIMESTAMP '2024-02-01'", "TIMESTAMP 'infinity'", "TIMESTAMP '1900-01-01'", "DATE '2024-11-30'"]),
    ("day", &["DATE '2024-03-01'", "DATE '2024-01-01'", "DATE '2024-11-29'", "DATE '-infinity'", "TIMESTAMP '2024-05-05 12:00'"]),
    ("ratio", &["0", "62.5", "124.875", "0.3", "-1"]),
    ("note", &["'order 1 x'", "'order 12'", "'order 299999'", "'P'", "'order'"]),
    ("large", &["0", "12345678901", "1000000000000000", "3703703670300000.000", "98765431208.5"]),
    ("small", &["0", "199", "100", "100000", "-5"]),
    ("number", &["1000000007", "7", "4500000", "9000000", "1"]),
];

pub const PATTERNS: [&str; 6] = ["order 12%", "%x x", "order 7_", "%", "o%99 x%", "O%"];

pub fn condition(random: &mut Random, depth: usize) -> String {
    match random.below(if depth == 0 { 7 } else { 10 }) {
        0 => format!("o.{} IS {}NULL", random.one_of(&COLUMNS).0, random.one_of(&["", "NOT "])),
        1 => {
            let (column, values) = random.one_of(&COLUMNS);
            let list: Vec<&str> = (0..1 + random.below(4)).map(|_| random.one_of(values)).collect();
            format!("o.{column} {}IN ({})", random.one_of(&["", "", "NOT "]), list.join(", "))
        }
        2 => {
            let (column, values) = random.one_of(&COLUMNS);
            format!("o.{column} BETWEEN {} AND {}", random.one_of(values), random.one_of(values))
        }
        3 => format!("o.{} {}LIKE '{}'", random.one_of(&["note", "note", "status"]), random.one_of(&["", "", "NOT "]), random.one_of(&PATTERNS)),
        4..7 => {
            let (column, values) = random.one_of(&COLUMNS);
            format!("o.{column} {} {}", random.one_of(&["=", "<>", "<", "<=", ">", ">="]), random.one_of(values))
        }
        7 => format!("NOT ({})", condition(random, depth - 1)),
        8 => format!("({} OR {})", condition(random, depth - 1), condition(random, depth - 1)),
        _ => format!("{} AND {}", condition(random, depth - 1), condition(random, depth - 1)),
    }
}
