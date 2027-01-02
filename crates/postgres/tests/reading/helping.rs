//! What a server does itself for a query: groups, also before joins, and the first rows in some order. The results have to be the same as over files.

use crate::common::Postgres;
use crate::data::{COLUMNS, DATA, Data, Random, Rows, condition, rows};
use random::number;
use runtime::{Decision, Detail, Optimization};
use std::{collections::BTreeSet, sync::Mutex};
use tokio::runtime::Runtime;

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

/// The first rows in some order. Either the last key is different for all rows, or nothing else than the keys is in the result, because the same ones can come in any order.
fn query_with_first_rows(random: &mut Random) -> String {
    let orders = random.one_of(&["{orders}", "{orders}", "{orders}", "{by_day}", "{recent}"]);
    let columns = ["o.placed", "o.placed", "o.customer", "o.status", "o.moment", "o.number", "o.price", "o.large", "o.small", "o.urgent", "o.day", "o.ratio", "o.note", "o.odd", "o.odd", "o.due", "o.lasts"];
    let mut keys: Vec<&str> = (0..1 + random.below(2)).map(|_| random.one_of(&columns)).collect();
    keys.dedup();
    // Equal ones of these can look different, such as `1 month` and `30 days`, or 0 and -0.
    let is_unique = random.below(3) > 0 || keys.contains(&"o.odd") || keys.contains(&"o.lasts");
    keys.extend(is_unique.then_some("o.id"));
    let order: Vec<String> = keys.iter().map(|key| format!("{key}{}{}", random.one_of(&["", " DESC", " DESC"]), random.one_of(&["", "", " NULLS FIRST", " NULLS LAST"]))).collect();
    let filter = match random.below(5) {
        0 | 1 => String::new(),
        2 | 3 => format!("WHERE {}", condition(random, 0)),
        _ => format!("WHERE {} AND {}", condition(random, 0), condition(random, 1)),
    };
    let list = if is_unique { random.one_of(&["o.*", "o.id, o.note, o.price"]).to_string() } else { keys.join(", ") };
    let limit = format!("LIMIT {}{}", random.one_of(&[1, 10, 100, 1000, 20000]), random.one_of(&["", "", " OFFSET 5"]));
    format!("SELECT {list} FROM {orders} AS o {filter} ORDER BY {} {limit}", order.join(", "))
}

#[test]
fn random_first_rows() {
    compare_made(query_with_first_rows, 4, 0.4, &["UTC"], Optimization::SortingThere);
}

/// Who finds the first rows, and how.
#[test]
fn asks_for_first_rows() {
    let Some(server) = Postgres::start("ssl = off\nlog_statement = 'all'", |_| {}) else { return };
    let data = Data { server, runtime: Runtime::new().unwrap() };
    data.ask("CREATE TABLE t (id integer PRIMARY KEY, a integer, b integer, n integer, c text, filler text)");
    data.ask("INSERT INTO t SELECT i, i * 7919::int8 % 400009, i % 7, CASE WHEN i % 100000 > 5 THEN i END, 'text ' || i % 1000, repeat('x', 100) FROM generate_series(1, 400000) AS s(i); CREATE INDEX ON t (n); CREATE INDEX ON t (c); VACUUM ANALYZE t");
    let (engine, seen) = (data.engine(4), Mutex::new(0));
    let asked = |sql: &str| -> (Rows, Vec<String>) {
        *seen.lock().unwrap() = data.server.log().len();
        let rows = rows(&engine, &format!("ATTACH '{}' AS pg; {sql}", data.server.url("trusted"))).unwrap_or_else(|error| panic!("{sql}: {error}"));
        let log = data.server.log()[*seen.lock().unwrap()..].to_string();
        (rows, log.lines().filter_map(|line| Some(line.split_once("execute <unnamed>: ")?.1)).filter(|sql| sql.contains("\"public\".") && !sql.starts_with("EXPLAIN")).map(String::from).collect())
    };
    let first = |rows: &Rows| rows[0][0].clone().unwrap_or("null".into());
    // With an index, it's a single query, whatever else is needed of these rows.
    let (rows, sql) = asked("SELECT * FROM pg.t ORDER BY id DESC LIMIT 10");
    assert_eq!((first(&rows), rows.len(), sql.len()), ("400000".into(), 10, 1));
    assert!(sql[0].ends_with("FROM \"public\".\"t\" ORDER BY \"id\" DESC LIMIT 10"), "{sql:?}");
    // Going backwards, an index has nulls first. We want them last, so they'd only come in a second query.
    let (rows, sql) = asked("SELECT n, id FROM pg.t ORDER BY n DESC LIMIT 10 OFFSET 5");
    assert_eq!((first(&rows), rows.len(), sql.len()), ("399994".into(), 10, 1));
    assert!(sql[0].ends_with("WHERE \"n\" IS NOT NULL ORDER BY \"n\" DESC LIMIT 15"), "{sql:?}");
    let (rows, sql) = asked("SELECT n, id FROM pg.t WHERE n < 8 ORDER BY n DESC LIMIT 10");
    assert_eq!((first(&rows), rows.len()), ("7".into(), 2));
    assert!(sql.iter().all(|sql| sql.contains("LIMIT 10")), "{sql:?}");
    let (rows, sql) = asked("SELECT n, id FROM pg.t ORDER BY n NULLS FIRST, id LIMIT 30");
    assert_eq!((first(&rows), rows.iter().filter(|row| row[0].is_none()).count()), ("null".into(), 24));
    assert!(sql.len() == 2 && sql[0].contains("\"n\" IS NULL ORDER BY \"n\", \"id\" LIMIT 30") && sql[1].contains("\"n\" IS NOT NULL"), "{sql:?}");
    // Without one, each range returns its first rows, and several connections share that. The order of an index on texts is another one than ours here, so it can't be used.
    for order in ["a DESC", "b, a DESC", "c, id"] {
        let (rows, sql) = asked(&format!("SELECT * FROM pg.t ORDER BY {order} LIMIT 5"));
        assert_eq!(rows.len(), 5);
        assert!(sql.len() > 3 && sql.iter().all(|sql| sql.contains("WHERE ctid = ANY (ARRAY(SELECT ctid FROM") && sql.contains("ctid >=") && sql.contains(" ORDER BY ") && sql.ends_with("LIMIT 5))")), "{order}: {sql:?}");
    }
    // A `NaN` is the largest number there. We can't show it, so it's only an error if it's among the first rows.
    data.ask("CREATE TABLE odd (n numeric(10, 2)); INSERT INTO odd VALUES (2.5), ('NaN'), (NULL), (1.5)");
    assert_eq!(asked("SELECT n FROM pg.odd ORDER BY n LIMIT 2").0, [[Some("1.50".to_string())], [Some("2.50".to_string())]]);
    let largest = crate::data::rows(&engine, &format!("ATTACH '{}' AS pg; SELECT n FROM pg.odd ORDER BY n DESC LIMIT 1", data.server.url("trusted")));
    assert!(largest.is_err_and(|error| error.contains("NaN")));
    // Conditions have to be the same there, or some of the first rows could be missing.
    let (rows, sql) = asked("SELECT id FROM pg.t WHERE b = 3 ORDER BY id DESC LIMIT 2");
    assert_eq!((first(&rows), sql.len()), ("399997".into(), 1));
    assert!(sql[0].contains("WHERE \"b\" = $1 ORDER BY \"id\" DESC LIMIT 2"), "{sql:?}");
    for query in ["SELECT id FROM pg.t WHERE id % 1000 = 3 ORDER BY id DESC LIMIT 2", "SELECT id FROM pg.t ORDER BY id + b DESC LIMIT 2", "SELECT id FROM pg.t ORDER BY id LIMIT 200000"] {
        let (_, sql) = asked(query);
        assert!(!sql.is_empty() && sql.iter().all(|sql| !sql.contains("ORDER BY")), "{query}: {sql:?}");
    }
}

/// The server makes the groups for at least this part of the queries.
fn compare_groups(query: fn(&mut Random) -> String, seed: u64, least: f64, zones: &[&str]) {
    compare_made(query, seed, least, zones, Optimization::GroupingThere);
}

/// Compares random queries with files. For at least this part of them, the server does something itself.
fn compare_made(query: fn(&mut Random) -> String, seed: u64, least: f64, zones: &[&str], optimization: Optimization) {
    let Some(data) = &*DATA else { return };
    let engines: Vec<_> = zones.iter().map(|zone| (data.engine_in(zone, 4, BTreeSet::new()), data.engine_in(zone, 4, BTreeSet::from([optimization])))).collect();
    let (mut random, mut found, mut made_there, mut impossible) = (Random(seed), 0, 0, 0);
    let count = number("QUERIES", 100) as usize;
    for number in 0..count {
        let (sql, (engine, always_rows)) = (query(&mut random), &engines[number % engines.len()]);
        // Some of them can't be calculated, for example because a product doesn't fit in a `SMALLINT`. Not every way notices that, because `count` only needs a value if it could be null, and less is
        // known about that on the server.
        let is_too_large = |engine| rows(engine, &data.on_server(&sql)).is_err_and(|error| error.contains("doesn't fit in SMALLINT"));
        if rows(engine, &data.in_files(&sql)).is_err() || is_too_large(engine) || is_too_large(always_rows) {
            impossible += 1;
            continue;
        }
        found += !data.compare(engine, &sql).is_empty() as usize;
        let is_it = |detail: &Detail| matches!(detail, Detail::Planner(Decision::Changed { rule, .. }) if *rule == optimization.to_string());
        let is_there = engine.query(&data.on_server(&sql)).unwrap().record.iter().flat_map(|entry| &entry.details).any(is_it);
        made_there += is_there as usize;
        if number % 10 == 0 {
            data.compare(always_rows, &sql);
        }
    }
    println!("found something in {found}, and the server helped with {made_there} of {count} queries. {impossible} aren't possible");
    assert!(found > count / 2 && made_there as f64 > count as f64 * least && impossible < count / 10, "{found}, {made_there}");
}

/// Which groups the server makes itself.
#[test]
fn asks_for_groups() {
    let Some(server) = Postgres::start("ssl = off\nlog_statement = 'all'", |_| {}) else { return };
    let data = Data { server, runtime: Runtime::new().unwrap() };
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
    let months = crate::data::rows(&warsaw, &format!("ATTACH '{}' AS pg; SELECT date_trunc('month', at) AS m, count(*) FROM pg.t GROUP BY m ORDER BY m LIMIT 1", data.server.url("trusted"))).unwrap();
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
