//! Queries of the engine over tables in PostgreSQL, which have to return the same as over Parquet files with the same rows.

mod common;

use common::{Postgres, ask, open, value};
use random::number;
use extension::{Facts, SourceKind, Zone};
use postgres::Postgres as Source;
use runtime::{Cancel, Engine, Options};
use std::{fs, sync::{Arc, LazyLock, Mutex, MutexGuard, mpsc::channel}, thread::{self, available_parallelism}, time::Duration};
use tokio::runtime::Runtime;

type Rows = Vec<Vec<Option<String>>>;

/// How many orders there are. That's enough for several ranges and connections.
const ORDERS: usize = 300_000;

/// The same tables on a server and as files.
struct Data {
    server: Postgres,
    runtime: Runtime,
    /// Only one test at a time, because some of them count connections.
    turn: Mutex<()>,
}

/// The name of a table, our query that makes its rows, and what it is on the server. Sums of these floats are exact.
const TABLES: [(&str, &str, &str); 3] = [
    (
        "orders",
        "SELECT i AS id, (i * 7919 % 2003)::INTEGER AS customer, CASE i % 5 WHEN 0 THEN 'open' WHEN 1 THEN 'paid' WHEN 2 THEN 'sent' WHEN 3 THEN '' END AS status, (i * 31 % 100000)::DECIMAL(10, 2) / 100 AS price_as_float,
            ((i * 31 % 100000) / 100.0)::DECIMAL(10, 2) AS price, TIMESTAMP '2024-01-01' + i * INTERVAL '97 seconds' AS placed, DATE '2024-01-01' + (i // 900)::INTEGER AS day, (i % 1000) / 8 AS ratio,
            'order ' || i || repeat(' x', (i % 40)::INTEGER) AS note, (i * 12345678901)::DECIMAL(30, 3) AS large, i % 3 = 0 AS urgent, (i % 200)::SMALLINT AS small, CASE WHEN i % 10 > 0 THEN i * 1000000007 % 9000001 END AS number
            FROM generate_series(1, 300000) AS s(i)",
        "id bigint PRIMARY KEY, customer integer NOT NULL, status text, price_as_float float8, price numeric(10, 2), placed timestamp, day date, ratio float8, note text, large numeric(30, 3), urgent boolean, small smallint, number bigint",
    ),
    (
        "customers",
        "SELECT i::INTEGER AS id, 'customer ' || i AS name, CASE i % 7 WHEN 0 THEN NULL WHEN 1 THEN 'PL' WHEN 2 THEN 'DE' ELSE 'US' END AS country, DATE '2020-01-01' + (i % 1000)::INTEGER AS since FROM generate_series(0, 1999) AS s(i)",
        "id integer PRIMARY KEY, name varchar(100), country char(2), since date",
    ),
    ("nothing", "SELECT i AS id, 'x' AS name FROM generate_series(1, 1) AS s(i) WHERE i > 1", "id bigint, name text"),
];

static DATA: LazyLock<Option<Data>> = LazyLock::new(|| {
    let server = Postgres::start("ssl = off", |_| {})?;
    let runtime = Runtime::new().unwrap();
    let engine = Engine::new(Options::default());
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
    Some(Data { server, runtime, turn: Mutex::default() })
});

impl Data {
    /// Another test that has failed makes no difference.
    fn turn(&self) -> MutexGuard<'_, ()> {
        self.turn.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn engine(&self, threads: usize) -> Arc<Engine> {
        Arc::new(Engine::new(Options { threads, ..Options::default() }).with_source(Source))
    }

    /// Replaces names such as `{orders}`, and attaches the server.
    fn on_server(&self, sql: &str) -> String {
        format!("ATTACH '{}' AS pg; {}", self.server.url("trusted"), sql.replace('{', "pg.public.").replace('}', ""))
    }

    /// The same with files. A view and partitions are just orders there.
    fn in_files(&self, sql: &str) -> String {
        let recent = "(SELECT * FROM {orders} WHERE day > '2024-06-01')";
        let sql = sql.replace("{recent} AS", &format!("{recent} AS")).replace("{recent}", &format!("{recent} AS r")).replace("{by_day}", "{orders}");
        sql.replace('{', &format!("'{}/", self.server.folder.display())).replace('}', ".parquet'")
    }

    /// The rows of a query, in any order.
    fn compare(&self, engine: &Arc<Engine>, sql: &str) -> Rows {
        self.compare_mixed(engine, sql, &[])
    }

    /// The same, but only those of its tables are on the server for which it says so.
    fn compare_mixed(&self, engine: &Arc<Engine>, sql: &str, places: &[bool]) -> Rows {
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
    fn ask(&self, sql: &str) {
        self.runtime.block_on(async {
            let mut connection = open(&self.server.url("trusted")).await;
            for sql in sql.split("; ") {
                ask(&mut connection, sql).await.unwrap_or_else(|error| panic!("{sql}: {error}"));
            }
        });
    }

    /// How many connections the server has for us.
    fn connections(&self) -> usize {
        self.runtime.block_on(async { value(&mut open(&self.server.url("trusted")).await, "SELECT count(*) FROM pg_stat_activity WHERE application_name = 'asmsql'").await }).parse().unwrap()
    }
}

/// On a thread that nobody waits for, so a query that never ends is a test that fails.
fn rows(engine: &Arc<Engine>, sql: &str) -> Result<Rows, String> {
    let (engine, whole, (sender, result)) = (engine.clone(), sql.to_string(), channel());
    thread::spawn(move || {
        let result = engine.query(&whole).map_err(|error| error.to_string());
        _ = sender.send(result.map(|result| result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect()));
    });
    result.recv_timeout(Duration::from_secs(60)).unwrap_or_else(|_| panic!("it goes on: {}", sql.split_once("; ").map_or(sql, |(_, query)| query)))
}

#[test]
fn same_as_files() {
    let Some(data) = &*DATA else { return };
    let _turn = data.turn();
    let mut empty = 0;
    for threads in [1, available_parallelism().unwrap().get().min(4)] {
        let engine = data.engine(threads);
        for sql in include_str!("attached.sql").split(";\n").map(str::trim).filter(|sql| !sql.is_empty()) {
            empty += data.compare(&engine, sql).is_empty() as usize;
        }
    }
    assert!(empty < 6, "{empty} results have no rows, so they say little");
    assert_eq!(data.connections(), 0, "all of them are closed");
    // The server writes that down if somebody just leaves.
    assert_eq!(data.server.log().lines().filter(|line| line.contains("unexpected EOF")).collect::<Vec<_>>(), [""; 0]);
}

#[test]
fn errors() {
    let Some(data) = &*DATA else { return };
    let (_turn, engine) = (data.turn(), data.engine(2));
    let error = |sql: &str| rows(&engine, &data.on_server(sql)).expect_err(sql);
    assert_eq!(error("SELECT * FROM {missing}"), "there's no table `public.missing` in PostgreSQL");
    assert_eq!(error("SELECT * FROM pg.a.b.c"), "`a.b.c` isn't a table in PostgreSQL. After the name of the database, there's a schema and a table");
    // One that only comes up while the rows are read.
    data.ask("CREATE VIEW broken AS SELECT id, 10 / (id - 250000) AS part FROM orders");
    assert_eq!(error("SELECT sum(part) FROM {broken}"), "public.broken: PostgreSQL says: division by zero (22012)");
    for (options, why) in [("CONNECTIONS 0", "from 1 to 64"), ("CONNECTIONS 'many'", "from 1 to 64"), ("CONNECTIONS 65", "from 1 to 64"), ("SPEED 5", "`speed`")] {
        let error = rows(&engine, &format!("ATTACH '{}' AS pg ({options}); SELECT 5", data.server.url("trusted"))).unwrap_err();
        assert!(error.contains(why), "{error}");
    }
    // Also after an error, nobody just leaves.
    assert_eq!(data.server.log().lines().filter(|line| line.contains("unexpected EOF")).collect::<Vec<_>>(), [""; 0]);
    let one = format!("ATTACH '{}' AS pg (CONNECTIONS 1); SELECT count(*) FROM pg.orders", data.server.url("trusted"));
    assert_eq!(rows(&engine, &one).unwrap(), [[Some(ORDERS.to_string())]]);
    // Nothing is wrong as long as nobody needs it.
    assert_eq!(rows(&engine, "ATTACH 'postgres://nobody@127.0.0.1:1/x' AS pg; SELECT 5").unwrap(), [[Some("5".to_string())]]);
    assert_eq!(data.connections(), 0);
}

/// Whatever is wrong with a URL, or whatever the server says, its password isn't in the error.
#[test]
fn passwords_stay_hidden() {
    // Anybody can log in, if the password is right.
    let let_in = |folder: &std::path::Path| {
        let path = folder.join("pg_hba.conf");
        fs::write(&path, fs::read_to_string(&path).unwrap().replace("reject", "scram-sha-256")).unwrap();
    };
    let Some(server) = Postgres::start("ssl = off", let_in) else { return };
    let data = Data { server, runtime: Runtime::new().unwrap(), turn: Mutex::default() };
    let (engine, port) = (data.engine(1), data.server.port);
    data.ask("CREATE USER hidden PASSWORD 'other'; CREATE USER hidden2 PASSWORD 'hunter2'; CREATE TABLE orders (id integer); CREATE TABLE numbers AS SELECT 5 AS n; GRANT SELECT ON numbers TO hidden2");
    let right = format!("postgres://hidden2:hunter2@127.0.0.1:{port}/postgres");
    let mut errors = vec![];
    for url in [
        format!("postgres://hidden:hunter2@127.0.0.1:{port}/postgres"),
        format!("postgres://hidden2:hunter2@127.0.0.1:{port}/missing"),
        format!("postgres://scram:hunter2@127.0.0.1:{port}/postgres"),
        format!("postgres://plain:hunter2@127.0.0.1:{port}/postgres"),
        format!("postgres://md5:hunter2@127.0.0.1:{port}/postgres"),
        format!("postgres://scram:hunter2@127.0.0.1:{port}/postgres?sslmode=require"),
        format!("postgres://scram@127.0.0.1:{port}/postgres?password=hunter2"),
        format!("postgres://scram@127.0.0.1:{port}/postgres?password=hunter2&sslmode=sometimes"),
        format!("postgres://scram@127.0.0.1:{port}/postgres?pasword=hunter2"),
        format!("postgres://scram@127.0.0.1:{port}/postgres?password=a&hunter2"),
        "postgres://anna:hunter2@127.0.0.1:1/x".into(),
        "postgres://anna:hunter2@no.such.host.invalid/x".into(),
        // Somebody hasn't encoded these.
        "postgres://anna:hunter2/3@127.0.0.1:1/x".into(),
        "postgres://anna:hunter2@3@127.0.0.1:1/x".into(),
        "postgres://anna:hunter2?3@127.0.0.1:1/x".into(),
        "postgres://anna:hunter2#3@127.0.0.1:1/x".into(),
        "postgres://anna:hunter2:3@127.0.0.1:1/x".into(),
        "postgres://anna:hunter2%zz@127.0.0.1:1/x".into(),
        "postgres://anna:1/hunter2@127.0.0.1:1/x".into(),
        "postgres://127.0.0.1:hunter2/x".into(),
        "postgres://anna:hunter2@127.0.0.1:many/x".into(),
        "postgres://anna:hunter2@[::1/x".into(),
        "postgres://anna:hunter2@127.0.0.1:1/x?connect_timeout=soon".into(),
        "postgres://anna:hunter2@127.0.0.1:0/x".into(),
        "postgres://anna:hunter2@127.0.0.1:99999/x".into(),
        "postgres://:hunter2@127.0.0.1:1/x".into(),
        "postgres://anna:hunter2@127.0.0.1:1,127.0.0.1:2/x?port=3,4,5".into(),
        "postgres://anna@127.0.0.1:1/x?sslpassword=hunter2".into(),
        "postgres://anna@127.0.0.1:1/x?password=1&hunter2=3".into(),
        "postgres://anna@127.0.0.1:1/x?password=hunter2%".into(),
        "postgres://anna@127.0.0.1:1/x?password=1&password=hunter2".into(),
        "postgres:/anna:hunter2@127.0.0.1/x".into(),
        "mysql://anna:hunter2@127.0.0.1/x".into(),
        "anna:hunter2@127.0.0.1/x".into(),
    ] {
        errors.push((url.clone(), engine.query(&format!("ATTACH '{url}' AS pg; SELECT * FROM pg.public.orders")).err()));
    }
    // The password is right here, and something else is wrong.
    for sql in ["SELECT * FROM pg.public.missing", "SELECT * FROM pg.public.orders", "SELECT missing FROM pg.public.orders", "SELECT * FROM pg", "SELECT FROM WHERE"] {
        errors.push((sql.into(), engine.query(&format!("ATTACH '{right}' AS pg; {sql}")).err()));
    }
    for options in ["SPEED 5", "CONNECTIONS 0", "READ_ONLY false", "TYPE mysql", "5", "PASSWORD 'hunter2'", "CONNECTIONS 'hunter2'"] {
        errors.push((options.into(), engine.query(&format!("ATTACH '{right}' AS pg ({options}); SELECT 5")).err()));
    }
    for (what, error) in errors {
        let error = error.unwrap_or_else(|| panic!("{what} is wrong"));
        for shown in [error.to_string(), format!("{error:?}")] {
            println!("{what}\n    {shown}");
            assert!(!shown.contains("hunter"), "{what}: {shown}");
        }
    }
    for sql in ["EXPLAIN SELECT count(*) FROM pg.public.numbers", "EXPLAIN ANALYZE SELECT count(*) FROM pg.public.numbers", "DESCRIBE SELECT * FROM pg.public.numbers"] {
        let shown = format!("{:?}", rows(&engine, &format!("ATTACH '{right}' AS pg; {sql}")).unwrap());
        assert!(!shown.contains("hunter"), "{shown}");
    }
}

/// About how many rows there are, also in a view.
#[test]
fn estimates() {
    let Some(data) = &*DATA else { return };
    let _turn = data.turn();
    let names = ["orders", "customers", "nothing", "recent", "by_day"].map(|name| vec!["public".to_string(), name.to_string()]);
    let source = Source.attach(&data.server.url("trusted"), &[]).unwrap();
    let facts: Vec<Facts> = data.runtime.block_on(async {
        let tables = source.clone().open(names.into(), Zone::utc()).await.unwrap();
        let facts = tables.iter().map(|table| table.schema().facts).collect();
        drop(tables);
        source.finish().await;
        facts
    });
    for (facts, [least, most]) in facts.iter().zip([[ORDERS; 2], [2000; 2], [0, 0], [100_000, 200_000], [ORDERS; 2]]) {
        assert!((least..=most).contains(&facts.estimated_rows.0) && facts.most_rows >= least, "{} of {}", facts.estimated_rows.0, facts.most_rows);
    }
}

struct Random(u64);

impl Random {
    fn below(&mut self, most: usize) -> usize {
        (random::next(&mut self.0) % most as u64) as usize
    }

    fn one_of<T: Copy>(&mut self, all: &[T]) -> T {
        all[self.below(all.len())]
    }
}

/// The columns of orders, with constants that some, all or none of their values are close to.
const COLUMNS: [(&str, &[&str]); 12] = [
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

const PATTERNS: [&str; 6] = ["order 12%", "%x x", "order 7_", "%", "o%99 x%", "O%"];

fn condition(random: &mut Random, depth: usize) -> String {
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

/// Totals that don't depend on the order of the rows.
fn totals(random: &mut Random) -> String {
    let totals: Vec<String> = (0..1 + random.below(3)).map(|_| {
        let column = random.one_of(&COLUMNS).0;
        match random.below(6) {
            0 => "count(*)".into(),
            1 => format!("count(o.{column})"),
            2 => format!("min(o.{column})"),
            3 => format!("max(o.{column})"),
            4 => format!("count(DISTINCT o.{column})"),
            _ => format!("sum(o.{})", random.one_of(&["id", "price", "large", "ratio", "small", "number"])),
        }
    }).collect();
    totals.join(", ")
}

fn query(random: &mut Random) -> String {
    let (orders, filter, totals) = (random.one_of(&["{orders}", "{orders}", "{by_day}", "{recent}"]), condition(random, 2), totals(random));
    let about_customers = random.one_of(&["c.country = 'PL'", "c.id < 40", "c.since > DATE '2022-08-01'", "c.name LIKE '%77%'", "c.country IS NULL", "true"]);
    let key = random.one_of(&["status", "day", "small", "customer", "urgent"]);
    match random.below(9) {
        0 | 1 => format!("SELECT {totals} FROM {orders} AS o WHERE {filter}"),
        2 => format!("SELECT o.{key}, {totals} FROM {orders} AS o WHERE {filter} GROUP BY o.{key}"),
        3 => format!("SELECT {totals}, count(c.name) FROM {orders} AS o JOIN {{customers}} AS c ON o.customer = c.id WHERE {filter} AND {about_customers}"),
        4 => format!("SELECT c.country, {totals} FROM {{customers}} AS c LEFT JOIN {orders} AS o ON o.customer = c.id AND {filter} WHERE {about_customers} GROUP BY c.country"),
        5 => format!("SELECT {totals} FROM {orders} AS o WHERE o.customer {}IN (SELECT c.id FROM {{customers}} AS c WHERE {about_customers}) AND {filter}", random.one_of(&["", "", "NOT "])),
        6 => format!("SELECT {totals} FROM {orders} AS o JOIN {{orders}} AS p ON o.number = p.id WHERE {filter} AND p.small < {}", random.one_of(&[1, 20, 200])),
        7 => format!("SELECT o.id, o.note, o.large, o.placed FROM {orders} AS o WHERE {filter} ORDER BY o.{}, o.id LIMIT {}", random.one_of(&COLUMNS).0, random.one_of(&[1, 10, 3000])),
        _ => format!("SELECT count(*), count(DISTINCT id) FROM (SELECT o.id FROM {orders} AS o WHERE {filter} LIMIT {}) AS s", random.one_of(&[1, 10, 3000, 200000])),
    }
}

#[test]
fn random_queries() {
    let Some(data) = &*DATA else { return };
    let _turn = data.turn();
    let (mut random, mut found) = (Random(1), 0);
    let engines = [1, 4].map(|threads| data.engine(threads));
    for _ in 0..number("QUERIES", 150) {
        let (sql, engine) = (query(&mut random), random.one_of(&[0, 1]));
        // Each table is on the server, or some of them are files.
        let places: Vec<bool> = sql.matches('{').map(|_| random.below(4) > 0).collect();
        found += data.compare_mixed(&engines[engine], &sql, &places).iter().any(|row| row.iter().any(|value| value.as_ref().is_some_and(|value| value != "0"))) as usize;
    }
    assert!(found > 50, "most queries should find something: {found}");
}

/// What the server gets, as it writes it down itself.
#[test]
fn asks_for_little() {
    let Some(server) = Postgres::start("ssl = off\nlog_statement = 'all'", |_| {}) else { return };
    let data = Data { server, runtime: Runtime::new().unwrap(), turn: Mutex::default() };
    data.ask("CREATE TABLE t (id integer PRIMARY KEY, a integer, b integer, c text COLLATE \"en-US-x-icu\", filler text)");
    data.ask("INSERT INTO t SELECT n, n % 1000, n % 7, 'text ' || n, repeat('x', 100) FROM generate_series(1, 400000) AS s(n); CREATE INDEX ON t (a); CREATE INDEX ON t (c); VACUUM ANALYZE t; CREATE VIEW v AS SELECT id, b FROM t WHERE b < 5");
    let (engine, seen) = (data.engine(4), Mutex::new(0));
    // Everything that it was asked about these tables, apart from the catalog.
    let asked = |sql: &str| -> (Rows, Vec<String>) {
        let log = data.server.log();
        *seen.lock().unwrap() = log.len();
        let rows = rows(&engine, &format!("ATTACH '{}' AS pg; {sql}", data.server.url("trusted"))).unwrap_or_else(|error| panic!("{sql}: {error}"));
        let log = data.server.log()[*seen.lock().unwrap()..].to_string();
        let asked = log.lines().filter_map(|line| Some(line.split_once("execute <unnamed>: ")?.1)).filter(|sql| sql.contains("\"public\".")).map(String::from).collect();
        (rows, asked)
    };
    let one = |number: i64| vec![vec![Some(number.to_string())]];

    // A single row, by its key. Nobody has to ask whether there's an index for that.
    let (rows, sql) = asked("SELECT a FROM pg.t WHERE id = 77777");
    assert_eq!((rows, &sql[..]), (one(777), &["SELECT \"id\", \"a\" FROM \"public\".\"t\" WHERE \"id\" = $1".to_string()][..]));
    // Another index, where no value is common.
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE a = 5");
    assert_eq!((rows, &sql[..]), (one(400), &["SELECT \"a\" FROM \"public\".\"t\" WHERE \"a\" = $1".to_string()][..]));
    // Here, that isn't clear, and the server says that it uses it.
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE a IN (5, 6, 7, 8)");
    assert_eq!(rows, one(1600));
    assert!(sql.len() == 2 && sql[0].starts_with("EXPLAIN SELECT") && !sql[1].contains("ctid") && sql[1].contains("\"a\" = ANY ($1)"), "{sql:?}");
    // The order of this index is another one than ours, but it can still find a single text.
    let (rows, sql) = asked("SELECT a FROM pg.t WHERE c = 'text 5005'");
    assert_eq!(rows, one(5));
    assert_eq!(sql.len(), 1, "{sql:?}");
    assert!(sql[0].ends_with("FROM \"public\".\"t\" WHERE \"c\" = $1"), "{sql:?}");
    // And where it isn't worth it.
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE a > 100");
    assert_eq!(rows, one(400 * 899));
    assert!(sql[0].starts_with("EXPLAIN") && sql.len() > 3 && sql[1..].iter().all(|sql| sql.contains("ctid") && sql.contains("\"a\" > $1")), "{sql:?}");
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE b = 3 AND c LIKE 'text 1%'");
    assert_eq!(rows.len(), 1);
    assert!(sql[1..].iter().all(|sql| sql.starts_with("SELECT \"b\", \"c\" FROM") && sql.contains("ctid") && sql.contains("\"b\" = $1") && sql.contains("\"c\" COLLATE \"C\" >= $2")), "{sql:?}");
    // Without an index, there's nothing to ask.
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE b = 3");
    assert_eq!(rows.len(), 1);
    assert!(sql.iter().all(|sql| sql.starts_with("SELECT \"b\" FROM") && sql.contains("ctid")), "{sql:?}");
    // Nulls are a condition like any other, and here, the server knows that there are none.
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE b IS NULL");
    assert_eq!(rows, one(0));
    assert!(!sql.is_empty() && sql.iter().all(|sql| sql.contains("\"b\" IS NULL")), "{sql:?}");
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE id IS NULL");
    assert_eq!((rows, sql), (one(0), vec![]));
    // Only the first rows, from a single connection.
    let (rows, sql) = asked("SELECT c FROM pg.t LIMIT 10");
    assert_eq!(rows.len(), 10);
    assert_eq!(sql, ["SELECT \"c\" FROM \"public\".\"t\" LIMIT 10"]);
    // Somebody who finds enough stops.
    let (rows, sql) = asked("SELECT count(*) FROM (SELECT c FROM pg.t WHERE b = 3 LIMIT 10) AS s");
    assert_eq!(rows, one(10));
    assert_eq!(sql.len(), 1, "{sql:?}");
    // Nothing can match.
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE a > 3000000000");
    assert_eq!((rows, sql), (one(0), vec![]));
    // The keys of a join.
    let (rows, sql) = asked("SELECT sum(t.a) FROM (VALUES (5), (50), (500)) AS k(id) JOIN pg.t AS t ON t.id = k.id");
    assert_eq!(rows, one(555));
    assert!(sql.last().unwrap().contains("\"id\" = ANY ($1)") && !sql.last().unwrap().contains("ctid"), "{sql:?}");
    // Many of them, some at a time. The server says first whether it uses the index for that.
    let (rows, sql) = asked("SELECT count(*), count(DISTINCT t.id) FROM generate_series(1, 5000) AS k(id) JOIN pg.t AS t ON t.id = 2 * k.id");
    assert_eq!(rows, [[Some("5000".to_string()), Some("5000".to_string())]]);
    assert!(sql.len() == 6 && sql[0].starts_with("EXPLAIN") && sql.iter().all(|sql| sql.contains("\"id\" = ANY ($1)") && !sql.contains("ctid")), "{sql:?}");
    // The more pages a table has, the more keys it wants to know. An index is only worth it for 15% of the rows if those with similar keys are next to each other. Otherwise, the keys are a condition for each
    // range of pages, or only the smallest and largest one if there are too many for a table of this size.
    data.ask("CREATE TABLE wide WITH (fillfactor = 10) AS SELECT n AS id, n * 7919 % 100003 AS mixed, repeat('x', 100) AS filler FROM generate_series(1, 100000) AS s(n); CREATE INDEX ON wide (id); CREATE INDEX ON wide (mixed); ANALYZE wide");
    for (column, keys, has_ranges, condition) in [("id", 15_000, false, "\"id\" = ANY ($1)"), ("mixed", 10_000, true, "\"mixed\" = ANY ($1)"), ("mixed", 15_000, true, "\"mixed\" >= $1")] {
        let (rows, sql) = asked(&format!("SELECT count(*), min(length(w.filler)) FROM generate_series(1, {keys}) AS k(id) JOIN pg.wide AS w ON w.{column} = 3 * k.id"));
        assert_eq!(rows, [[Some(keys.to_string()), Some("100".to_string())]]);
        // If the server's estimate is too large, it first counts the rows for some of the keys.
        let sql: Vec<String> = sql.into_iter().filter(|sql| !sql.starts_with("SELECT count(*) FROM (SELECT")).collect();
        assert!(sql[0].starts_with("EXPLAIN") && sql[1..].iter().all(|sql| sql.contains(condition) && sql.contains("ctid") == has_ranges), "{sql:?}");
        assert!(has_ranges || sql.len() == 1 + keys / 1000, "{sql:?}");
    }
    // An index would find 10% of the rows here, of which other conditions leave few. Going through all pages with several connections is faster.
    let (rows, sql) = asked("SELECT count(*) FROM pg.t WHERE a < 100 AND b = 3");
    assert_eq!(rows.len(), 1);
    assert!(sql[0].starts_with("EXPLAIN") && sql.len() > 3 && sql[1..].iter().all(|sql| sql.contains("ctid")), "{sql:?}");
    // A view.
    let (rows, sql) = asked("SELECT count(*) FROM pg.v WHERE id <= 70");
    assert_eq!(rows, one(50));
    assert!(sql.last().unwrap().contains("FROM \"public\".\"v\" WHERE \"id\" <= $1"), "{sql:?}");
    // Every page is read once.
    let (rows, sql) = asked("SELECT count(DISTINCT id) FROM pg.t");
    assert_eq!(rows, one(400_000));
    assert!(sql.len() > 4 && sql.iter().all(|sql| sql.contains("ctid >=")), "{sql:?}");
}
