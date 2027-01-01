//! Queries of the engine over tables in PostgreSQL, which have to return the same as over Parquet files with the same rows.

mod common;

use common::{Postgres, ask, open, value};
use random::number;
use extension::{Asked, Facts, SourceKind, Zone};
use postgres::Postgres as Source;
use runtime::{Cancel, Engine, Optimization, OptimizerOptions, Options};
use std::{collections::BTreeSet, fs, sync::{Arc, LazyLock, Mutex, MutexGuard, mpsc::channel}, thread::{self, available_parallelism}, time::Duration};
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
            'order ' || i || repeat(' x', (i % 40)::INTEGER) AS note, (i * 12345678901)::DECIMAL(30, 3) AS large, i % 3 = 0 AS urgent, (i % 200)::SMALLINT AS small, CASE WHEN i % 10 > 0 THEN i * 1000000007 % 9000001 END AS number,
            CASE WHEN i % 5000 = 0 THEN TIMESTAMPTZ 'infinity' WHEN i % 1000 = 1 THEN TIMESTAMPTZ '1890-01-01 00:00:07+00' + i * INTERVAL '31 minutes' WHEN i % 1000 > 2 THEN TIMESTAMPTZ '2024-01-01 00:00:00+00' + i * INTERVAL '97 seconds' END AS moment
            FROM generate_series(1, 300000) AS s(i)",
        "id bigint PRIMARY KEY, customer integer NOT NULL, status text, price_as_float float8, price numeric(10, 2), placed timestamp, day date, ratio float8, note text, large numeric(30, 3), urgent boolean, small smallint, number bigint, moment timestamptz",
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
        self.engine_without(threads, BTreeSet::new())
    }

    /// Without some optimizations. It says what it decides.
    fn engine_without(&self, threads: usize, without: BTreeSet<Optimization>) -> Arc<Engine> {
        self.engine_in("UTC", threads, without)
    }

    /// For somebody in this time zone.
    fn engine_in(&self, zone: &str, threads: usize, without: BTreeSet<Optimization>) -> Arc<Engine> {
        let optimizer = OptimizerOptions { without, ..OptimizerOptions::default() };
        Arc::new(Engine::new(Options { threads, record: true, optimizer, time_zone: Zone::named(zone).unwrap(), ..Options::default() }).with_source(Source))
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
    for sql in ["SELECT sum(part) FROM {broken}", "SELECT part FROM {broken} WHERE id > 200000 ORDER BY part + 1 LIMIT 3"] {
        let error = error(sql);
        assert!(error.starts_with("public.broken: PostgreSQL says: division by zero (22012)"), "{sql}: {error}");
    }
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
        let tables = source.clone().open(names.map(Asked::Table).into(), Zone::utc()).await.unwrap();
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

/// Something with groups, which the server may make: whether it has groups over one table, and the query.
fn query_with_groups(random: &mut Random) -> String {
    let orders = random.one_of(&["{orders}", "{orders}", "{by_day}", "{recent}"]);
    let mut keys: Vec<&str> = (0..random.below(4)).map(|_| random.one_of(&["status", "day", "small", "customer", "urgent", "price", "large", "placed", "ratio"])).collect();
    keys.sort();
    keys.dedup();
    let filter = match random.below(4) {
        0 => String::new(),
        // Most of these are conditions of single columns.
        1 | 2 => format!("WHERE {}", (0..1 + random.below(2)).map(|_| condition(random, 0)).collect::<Vec<_>>().join(" AND ")),
        _ => format!("WHERE {}", condition(random, 2)),
    };
    // Often several of the same column.
    let columns = [random.one_of(&COLUMNS).0, random.one_of(&["price", "small", "number", "id", "large", "customer"])];
    let aggregates: Vec<String> = (0..1 + random.below(4)).enumerate().map(|(number, _)| {
        let (any, numbers) = (columns[random.below(2)], columns[1]);
        let aggregate = match random.below(11) {
            0 | 1 => "count(*)".into(),
            2 => format!("count(o.{any})"),
            3 => format!("min(o.{any})"),
            4 => format!("max(o.{any})"),
            5 => format!("avg(o.{numbers})"),
            6 => format!("count(DISTINCT o.{any})"),
            7 => format!("sum(DISTINCT o.{numbers})"),
            8 => "bool_or(o.urgent)".into(),
            _ => format!("sum(o.{numbers})"),
        };
        format!("{aggregate} AS a{number}")
    }).collect();
    let by = |keys: &[&str]| keys.iter().map(|key| format!("o.{key}")).collect::<Vec<_>>().join(", ");
    let list = keys.iter().map(|key| format!("o.{key}")).chain(aggregates).collect::<Vec<_>>().join(", ");
    let having = random.one_of(&["", "", "HAVING count(*) > 100", "HAVING sum(o.id) > 10000000 AND count(*) < 100000", "HAVING max(o.price) IS NOT NULL", "HAVING min(o.small) = 0"]);
    if keys.is_empty() {
        return match random.below(3) {
            0 => format!("SELECT {list}, count(*) > 5 FROM {orders} AS o {filter} {having}"),
            _ => format!("SELECT {list} FROM {orders} AS o {filter}"),
        };
    }
    let groups = format!("FROM {orders} AS o {filter} GROUP BY {} {having}", by(&keys));
    let places = (1..=keys.len()).map(|place| place.to_string()).collect::<Vec<_>>().join(", ");
    match random.below(9) {
        0..3 => format!("SELECT {list} {groups}"),
        3 | 4 => format!("SELECT {list} {groups} ORDER BY a0 {}, {places} LIMIT {} OFFSET {}", random.one_of(&["DESC", "", "NULLS FIRST"]), random.one_of(&[1, 10, 500]), random.one_of(&[0, 0, 3])),
        5 => format!("SELECT DISTINCT {} FROM {orders} AS o {filter}", by(&keys)),
        6 => format!("SELECT {list} FROM {orders} AS o {filter} GROUP BY {} ({}) {having}", random.one_of(&["ROLLUP", "CUBE"]), by(&keys)),
        // With a join above the groups, and one that they could be made before.
        7 => format!("SELECT c.name, g.* FROM (SELECT o.customer AS k, count(*) AS n, sum(o.price) AS s, max(o.note) AS m FROM {orders} AS o {filter} GROUP BY o.customer {having}) AS g JOIN {{customers}} AS c ON g.k = c.id WHERE c.id < {}", random.one_of(&[10, 5000])),
        _ => format!("SELECT c.country, count(*), sum(o.price), avg(o.number){} FROM {orders} AS o JOIN {{customers}} AS c ON o.customer = c.id {filter} GROUP BY c.country", random.one_of(&["", ", count(DISTINCT o.small)"])),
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

/// Groups that the server makes, put together, have to be the same as if we had made them of all rows.
/// Keys and values that are calculated. The server has no idea of these.
const CALCULATED_KEYS: [&str; 20] = [
    "date_trunc('month', o.day)",
    "extract(year FROM o.day) * 100 + extract(month FROM o.day)",
    "extract(dow FROM o.day)",
    "o.day + 7",
    "upper(o.status)",
    "length(o.status) > 3",
    "coalesce(o.status, 'none') || '-' || o.urgent",
    "o.small // 50",
    "o.small % 7",
    "CASE WHEN o.urgent THEN o.status ELSE 'not urgent' END",
    "o.customer < 1000",
    "o.status IS NULL",
    "date_trunc('month', o.placed)",
    "o.placed::DATE",
    "extract(hour FROM o.placed)",
    "time_bucket(INTERVAL '6 hours', o.placed)",
    "date_trunc('month', o.moment)",
    "date_trunc('day', o.moment)",
    "extract(hour FROM o.moment)",
    "extract(year FROM o.moment) < 1900",
];

/// Something that `sum`, `avg`, `min` and `max` can be about.
fn calculated(random: &mut Random, depth: usize) -> String {
    match random.below(if depth == 0 { 4 } else { 12 }) {
        0 => format!("o.{}", random.one_of(&["price", "price", "id", "number", "customer"])),
        1 => format!("o.{}", random.one_of(&["small", "small", "price"])),
        2 => random.one_of(&["1", "0", "2.5", "NULL", "-3"]).to_string(),
        3 => format!("CASE WHEN o.urgent THEN {} END", random.one_of(&["1", "o.small", "o.price"])),
        4..7 => format!("({}) * ({})", calculated(random, depth - 1), random.one_of(&["o.small", "1 - o.small", "2", "0.05", "length(o.status)", "o.small // 3 + 1", "o.customer"])),
        7 | 8 => format!("({}) {} ({})", calculated(random, depth - 1), random.one_of(&["+", "-"]), calculated(random, depth - 1)),
        9 | 10 => format!("CASE WHEN {} THEN {} ELSE {} END", random.one_of(&["o.status = 'paid'", "o.moment < TIMESTAMPTZ '2024-02-01 00:00:00+00'", "o.status LIKE '%n'", "o.small > 100 OR o.urgent", "o.status IS NULL", "o.day < DATE '2024-03-01'"]), calculated(random, depth - 1), calculated(random, depth - 1)),
        _ => format!("abs({})", calculated(random, depth - 1)),
    }
}

/// The same where the server gets more keys, so that everything is calculated here.
fn query_with_calculations(random: &mut Random) -> String {
    let orders = random.one_of(&["{orders}", "{orders}", "{by_day}", "{recent}"]);
    let mut keys: Vec<&str> = (0..random.below(3)).map(|_| random.one_of(&CALCULATED_KEYS)).collect();
    keys.dedup();
    let filter: Vec<String> = (0..random.below(3)).map(|_| match random.below(4) {
        0 => condition(random, 0),
        1 => format!("o.status {}LIKE '{}'", random.one_of(&["", "NOT "]), random.one_of(&["%n", "p%d", "_en%"])),
        2 => format!("o.small % {} = 1", random.one_of(&[2, 3])),
        _ => random.one_of(&["(o.urgent OR o.status = 'paid')", "extract(month FROM o.day) IN (2, 3)", "o.small + 1 < 150", "length(o.status) = 4", "(o.day > DATE '2024-05-01') = o.urgent"]).to_string(),
    }).collect();
    let aggregates = (0..1 + random.below(4)).map(|_| {
        let value = calculated(random, 2);
        let aggregate = match random.below(10) {
            0 => "count(*)".into(),
            1 => format!("count({value})"),
            2 => format!("min({})", random.one_of(&[&value, "o.moment", "date_trunc('day', o.placed)"])),
            3 => format!("max({})", random.one_of(&[&value, "o.placed", "extract(year FROM o.moment)"])),
            4 => format!("avg({value})"),
            5 => format!("count({})", random.one_of(&["o.moment", "extract(month FROM o.moment)", "extract(day FROM o.placed)", "extract(month FROM o.moment) + o.small"])),
            6 => format!("{}(DISTINCT {})", random.one_of(&["count", "sum"]), random.one_of(&["o.small % 10", "length(o.status)", "extract(month FROM o.day)"])),
            7 => format!("bool_and({})", random.one_of(&["o.status = 'paid'", "o.small < 150", "o.urgent"])),
            _ => format!("sum({value})"),
        };
        if random.below(4) == 0 { format!("{aggregate} FILTER (WHERE {})", random.one_of(&["o.urgent", "o.status LIKE '%n'", "o.small = 5", "o.status <> 'paid'"])) } else { aggregate }
    });
    let list = keys.iter().map(|key| key.to_string()).chain(aggregates).collect::<Vec<_>>().join(", ");
    let filter = if filter.is_empty() { String::new() } else { format!("WHERE {}", filter.join(" AND ")) };
    let groups = match (&keys[..], random.below(4)) {
        ([], _) => String::new(),
        (_, 0) => format!("GROUP BY ROLLUP ({}) HAVING count(*) > 10", keys.join(", ")),
        _ => format!("GROUP BY {}", keys.join(", ")),
    };
    format!("SELECT {list} FROM {orders} AS o {filter} {groups}")
}

#[test]
fn random_groups() {
    compare_groups(query_with_groups, 1, 0.25, &["UTC"]);
}

#[test]
fn random_calculations() {
    compare_groups(query_with_calculations, 2, 0.3, &["UTC", "Europe/Warsaw", "Asia/Kolkata"]);
}

/// A table that's grouped before it's joined. Its rows can have no match, one or several.
fn query_with_joins(random: &mut Random) -> String {
    let orders = random.one_of(&["{orders}", "{orders}", "{by_day}", "{recent}"]);
    let on = random.one_of(&["o.customer = c.id", "o.customer = c.id", "o.customer = c.id", "o.small = c.id % 300", "o.customer = c.id AND c.country = 'PL'", "o.customer = c.id AND o.urgent", "o.customer = c.id AND o.small < 50", "o.customer = c.id AND o.status LIKE '%n'", "o.customer = c.id AND o.small < c.id"]);
    let from = match random.below(8) {
        0..3 => format!("{orders} AS o JOIN {{customers}} AS c ON {on}"),
        3 => format!("{orders} AS o LEFT JOIN {{customers}} AS c ON {on}"),
        4 => format!("{{customers}} AS c LEFT JOIN {orders} AS o ON {on}"),
        5 => format!("{orders} AS o FULL JOIN {{customers}} AS c ON {on}"),
        6 => format!("{{customers}} AS c JOIN {orders} AS o ON {on} JOIN {{customers}} AS d ON d.id = c.id // 2"),
        _ => format!("{{customers}} AS d LEFT JOIN ({orders} AS o JOIN {{customers}} AS c ON {on}) ON d.id = o.customer"),
    };
    let mut keys: Vec<&str> = (0..random.below(3)).map(|_| random.one_of(&["c.country", "c.country", "o.status", "o.urgent", "c.id % 10", "date_trunc('month', c.since)", "c.id + o.customer", "upper(o.status) || c.country"])).collect();
    keys.dedup();
    let values = ["o.price", "o.small", "o.price * length(c.country)", "CASE WHEN c.country = 'PL' THEN o.price END", "CASE WHEN o.urgent THEN c.id ELSE o.number END", "o.small + c.id", "c.id", "5", "o.id - c.id", "o.price * (1 - o.small) * c.id", "o.large", "coalesce(o.small, 7)"];
    let aggregates = (0..1 + random.below(4)).map(|_| {
        let value = random.one_of(&values);
        match random.below(11) {
            0 | 1 => "count(*)".into(),
            2 => format!("count({value})"),
            3 => format!("min({value})"),
            4 => format!("max({value})"),
            5 => format!("avg({value})"),
            6 => format!("count(DISTINCT {})", random.one_of(&["c.country", "o.status", "o.customer", "c.id % 20"])),
            7 => format!("count({})", random.one_of(&["c.country", "o.id", "o.moment", "o.status || c.country"])),
            _ => format!("sum({value})"),
        }
    });
    let list = keys.iter().map(|key| key.to_string()).chain(aggregates).collect::<Vec<_>>().join(", ");
    let filter = match random.below(8) {
        0 => format!("WHERE {}", condition(random, 0)),
        1 => "WHERE c.country = 'DE'".into(),
        2 => "WHERE c.id < 20 AND o.small > 3".into(),
        3 => "WHERE o.status <> 'paid' OR c.country = 'DE'".into(),
        4 => "WHERE o.id IS NULL OR o.small = 7".into(),
        5 => format!("WHERE o.customer {}IN (SELECT id FROM {{customers}} WHERE country = 'PL')", random.one_of(&["", "NOT "])),
        _ => String::new(),
    };
    let groups = if keys.is_empty() { String::new() } else { format!("GROUP BY {}", keys.join(", ")) };
    format!("SELECT {list} FROM {from} {filter} {groups}")
}

#[test]
fn random_joins_with_groups() {
    compare_groups(query_with_joins, 3, 0.3, &["UTC"]);
}

/// The server makes the groups for at least this part of the queries.
fn compare_groups(query: fn(&mut Random) -> String, seed: u64, least: f64, zones: &[&str]) {
    let Some(data) = &*DATA else { return };
    let _turn = data.turn();
    let engines: Vec<_> = zones.iter().map(|zone| (data.engine_in(zone, 4, BTreeSet::new()), data.engine_in(zone, 4, BTreeSet::from([Optimization::GroupingThere])))).collect();
    let (mut random, mut found, mut made_there, mut impossible) = (Random(seed), 0, 0, 0);
    let count = number("QUERIES", 200) as usize;
    for number in 0..count {
        let (sql, (engine, always_rows)) = (query(&mut random), &engines[number % engines.len()]);
        // Some of them can't be calculated anywhere, for example because a product doesn't fit in a `SMALLINT`.
        if rows(engine, &data.in_files(&sql)).is_err() {
            impossible += 1;
            continue;
        }
        found += !data.compare(engine, &sql).is_empty() as usize;
        let is_there = engine.query(&data.on_server(&sql)).unwrap().record.iter().any(|note| note.text.contains("lets the table make its groups"));
        made_there += is_there as usize;
        if number % 10 == 0 {
            data.compare(always_rows, &sql);
        }
    }
    println!("found something in {found}, and the server made groups for {made_there} of {count} queries. {impossible} aren't possible");
    assert!(found > count / 2 && made_there as f64 > count as f64 * least && impossible < count / 10, "{found}, {made_there}");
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
    // This is about rows. For groups, there's another test.
    let (engine, seen) = (data.engine_without(4, BTreeSet::from([Optimization::GroupingThere])), Mutex::new(0));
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

/// Which groups the server makes itself.
#[test]
fn asks_for_groups() {
    let Some(server) = Postgres::start("ssl = off\nlog_statement = 'all'", |_| {}) else { return };
    let data = Data { server, runtime: Runtime::new().unwrap(), turn: Mutex::default() };
    data.ask("CREATE COLLATION any_case (provider = icu, locale = 'und-u-ks-level2', deterministic = false); CREATE TABLE t (id integer PRIMARY KEY, a integer, b integer, c text, loose text COLLATE any_case, f float8, big bigint, swing bigint, at timestamptz, filler text)");
    data.ask("INSERT INTO t SELECT n, n % 1000, n % 7, 'text ' || n % 50, chr(65 + n % 2 * 32), n / 4.0, n * 10000000000, CASE WHEN n <= 200000 THEN 9000000000000000000 ELSE -9000000000000000000 END, '2024-01-01 00:00+00'::timestamptz + n * interval '1 minute', repeat('x', 100) FROM generate_series(1, 400000) AS s(n); VACUUM ANALYZE t; CREATE VIEW v AS SELECT id, b FROM t WHERE b < 5");
    data.ask("CREATE TABLE totals (x bigint, k integer); INSERT INTO totals VALUES (9223372036854775807, 1), (9223372036854775807, 2), (-9223372036854775807, 2), (NULL, 3)");
    data.ask("CREATE TABLE odd (n numeric(10, 2), at timestamp, k integer); INSERT INTO odd VALUES (1.5, '2024-01-01', 1), ('NaN', '294276-12-31', 2), (2.5, 'infinity', 1)");
    let (engine, seen) = (data.engine(4), Mutex::new(0));
    let asked = |sql: &str| -> (Result<Rows, String>, Vec<String>) {
        *seen.lock().unwrap() = data.server.log().len();
        let rows = rows(&engine, &format!("ATTACH '{}' AS pg; {sql}", data.server.url("trusted")));
        let log = data.server.log()[*seen.lock().unwrap()..].to_string();
        (rows, log.lines().filter_map(|line| Some(line.split_once("execute <unnamed>: ")?.1)).filter(|sql| sql.contains("\"public\".") && !sql.starts_with("EXPLAIN")).map(String::from).collect())
    };
    let row = |values: &[&str]| values.iter().map(|value| (*value != "null").then(|| value.to_string())).collect::<Vec<_>>();
    let is_grouped = |sql: &[String]| !sql.is_empty() && sql.iter().all(|sql| sql.contains("GROUP BY") || sql.contains("count(") || sql.contains("sum(") || sql.contains("max("));

    let (rows, sql) = asked("SELECT count(*) FROM pg.t");
    assert_eq!(rows.unwrap(), [row(&["400000"])]);
    assert!(sql.len() > 3 && sql.iter().all(|sql| sql.starts_with("SELECT count(*) FROM \"public\".\"t\" WHERE ctid >=")), "{sql:?}");
    // Each partial result only once, whatever is made of it. A sum and a count are enough for an average.
    let (rows, sql) = asked("SELECT b, count(*), sum(a), avg(a), max(c), sum(a) * 2 FROM pg.t WHERE a >= 500 AND c <> 'text 7' GROUP BY b HAVING count(*) > 5 ORDER BY b LIMIT 1");
    assert_eq!(rows.unwrap().len(), 1);
    assert!(sql.len() > 3 && sql.iter().all(|sql| sql.contains("\"a\" >= $1") && sql.ends_with(" GROUP BY \"b\"") && sql.matches("sum(").count() == 1 && sql.matches("count(").count() == 2), "{sql:?}");
    // With an index, it's a single query.
    let (rows, sql) = asked("SELECT count(*), max(a) FROM pg.t WHERE id = 77777");
    assert_eq!((rows.unwrap(), sql.len()), (vec![row(&["1", "777"])], 1));
    assert!(is_grouped(&sql) && !sql[0].contains("ctid"), "{sql:?}");
    // Something else, but also groups.
    for (query, result) in [
        ("SELECT DISTINCT b FROM pg.t WHERE b < 1", "0"),
        ("SELECT count(DISTINCT a) FROM pg.t", "1000"),
        ("SELECT count(*) FROM (SELECT b, c FROM pg.t GROUP BY ROLLUP (b, c)) AS s", "358"),
        ("SELECT count(*) FROM pg.v", "285714"),
        // The partial sums don't fit in 64 bits here, but the total does.
        ("SELECT sum(swing) FROM pg.t", "0"),
        ("SELECT sum(big) FROM pg.t", "800002000000000000000"),
        ("SELECT count(*) FROM pg.t WHERE a = -5", "0"),
        // There's a group for each range, also if it has no rows.
        ("SELECT sum(-5) FROM pg.t WHERE a = -5", "null"),
        ("SELECT max(5) FROM pg.t WHERE a = -5", "null"),
        ("SELECT count(DISTINCT 5) FROM pg.t WHERE a = -5", "0"),
        ("SELECT sum(-5) FROM pg.t WHERE a = 5", "-2000"),
        // It would do something else with these conditions. So these columns are keys, and it's checked here.
        ("SELECT count(*) FROM pg.t WHERE loose = 'a'", "200000"),
        ("SELECT count(*) FROM pg.t WHERE c LIKE '%7'", "40000"),
        ("SELECT count(*) FROM pg.t WHERE a % 2 = 1", "200000"),
        // Only `a` is added up there, because that has more values than `b`.
        ("SELECT sum(a * (b + 1)) FROM pg.t", "799201004"),
        ("SELECT sum(CASE WHEN c = 'text 7' THEN a END) FROM pg.t", "3856000"),
        ("SELECT count(*) FILTER (WHERE b = 3) FROM pg.t", "57143"),
        ("SELECT max(upper(c)) FROM pg.t WHERE length(c) = 6", "TEXT 9"),
        // The sum of a group doesn't fit in 128 bits here, but the total is 0. So this runs again with all rows.
        ("SELECT sum(swing::DECIMAL(38, 0) * 10000000000000000) FROM pg.t", "0"),
        ("SELECT sum(a) FROM pg.t WHERE a = -5", "null"),
        ("SELECT sum(n) FROM (SELECT b, count(*) AS n FROM pg.t GROUP BY b) AS g JOIN (VALUES (1), (2)) AS k(b) ON g.b = k.b", "114286"),
    ] {
        let (rows, sql) = asked(query);
        if query.contains("sum(big)") {
            // The total doesn't fit in 64 bits, and that's an error, as it would be here.
            assert!(rows.is_err(), "{rows:?}");
        } else {
            assert_eq!(rows.unwrap_or_else(|error| panic!("{query}: {error}")), [row(&[result])], "{query}");
        }
        assert!(is_grouped(&sql[..1]), "{query}: {sql:?}");
        assert!(sql.iter().all(|sql| !["upper", "CASE", "+ 1", "* "].iter().any(|calculated| sql.contains(calculated))), "{query}: {sql:?}");
    }
    // A constant is a key as well, so there's no group at all.
    assert_eq!(asked("SELECT 5, sum(a) FROM pg.t WHERE a = -5 GROUP BY ALL").0, Ok(vec![]));
    let (_, sql) = asked("SELECT avg(a * (b + 1)), sum(a) FROM pg.t WHERE a >= 10");
    assert!(sql.iter().all(|sql| sql.starts_with("SELECT count(\"a\"), \"b\", sum(\"a\") FROM")), "{sql:?}");
    // Of a timestamp, only the part that's needed. In Warsaw, days start at 22:00 or 23:00 in UTC, and long ago at some minute.
    let (_, sql) = asked("SELECT date_trunc('month', at) AS m, count(*) FROM pg.t GROUP BY m");
    assert!(sql.iter().all(|sql| sql.starts_with("SELECT count(*), date_trunc('day', \"at\") FROM") && sql.ends_with("GROUP BY date_trunc('day', \"at\")")), "{sql:?}");
    let warsaw = data.engine_in("Europe/Warsaw", 4, BTreeSet::new());
    let months = crate::rows(&warsaw, &format!("ATTACH '{}' AS pg; SELECT date_trunc('month', at) AS m, count(*) FROM pg.t GROUP BY m ORDER BY m LIMIT 1", data.server.url("trusted"))).unwrap();
    assert_eq!(months, [row(&["2024-01-01 00:00:00+01", "44579"])]);
    assert!(data.server.log().contains("GROUP BY CASE WHEN \"at\" >= to_timestamp(-"));
    // In a join, its rows are replaced by groups that have the key of the join. If few of these keys are needed, the server gets to know that as well.
    data.ask("CREATE TABLE names (id integer PRIMARY KEY, name text, rate integer); INSERT INTO names SELECT n, 'name ' || n % 10, n % 3 FROM generate_series(0, 999) AS s(n); ANALYZE names");
    for (filter, keys, count) in [("", "\"a\" = ANY ($1)", 10), ("WHERE n.id < 20", "\"a\" = ANY ($1)", 10), ("WHERE n.id = 7 AND t.b < 3", "\"a\" = $", 1)] {
        let (rows, sql) = asked(&format!("SELECT n.name, count(*), sum(t.id * n.rate) FROM pg.t JOIN pg.names AS n ON t.a = n.id {filter} GROUP BY n.name"));
        assert_eq!(rows.unwrap().len(), count);
        let of_t: Vec<&String> = sql.iter().filter(|sql| sql.contains("\"t\"")).collect();
        assert!(!of_t.is_empty() && of_t.iter().all(|sql| sql.contains(keys) && sql.contains("sum(\"id\")") && sql.ends_with("GROUP BY \"a\"")), "{filter}: {of_t:?}");
    }
    // If a value of a row doesn't fit, or a total, that's an error in any case.
    for query in ["SELECT sum(big * 1000000) FROM pg.t", "SELECT sum(big * (b + 1)) FROM pg.t"] {
        let error = asked(query).0.expect_err(query);
        assert!(error.contains("out of range") || error.contains("doesn't fit"), "{query}: {error}");
    }
    // There would be too many groups, or the order of the rows makes a difference.
    for query in [
        "SELECT sum(f) FROM pg.t",
        "SELECT sum(id::BIGINT * (id + 1)) FROM pg.t",
        "SELECT sum(b::DOUBLE) FROM pg.t",
        "SELECT count(*) FROM pg.t WHERE id % 2 = 1",
        "SELECT f, count(*) FROM pg.t GROUP BY f LIMIT 1",
        "SELECT max(f) FROM pg.t",
        "SELECT count(*) FROM (SELECT id, count(*) FROM pg.t GROUP BY id) AS s",
        "SELECT median(a) FROM pg.t",
        "SELECT string_agg(c, ',') FROM pg.t WHERE id < 5",
    ] {
        let (rows, sql) = asked(query);
        rows.unwrap_or_else(|error| panic!("{query}: {error}"));
        assert!(!is_grouped(&sql), "{query}: {sql:?}");
    }

    // A total only has to fit at the end. If something is wrong here, it's also wrong there, and never a number that looks right.
    let of_totals = |sql: &str| asked(sql).0.map(|rows| rows.concat().concat_all());
    assert_eq!(of_totals("SELECT sum(x) FROM pg.totals WHERE k = 2"), Ok("0".into()));
    assert_eq!(of_totals("SELECT sum(x) FROM pg.totals WHERE k = 1"), Ok("9223372036854775807".into()));
    assert_eq!(of_totals("SELECT sum(x) FROM pg.totals WHERE k = 3"), Ok("null".into()));
    assert!(of_totals("SELECT sum(x) FROM pg.totals WHERE k = 1 OR k = 1").is_ok());
    data.ask("INSERT INTO totals VALUES (1, 1)");
    let error = of_totals("SELECT sum(x) FROM pg.totals WHERE k = 1").unwrap_err();
    assert!(error.contains("doesn't fit in 64 bits"), "{error}");
    for sql in ["SELECT sum(n) FROM pg.odd", "SELECT avg(n) FROM pg.odd", "SELECT max(n) FROM pg.odd", "SELECT n, count(*) FROM pg.odd GROUP BY n", "SELECT DISTINCT n FROM pg.odd", "SELECT min(at) FROM pg.odd WHERE k = 2", "SELECT count(DISTINCT at) FROM pg.odd"] {
        assert!(of_totals(sql).is_err(), "{sql}: {:?}", of_totals(sql));
    }
    assert_eq!(of_totals("SELECT max(at) FROM pg.odd WHERE k = 1"), Ok("infinity".into()));
}

trait Together {
    fn concat_all(self) -> String;
}

impl Together for Vec<Option<String>> {
    fn concat_all(self) -> String {
        self.into_iter().map(|value| value.unwrap_or("null".into())).collect::<Vec<_>>().join(" ")
    }
}
