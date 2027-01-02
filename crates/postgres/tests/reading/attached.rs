//! Queries of the engine over tables in PostgreSQL, which have to return the same as over Parquet files with the same rows.

use crate::common::Postgres;
use crate::data::{COLUMNS, DATA, Data, ORDERS, Random, Rows, condition, rows};
use extension::{Asked, Facts, SourceKind, Zone};
use postgres::Postgres as Source;
use random::number;
use runtime::Optimization;
use std::{collections::BTreeSet, fs, sync::Mutex, thread::available_parallelism};
use tokio::runtime::Runtime;

#[test]
fn same_as_files() {
    let Some(data) = &*DATA else { return };
    let mut empty = 0;
    for threads in [1, available_parallelism().unwrap().get().min(4)] {
        let engine = data.engine(threads);
        for sql in include_str!("attached.sql").split(";\n").map(str::trim).filter(|sql| !sql.is_empty()) {
            empty += data.compare(&engine, sql).is_empty() as usize;
        }
    }
    assert!(empty < 6, "{empty} results have no rows, so they say little");
    assert_eq!(data.connections(), 0, "all of them are closed");
    // The server writes that down if somebody just leaves. It does the same for the parallel workers of a query that's stopped, whoever does that.
    let is_normal = |line: &str| line.contains("starting up") || line.contains("parallel worker");
    assert_eq!(data.server.log().lines().filter(|line| line.contains("unexpected EOF") || line.contains("FATAL") && !is_normal(line)).collect::<Vec<_>>(), [""; 0]);
}

#[test]
fn errors() {
    let Some(data) = &*DATA else { return };
    let engine = data.engine(2);
    let error = |sql: &str| rows(&engine, &data.on_server(sql)).expect_err(sql);
    assert_eq!(error("SELECT * FROM {missing}"), "there's no table `public.missing` in PostgreSQL");
    assert_eq!(error("SELECT * FROM pg.a.b.c"), "`a.b.c` isn't a table in PostgreSQL. After the name of the database, there's a schema and a table");
    // One that only comes up while the rows are read.
    data.ask("CREATE VIEW broken AS SELECT id, 10 / (id - 250000) AS part FROM orders");
    for sql in ["SELECT sum(part) FROM {broken}", "SELECT part FROM {broken} WHERE id > 200000 ORDER BY part + 1 LIMIT 3"] {
        let error = error(sql);
        assert!(error.starts_with("public.broken: PostgreSQL says: division by zero (22012)"), "{sql}: {error}");
    }
    for (options, why) in [("CONNECTIONS 0", "from 1 to 64"), ("CONNECTIONS 'many'", "from 1 to 64"), ("CONNECTIONS 65", "from 1 to 64"), ("CONNECTIONS 2, REMEMBER 5", "true or false"), ("SPEED 5", "`speed`")] {
        let error = rows(&engine, &format!("ATTACH '{}' AS pg ({options}); SELECT 5", data.server.url("trusted"))).unwrap_err();
        assert!(error.contains(why), "{error}");
    }
    // Also after an error, nobody just leaves.
    assert_eq!(data.server.log().lines().filter(|line| line.contains("unexpected EOF")).collect::<Vec<_>>(), [""; 0]);
    let one = format!("ATTACH '{}' AS pg (CONNECTIONS 1); SELECT count(*) FROM pg.orders", data.server.url("trusted"));
    assert_eq!(rows(&engine, &one).unwrap(), [[Some(ORDERS.to_string())]]);
    assert_eq!(data.connections(), 0);
    // Nothing is wrong as long as nobody needs it.
    assert_eq!(rows(&engine, "ATTACH 'postgres://nobody@127.0.0.1:1/x' AS pg; SELECT 5").unwrap(), [[Some("5".to_string())]]);
}

/// Our lists only have one dimension. A column of PostgreSQL can be declared with several, but any array can have them.
#[test]
fn arrays_with_several_dimensions() {
    let Some(data) = &*DATA else { return };
    let engine = data.engine(4);
    data.ask("CREATE TABLE squares (id integer, declared integer[][], other integer[])");
    data.ask("INSERT INTO squares VALUES (1, '{{1,2},{3,4}}', '{1,2}'), (2, '{{5,6}}', '{{7,8}}'), (3, NULL, NULL)");
    for (sql, expected) in [
        ("SELECT id, declared FROM pg.squares ORDER BY id", Ok(vec![["1", "{{1,2},{3,4}}"], ["2", "{{5,6}}"], ["3", "NULL"]])),
        ("SELECT id, declared FROM pg.squares WHERE declared = '{{5,6}}'", Ok(vec![["2", "{{5,6}}"]])),
        ("SELECT id, other FROM pg.squares WHERE id = 1", Ok(vec![["1", "[1, 2]"]])),
        ("SELECT id, o FROM postgres_query('pg', 'SELECT id, other::text AS o FROM squares') WHERE id < 3 ORDER BY id", Ok(vec![["1", "{1,2}"], ["2", "{{7,8}}"]])),
        ("SELECT id, other FROM pg.squares", Err("the column `other` in PostgreSQL has an array with several dimensions")),
    ] {
        // In `on_server`, braces are about names.
        let found = rows(&engine, &format!("ATTACH '{}' AS pg; {sql}", data.server.url("trusted")));
        match expected {
            Ok(expected) => assert_eq!(found, Ok(expected.iter().map(|row| row.iter().map(|value| (*value != "NULL").then(|| value.to_string())).collect()).collect()), "{sql}"),
            Err(why) => assert!(found.as_ref().is_err_and(|error| error.contains(why)), "{sql}: {found:?}"),
        }
    }
    data.ask("DROP TABLE squares");
}

/// Queries that only the server understands, and what we do with their rows.
#[test]
fn whole_queries() {
    let Some(data) = &*DATA else { return };
    let engine = data.engine(4);
    let on_server = |sql: &str| rows(&engine, &data.on_server(sql)).map(|mut rows| { rows.sort(); rows });
    // The same as over the files.
    for (query, of_result, in_files) in [
        ("SELECT * FROM orders WHERE id % 1000 = 7;  ", "SELECT * FROM Q", "SELECT * FROM {orders} WHERE id % 1000 = 7"),
        ("SELECT id, note FROM orders -- all of them", "SELECT * FROM Q WHERE id BETWEEN 50 AND 60", "SELECT id, note FROM {orders} WHERE id BETWEEN 50 AND 60"),
        ("SELECT * FROM orders", "SELECT status, count(*), max(price), sum(small * 2) FROM Q WHERE small > 100 GROUP BY status", "SELECT status, count(*), max(price), sum(small * 2) FROM {orders} WHERE small > 100 GROUP BY status"),
        ("SELECT * FROM orders", "SELECT id, placed FROM Q ORDER BY placed DESC LIMIT 5", "SELECT id, placed FROM {orders} ORDER BY placed DESC LIMIT 5"),
        ("SELECT customer, sum(price)::numeric(12, 2) AS total FROM orders GROUP BY customer", "SELECT c.country, count(*), sum(q.total) FROM Q AS q JOIN {customers} AS c ON c.id = q.customer GROUP BY c.country", "SELECT c.country, count(DISTINCT o.customer), sum(o.price) FROM {orders} AS o JOIN {customers} AS c ON c.id = o.customer GROUP BY c.country"),
        ("WITH first AS (SELECT * FROM orders WHERE urgent) SELECT count(*) AS n FROM first", "SELECT n + 1 FROM Q", "SELECT count(*) + 1 FROM {orders} WHERE urgent"),
    ] {
        let sql = of_result.replace('Q', &format!("postgres_query('pg', '{}')", query.replace('\'', "''")));
        let mut expected = rows(&engine, &data.in_files(in_files)).unwrap();
        expected.sort();
        assert!(!expected.is_empty(), "{in_files}");
        assert_eq!(on_server(&sql), Ok(expected), "{sql}");
    }
    let row = |values: &[&str]| vec![values.iter().map(|value| (*value != "NULL").then(|| value.to_string())).collect::<Vec<_>>()];
    data.ask("CREATE VIEW averages AS SELECT avg(small) AS a, 1 / 3.0 AS b FROM orders WHERE id <= 10");
    for (sql, expected) in [
        ("SELECT * FROM postgres_query('pg', 'SELECT 1 AS a, 2 AS a, 3, 4')", row(&["1", "2", "3", "4"])),
        ("SELECT * FROM postgres_query('pg', 'SELECT ARRAY[1, NULL, 3] AS a, ARRAY[''x y''] AS b, jsonb_build_object(''k'', 1) AS j, interval ''26 hours'' AS i, NULL AS n, ''a''::\"char\" AS c, int4range(1, 5) AS r')", row(&["[1, NULL, 3]", "[x y]", "{\"k\": 1}", "26:00:00", "NULL", "a", "[1,5)"])),
        // An average has more digits than most columns.
        ("SELECT * FROM postgres_query('pg', 'SELECT avg(small) AS a, 1 / 3.0 AS b FROM orders WHERE id <= 10')", row(&["5.50000000000000000000", "0.33333333333333333333"])),
        ("SELECT * FROM pg.averages", row(&["5.50000000000000000000", "0.33333333333333333333"])),
        // It returns something new each time, so it may only run once.
        ("WITH q AS (SELECT * FROM postgres_query('pg', 'SELECT random() AS r FROM generate_series(1, 100)')) SELECT count(*) FROM q AS a JOIN q AS b ON a.r = b.r", row(&["100"])),
        ("SELECT count(*), max(r) < 1 FROM postgres_query('pg', 'SELECT random() AS r FROM generate_series(1, 100)') WHERE r >= 0", row(&["100", "true"])),
        ("SELECT (SELECT count(*) FROM {orders}) - n FROM postgres_query('pg', 'SELECT count(*) AS n FROM orders')", row(&["0"])),
    ] {
        assert_eq!(on_server(sql), Ok(expected), "{sql}");
    }
    let only_one = "Only a single query is possible";
    for (query, why) in [
        ("DELETE FROM orders", only_one),
        ("SHOW server_version", only_one),
        ("SELECT 1; SELECT 2", only_one),
        ("SELECT 1) AS q; DROP TABLE orders; --", only_one),
        ("WITH gone AS (DELETE FROM orders RETURNING id) SELECT * FROM gone", only_one),
        ("SELECT $1", "supplies 0 parameters"),
        ("SELECT * FROM missing", "\"missing\" does not exist"),
        ("SELECT 1 / (id - 5) FROM orders", "division by zero"),
        // A function could write something, and it's the transaction that doesn't allow that.
        ("SELECT lo_create(0)", "read-only transaction"),
        ("SELECT lo_create(0) FROM orders WHERE id = 5", "read-only transaction"),
        ("SELECT set_config(''transaction_read_only'', ''off'', true), lo_create(0)", "cannot set transaction read-write mode"),
    ] {
        let error = on_server(&format!("SELECT * FROM postgres_query('pg', '{query}')")).expect_err(query);
        assert!(error.starts_with("postgres_query: PostgreSQL says: ") && error.contains(why), "{query}: {error}");
    }
    data.ask("DROP VIEW averages");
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
    let data = Data { server, runtime: Runtime::new().unwrap() };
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
    let names = ["orders", "customers", "nothing", "recent", "by_day"].map(|name| vec!["public".to_string(), name.to_string()]);
    let source = Source::default().attach(&data.server.url("trusted"), &[]).unwrap();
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
    let (mut random, mut found) = (Random(1), 0);
    let engines = [1, 4].map(|threads| data.engine(threads));
    for _ in 0..number("QUERIES", 100) {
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
    let data = Data { server, runtime: Runtime::new().unwrap() };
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
