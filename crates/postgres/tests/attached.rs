//! Queries of the engine over tables in PostgreSQL, which have to return the same as over Parquet files with the same rows.

mod common;

use common::{Postgres, ask, open, value};
use postgres::Postgres as Source;
use runtime::{Cancel, Engine, Options};
use std::{fs, sync::{LazyLock, Mutex, MutexGuard}, thread::available_parallelism};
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

    fn engine(&self, threads: usize) -> Engine {
        Engine::new(Options { threads, ..Options::default() }).with_source(Source)
    }

    /// Replaces names such as `{orders}`, and attaches the server.
    fn on_server(&self, sql: &str) -> String {
        format!("ATTACH '{}' AS pg; {}", self.server.url("trusted"), sql.replace('{', "pg.public.").replace('}', ""))
    }

    /// The same with files. A view and partitions are just orders there.
    fn in_files(&self, sql: &str) -> String {
        let recent = "(SELECT * FROM {orders} WHERE day > '2024-06-01') AS r";
        let sql = sql.replace("{recent} AS r", recent).replace("{recent}", recent).replace("{by_day}", "{orders}");
        sql.replace('{', &format!("'{}/", self.server.folder.display())).replace('}', ".parquet'")
    }

    /// The rows of a query, in any order.
    fn compare(&self, engine: &Engine, sql: &str) -> Rows {
        let [found, expected] = [self.on_server(sql), self.in_files(sql)].map(|sql_there| {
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

fn rows(engine: &Engine, sql: &str) -> Result<Rows, String> {
    let result = engine.query(sql).map_err(|error| error.to_string())?;
    Ok(result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect())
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
    for options in ["SPEED 5", "CONNECTIONS 0", "READ_ONLY false", "TYPE mysql", "5"] {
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
