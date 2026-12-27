//! `WITH RECURSIVE`, compared with DuckDB: series of numbers, walks through graphs with and without cycles, and random ones.

use crate::{common::*, subqueries::{compare_fixed, compare_without_each}};
use compiler::Error;
use runtime::{Cancel, Engine, MemoryColumn, MemoryTable, Options, Type};
use std::time::{Duration, Instant};

/// All of these are quick, unless they have no end.
fn run(engine: &Engine, sql: &str) -> runtime::Result<runtime::QueryResult> {
    query_in_time(engine, sql, 5)
}

/// Each of these tables is a graph: `id` leads to `k`, `m`, or `x`, which can also be a row that doesn't exist, or null.
#[test]
fn fixed() {
    compare_fixed("recursion", &[
        // Only calculations.
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 100) SELECT count(*), sum(n), max(n) FROM r",
        "WITH RECURSIVE r (n, f) AS (SELECT 1, 1::BIGINT UNION ALL SELECT n + 1, f * n FROM r WHERE n < 15) SELECT * FROM r",
        "WITH RECURSIVE r (d) AS (SELECT DATE '2024-02-27' UNION ALL SELECT (d + INTERVAL '1' DAY)::DATE FROM r WHERE d < DATE '2024-03-02') SELECT * FROM r",
        "WITH RECURSIVE r (n, s) AS (SELECT 0, '' UNION ALL SELECT n + 1, s || n || ',' FROM r WHERE n < 30) SELECT s FROM r",
        "WITH RECURSIVE r (a, b) AS (SELECT 0::BIGINT, 1::BIGINT UNION ALL SELECT b, a + b FROM r WHERE b < 1000000) SELECT a FROM r",
        "WITH RECURSIVE r (x) AS (SELECT x FROM a UNION SELECT x // 2 FROM r) SELECT x FROM r",
        // Walks: until there's no next row, for some steps, or until nothing is new.
        "WITH RECURSIVE r AS (SELECT id, x, 0 AS level FROM a WHERE id < 3 UNION ALL SELECT a.id, a.x, level + 1 FROM a JOIN r ON a.id = r.x WHERE level < 10) SELECT * FROM r",
        "WITH RECURSIVE r (n) AS (SELECT k FROM a UNION SELECT b.x FROM b JOIN r ON b.id = r.n) SELECT n FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT k, 0 FROM a WHERE id < 5 UNION ALL SELECT b.m::INTEGER, level + 1 FROM r, b WHERE b.k = r.n AND b.id < 20 AND level < 3) SELECT level, n, count(*) FROM r GROUP BY level, n",
        "WITH RECURSIVE r (n, path) AS (SELECT id, id::VARCHAR FROM a WHERE k = 1 UNION ALL SELECT a.id, path || '/' || a.id FROM r JOIN a ON a.x = r.n AND a.id > r.n) SELECT * FROM r",
        // Without any rows at the start, and after the first round.
        "WITH RECURSIVE r (n) AS (SELECT k FROM a WHERE k > 100 UNION ALL SELECT n + 1 FROM r) SELECT count(*), sum(n) FROM r",
        "WITH RECURSIVE r (n) AS (SELECT k FROM a UNION ALL SELECT n + 1 FROM r WHERE n > 100) SELECT n FROM r",
        "WITH RECURSIVE r (n) AS (SELECT k FROM a UNION SELECT n FROM r) SELECT n FROM r",
        // Null, and what's the same for `UNION`.
        "WITH RECURSIVE r (n, s) AS (SELECT k, s FROM a UNION SELECT b.k, b.s FROM r JOIN b ON b.m = r.n) SELECT n, s FROM r",
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT NULL FROM r WHERE n = 1) SELECT * FROM r",
        // The name twice, in brackets, and in another subquery.
        "WITH RECURSIVE r (n, level) AS (SELECT DISTINCT k, 0 FROM a UNION ALL SELECT p.n + 1, p.level + 1 FROM r AS p JOIN r AS q ON p.n = q.n + 1 WHERE p.level < 4) SELECT * FROM r",
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM (SELECT n FROM r WHERE n < 10) AS t) SELECT * FROM r",
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL (WITH t AS (SELECT n * 2 AS n FROM r) SELECT p.n FROM t AS p JOIN t AS q ON p.n = q.n WHERE p.n < 100)) SELECT * FROM r",
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL (SELECT n * 2 FROM r WHERE n < 50 UNION ALL SELECT n * 3 FROM r WHERE n < 50)) SELECT * FROM r",
        // Several in the first part.
        "WITH RECURSIVE r (n) AS (SELECT k FROM a UNION ALL SELECT m::INTEGER FROM b UNION ALL SELECT n + 5 FROM r WHERE n < 20) SELECT * FROM r",
        "WITH RECURSIVE r (n) AS (SELECT k FROM a UNION SELECT m::INTEGER FROM b UNION SELECT n + 5 FROM r WHERE n < 20) SELECT * FROM r",
        // A round that isn't only a join.
        "WITH RECURSIVE r (n, level) AS (SELECT k, 0 FROM a UNION ALL SELECT DISTINCT b.m::INTEGER, level + 1 FROM r JOIN b ON b.k = r.n WHERE level < 5) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT k, 0 FROM a UNION ALL SELECT b.m::INTEGER, level + 1 FROM r JOIN b ON b.k = r.n WHERE level < 5 GROUP BY b.m, level) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT id, 0 FROM a UNION ALL (SELECT n + 1, level + 1 FROM r WHERE level < 5 ORDER BY n DESC LIMIT 3)) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT id, 0 FROM a UNION ALL SELECT row_number() OVER (ORDER BY n DESC)::INTEGER, level + 1 FROM r WHERE level < 3) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT id, 0 FROM a UNION ALL SELECT n, level + 1 FROM r WHERE level < 5 QUALIFY row_number() OVER (ORDER BY n) <= 4) SELECT * FROM r",
        // Tables that stay the same in all rounds, also with groups and on the other side of an outer join.
        "WITH RECURSIVE r (n, level) AS (SELECT k, 0 FROM a UNION ALL SELECT t.n::INTEGER, level + 1 FROM r JOIN (SELECT k, count(*) AS n FROM b GROUP BY k) AS t ON t.k = r.n WHERE level < 5) SELECT * FROM r",
        "WITH RECURSIVE t AS (SELECT k, max(x) AS x FROM b GROUP BY k), r (n, level) AS (SELECT x, 0 FROM t UNION ALL SELECT t.x, level + 1 FROM r JOIN t ON t.k = r.n WHERE level < 5) SELECT r.*, t.x FROM r LEFT JOIN t ON r.n = t.k",
        "WITH RECURSIVE r (n, level) AS (SELECT k, 0 FROM a UNION ALL SELECT b.x, level + 1 FROM r LEFT JOIN b ON b.id = r.n WHERE level < 3) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT k, 0 FROM a UNION ALL SELECT r.n, level + 1 FROM b RIGHT JOIN r ON b.id = r.n WHERE level < 3) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT id, 0 FROM a UNION ALL SELECT n + 1, level + 1 FROM r SEMI JOIN b ON b.id = r.n WHERE level < 5) SELECT * FROM r",
        // Subqueries in expressions.
        "WITH RECURSIVE r (n) AS (SELECT min(id) FROM a UNION ALL SELECT n + 1 FROM r WHERE n < (SELECT max(id) FROM a)) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT id, 0 FROM a UNION ALL SELECT n + 1, level + 1 FROM r WHERE level < 5 AND EXISTS (SELECT * FROM b WHERE b.id = r.n AND b.x > r.level)) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT id, 0 FROM a UNION ALL SELECT (SELECT max(b.x) FROM b WHERE b.k = r.n), level + 1 FROM r WHERE level < 3) SELECT * FROM r",
        "WITH RECURSIVE r (n, level) AS (SELECT id, 0 FROM a UNION ALL SELECT n + 1, level + 1 FROM r WHERE level < 3 AND n NOT IN (SELECT k FROM b WHERE k IS NOT NULL AND b.x > r.level)) SELECT * FROM r",
        // Only a part of the columns is needed in the end.
        "WITH RECURSIVE r (n, level, s, unused) AS (SELECT k, 0, s, day FROM a UNION ALL SELECT b.m::INTEGER, level + 1, r.s, b.day FROM r JOIN b ON b.id = r.n WHERE level < 5) SELECT s FROM r",
        "WITH RECURSIVE r (n, a, b, c) AS (SELECT id, k, m::INTEGER, x FROM a UNION ALL SELECT n + 1, b, c, 7 FROM r WHERE n < 20) SELECT a FROM r",
        "WITH RECURSIVE r (n, a) AS (SELECT id, k FROM a UNION ALL SELECT n + 1, a FROM r WHERE n < 20) SELECT count(*) FROM r",
        // More digits, and a type that's only known in the second part.
        "WITH RECURSIVE r (n) AS (SELECT 1.5::DECIMAL(9, 1) UNION ALL SELECT (n + 1)::DECIMAL(9, 1) FROM r WHERE n < 12) SELECT * FROM r",
    ]);
}

/// What the query around a recursion does with it.
#[test]
fn used_by_others() {
    let r = "WITH RECURSIVE r (n, level) AS (SELECT k, 0 FROM a UNION ALL SELECT b.x, level + 1 FROM r JOIN b ON b.id = r.n WHERE level < 5)";
    let queries = [
        "SELECT level, count(*), sum(n) FROM r GROUP BY level",
        "SELECT * FROM r WHERE n > 5 AND level = 2",
        "SELECT * FROM r ORDER BY n, level LIMIT 7",
        "SELECT p.level, count(*) FROM r AS p JOIN r AS q ON p.n = q.n AND p.level < q.level GROUP BY p.level",
        "SELECT * FROM r WHERE n = (SELECT max(n) FROM r)",
        "SELECT * FROM r WHERE n > (SELECT avg(x) FROM c) AND level < (SELECT max(level) FROM r)",
        "SELECT id FROM c WHERE k IN (SELECT n FROM r)",
        "SELECT id FROM c WHERE NOT EXISTS (SELECT * FROM r WHERE r.n = c.k AND r.level > c.m)",
        "SELECT id, (SELECT count(*) FROM r WHERE r.n = c.k) FROM c",
        "SELECT c.id, r.level FROM c LEFT JOIN r ON r.n = c.k",
        "SELECT n FROM r EXCEPT SELECT k FROM c",
        "SELECT n FROM r INTERSECT ALL SELECT n + 1 FROM r WHERE level > 0",
        "SELECT n, level FROM r UNION ALL SELECT k, 100 FROM c",
        "SELECT DISTINCT n FROM r",
        "SELECT * FROM r QUALIFY row_number() OVER (PARTITION BY level ORDER BY n) = 1",
    ];
    let queries: Vec<String> = queries.iter().map(|query| format!("{r} {query}")).collect();
    compare_fixed("around-recursion", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
    compare_fixed("several-recursions", &[
        // One after the other, and within each other.
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5), t (n, m) AS (SELECT n, 0 FROM r UNION ALL SELECT n * 2, m + 1 FROM t WHERE m < 3) SELECT * FROM t",
        "WITH RECURSIVE t (n) AS ((WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT n * 10 FROM r) UNION ALL SELECT n + 1 FROM t WHERE n % 10 < 3) SELECT * FROM t",
        "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL (WITH RECURSIVE r (m) AS (SELECT 1 UNION ALL SELECT m + 1 FROM r WHERE m < 3) SELECT n * 10 + m FROM t, r WHERE n < 100)) SELECT * FROM t",
        "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL (WITH RECURSIVE r (m) AS (SELECT n * 10 FROM t WHERE n < 100 UNION ALL SELECT m + 1 FROM r WHERE m % 10 < 3) SELECT m FROM r WHERE m % 10 > 0)) SELECT * FROM t",
        "WITH RECURSIVE t (n) AS (SELECT 1 UNION (WITH RECURSIVE r (m) AS (SELECT n * 10 FROM t WHERE n < 100 UNION SELECT m // 2 FROM r) SELECT m FROM r)) SELECT * FROM t",
        // The inner one needs the last round of both.
        "WITH RECURSIVE t (n) AS (SELECT 1 UNION ALL (WITH RECURSIVE r (m) AS (SELECT 1 UNION ALL SELECT r.m + t.n FROM r, t WHERE r.m < 10) SELECT m * 10 FROM r WHERE m > 9 AND m < 40)) SELECT * FROM t",
        "WITH RECURSIVE t (n, level) AS (SELECT k, 0 FROM a UNION ALL (WITH RECURSIVE r (m, i) AS (SELECT 1, 0 UNION SELECT (r.m + t.n) % 7, t.level FROM r, t) SELECT DISTINCT m, level + 1 FROM r JOIN t ON r.i = t.level WHERE level < 3)) SELECT level, n, count(*) FROM t GROUP BY level, n",
        // Its rounds have a result that's used twice. After the constant, everything starts again.
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL (WITH t AS (SELECT DISTINCT n * 2 AS n FROM r) SELECT p.n FROM t AS p JOIN t AS q ON p.n = q.n WHERE p.n < 100)) SELECT n FROM r WHERE n > (SELECT max(n) FROM (SELECT n FROM r LIMIT 3) AS t)",
        "WITH RECURSIVE r (n, x) AS (SELECT 1, 0 UNION ALL (WITH t AS (SELECT n, max(x) OVER () AS x FROM r) SELECT p.n + 1, q.x + 1 FROM t AS p JOIN t AS q USING (n) WHERE p.n < 20)) SELECT n, x FROM r WHERE EXISTS (SELECT * FROM r WHERE n = 4) AND n > (SELECT max(n) FROM (SELECT n FROM r LIMIT 5) AS t)",
        // The first rows are different, and others that are the same come later.
        "WITH RECURSIVE r (n) AS (SELECT DISTINCT k FROM a WHERE k IS NOT NULL UNION ALL SELECT n - 1 FROM r WHERE n > 0) SELECT DISTINCT n FROM r",
        "WITH RECURSIVE r (n) AS (SELECT max(k) FROM a UNION ALL SELECT n // 2 FROM r WHERE n > 0) SELECT c.id, d.n FROM c LEFT JOIN (SELECT DISTINCT n FROM r) AS d ON d.n = c.k",
        "WITH RECURSIVE r (n) AS (SELECT 0 UNION ALL SELECT n FROM r JOIN a ON a.id = 5 AND n < 0) SELECT c.id, r.n FROM c LEFT JOIN r ON r.n = c.k",
        // A first part that needs a value from another one, which is also used elsewhere.
        "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5), t (n) AS (SELECT max(n) FROM r UNION ALL SELECT n + 1 FROM t WHERE n < 3 * (SELECT max(n) FROM r)) SELECT t.n, r.n FROM t LEFT JOIN r ON r.n = t.n - 5 WHERE t.n > (SELECT min(n) FROM r)",
        "WITH RECURSIVE r (n) AS (SELECT (SELECT min(id) FROM a) UNION ALL SELECT n + 1 FROM r WHERE n < (SELECT max(k) FROM a)) SELECT n, (SELECT count(*) FROM r), (SELECT max(x) FROM b) FROM r WHERE n >= (SELECT min(n) FROM r)",
    ]);
}

/// A recursion that uses names of the query around it runs for all of their values at once.
#[test]
fn that_depend_on_others() {
    compare_fixed("correlated-recursion", &[
        "SELECT id, (WITH RECURSIVE r (n) AS (SELECT a.k UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT count(*) FROM r) FROM a",
        "SELECT id, (WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < a.k) SELECT sum(n) FROM r) FROM a",
        "SELECT id, (WITH RECURSIVE r (n, level) AS (SELECT a.k, 0 UNION ALL SELECT b.x, level + 1 FROM r JOIN b ON b.id = r.n WHERE level < 5) SELECT max(level) FROM r) FROM a",
        "SELECT id, (WITH RECURSIVE r (n) AS (SELECT a.k UNION SELECT b.x FROM r JOIN b ON b.id = r.n) SELECT count(*) FROM r) FROM a",
        "SELECT id, (WITH RECURSIVE r (n) AS (SELECT a.k UNION SELECT b.x + a.x // 7 FROM r JOIN b ON b.id = r.n WHERE b.k < 7) SELECT count(*) FROM r) FROM a",
        "SELECT id FROM a WHERE EXISTS (WITH RECURSIVE r (n) AS (SELECT a.k UNION SELECT b.x FROM r JOIN b ON b.id = r.n) SELECT * FROM r WHERE n = 3)",
        "SELECT id FROM a WHERE 3 IN (WITH RECURSIVE r (n) AS (SELECT a.k UNION SELECT b.x FROM r JOIN b ON b.id = r.n) SELECT n FROM r)",
        "SELECT a.id, t.n FROM a, LATERAL (WITH RECURSIVE r (n) AS (SELECT a.k UNION ALL SELECT n + 1 FROM r WHERE n < 5) SELECT n FROM r) AS t",
        // The last round is within another subquery.
        "SELECT id, (WITH RECURSIVE r (n) AS (SELECT a.k UNION ALL SELECT n + 1 FROM (SELECT DISTINCT n FROM r) AS t WHERE n < 5) SELECT count(*) FROM r) FROM a",
        "SELECT id, (WITH RECURSIVE r (n) AS (SELECT a.k UNION ALL SELECT p.n + 1 FROM r AS p JOIN r AS q ON p.n = q.n WHERE p.n < 5) SELECT count(*) FROM r) FROM a",
    ]);
}

/// A random recursion over these tables, and a query around it. Whatever it does, there's an end, and not too many rows.
fn random_query(random: &mut Random, tables: &[&str]) -> String {
    let mut table = || *random.pick(tables);
    let (first, second, third, outer) = (table(), table(), table(), table());
    let is_all = random.below(2) == 0;
    // All of them have to be the same type in both parts.
    let numbers = ["k", "m::INTEGER", "x", "id"];
    let mut number = |of: &str| format!("{of}.{}", random.pick(&numbers));
    let (start, other, next) = (number("f"), number("f"), number("t"));
    let (linked, value) = (number("u"), number("t"));
    // With `UNION`, it may only end because nothing new comes. Then there can't be a counter or anything that grows.
    let is_counted = is_all || random.below(3) == 0;
    let levels = 1 + random.below(4);
    let filter = match random.below(4) {
        0 => format!(" WHERE f.x {} {}", random.pick(&["<", ">", "="]), random.below(20)),
        1 => format!(" WHERE f.id < {}", random.below(6)),
        _ => String::new(),
    };
    // Each row has one match at most, or a few.
    let on = match random.below(4) {
        0 if levels < 3 => format!("t.{} = r.n AND t.id < 20", random.pick(&["k", "m"])),
        0 | 1 => "t.id = r.n + 1".into(),
        _ => "t.id = r.n".into(),
    };
    let from = match random.below(12) {
        0 => format!("{second} AS t JOIN r ON {on}"),
        1 => format!("r, {second} AS t"),
        2 => format!("r LEFT JOIN {second} AS t ON {on}"),
        3 => format!("r JOIN {second} AS t ON {on} JOIN {third} AS u ON u.id = {next}"),
        4 => format!("r JOIN {second} AS t ON {on} LEFT JOIN {third} AS u ON u.id = t.k AND u.x > r.v"),
        5 => format!("(SELECT * FROM r WHERE v < 12) AS r JOIN {second} AS t ON {on}"),
        6 => format!("r JOIN (SELECT id, k, m, max(x) AS x FROM {second} GROUP BY id, k, m) AS t ON {on}"),
        7 => format!("(SELECT DISTINCT n, v, l, s FROM r) AS r JOIN {second} AS t ON {on}"),
        8 if levels < 3 => format!("r JOIN r AS q ON r.n = q.v JOIN {second} AS t ON {on}"),
        9 => format!("r JOIN (SELECT id, k, m, x, s FROM {second} UNION ALL SELECT id + 100, k, m, x, 'other' FROM {third}) AS t ON {on}"),
        _ => format!("r JOIN {second} AS t ON {on}"),
    };
    let mut conditions = vec![];
    if from.starts_with("r, ") {
        conditions.push(on.clone());
    }
    if is_counted {
        conditions.push(format!("r.l < {levels}"));
    }
    conditions.push(match random.below(10) {
        0 => format!("EXISTS (SELECT * FROM {third} AS e WHERE e.k = r.n)"),
        1 => format!("r.n NOT IN (SELECT id FROM {third} WHERE id > 5)"),
        2 => format!("t.x > (SELECT avg(x) FROM {third})"),
        3 => format!("r.v <= (SELECT max(e.id) FROM {third} AS e WHERE e.k = t.k)"),
        4 => format!("(t.s <> 'x' OR {value} > 3)"),
        5 => "t.k IS NOT NULL".into(),
        _ => "true".into(),
    });
    let next = if from.contains(" AS u ") && random.below(2) == 0 { linked } else { next };
    let text = match random.below(3) {
        0 if is_counted => "r.s || 'x'",
        1 if !from.contains("GROUP BY") => "t.s",
        _ => "r.s",
    };
    let counter = if is_counted { "r.l + 1" } else { "0" };
    let distinct = if random.below(6) == 0 { "DISTINCT " } else { "" };
    let step = format!("SELECT {distinct}{next}, {}, {counter}, {text} FROM {from} WHERE {}", if random.below(3) == 0 { "r.n" } else { "r.v" }, conditions.join(" AND "));
    let r = format!("WITH RECURSIVE r (n, v, l, s) AS (SELECT {start}, {other}, 0, f.s FROM {first} AS f{filter} UNION {}{step})", if is_all { "ALL " } else { "" });
    let limit = 1 + random.below(40);
    let around = match random.below(18) {
        // How many rows there are with a limit doesn't depend on which ones these are.
        14 => format!("SELECT count(*) FROM (SELECT o.id FROM {outer} AS o JOIN r ON r.n = o.k WHERE r.v > 2 LIMIT {limit}) AS q"),
        15 => format!("SELECT count(*), count(n) FROM (SELECT o.id, r.n FROM {outer} AS o LEFT JOIN (SELECT DISTINCT n FROM r) AS r ON r.n = o.id LIMIT 1000) AS q"),
        16 => format!("SELECT count(*) FROM (SELECT id FROM {outer} AS o WHERE NOT EXISTS (SELECT * FROM r WHERE r.n = o.k) LIMIT {limit}) AS q"),
        17 => format!("SELECT count(*) FROM (SELECT DISTINCT n, l FROM r WHERE v <> 3 LIMIT {limit}) AS q"),
        0 => "SELECT count(*), sum(n), max(s) FROM r".into(),
        1 => "SELECT l, count(*), min(v) FROM r GROUP BY l".into(),
        2 => format!("SELECT o.id, r.n, r.l FROM {outer} AS o JOIN r ON r.v = o.id"),
        3 => format!("SELECT o.id, r.s FROM {outer} AS o LEFT JOIN r ON r.n = o.id AND r.l > 0"),
        4 => format!("SELECT id FROM {outer} WHERE k IN (SELECT n FROM r)"),
        5 => format!("SELECT id, (SELECT count(*) FROM r WHERE r.n = o.k) FROM {outer} AS o"),
        6 => "SELECT n, v FROM r WHERE v = (SELECT max(v) FROM r)".into(),
        7 => "SELECT DISTINCT n, s FROM r WHERE l > 0".into(),
        8 => "SELECT n, l FROM r WHERE v > 3 AND l <= 1".into(),
        9 => "SELECT p.n, count(*) FROM r AS p JOIN r AS q ON p.n = q.v GROUP BY p.n".into(),
        10 => "SELECT n, v, l, s FROM r ORDER BY n, v, l, s LIMIT 9".into(),
        11 => format!("SELECT n FROM r UNION SELECT k FROM {outer}"),
        _ => "SELECT * FROM r".into(),
    };
    format!("{r} {around}")
}

#[test]
fn random() {
    compare_without_each("recursion", random_query);
}

/// Without an end, only so many rounds may run as the query around needs.
#[test]
fn without_an_end() {
    let numbers = "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)";
    let tree = "WITH RECURSIVE r (n, level) AS (SELECT 1, 0 UNION ALL SELECT x, level + 1 FROM r JOIN edges ON id = n)";
    let mut engine = engine();
    let ids: Vec<i64> = (0..100).collect();
    // A single cycle over all of them.
    let next: Vec<i64> = ids.iter().map(|id| (id + 1) % 100).collect();
    engine.add("edges", MemoryTable::new(vec![("id".into(), MemoryColumn::typed(Type::Int32, &ids)), ("x".into(), MemoryColumn::typed(Type::Int32, &next))]));
    // In the order in which they come.
    let numbers_of = |sql: &str| -> Vec<Vec<i64>> {
        let result = run(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        cells(&result).into_iter().map(|row| row.into_iter().map(|cell| cell.unwrap().number()).collect()).collect()
    };
    let first = |sql: &str| numbers_of(sql).into_iter().map(|row| row[0]).collect::<Vec<i64>>();
    assert_eq!(first(&format!("{numbers} SELECT * FROM r LIMIT 5")), [1, 2, 3, 4, 5]);
    assert_eq!(first(&format!("{numbers} SELECT * FROM r LIMIT 3 OFFSET 100")), [101, 102, 103]);
    assert_eq!(first(&format!("{numbers} SELECT * FROM r LIMIT 0")), Vec::<i64>::new());
    assert_eq!(first(&format!("{numbers} SELECT * FROM r WHERE n % 7 = 0 LIMIT 3")), [7, 14, 21]);
    assert_eq!(first(&format!("{numbers} SELECT sum(n) FROM (SELECT * FROM r LIMIT 10) AS t")), [55]);
    assert_eq!(first(&format!("{numbers} SELECT n * id FROM r JOIN edges ON n = id AND id > 90 LIMIT 1")), [91 * 91]);
    assert_eq!(first(&format!("{numbers} SELECT count(*) FROM edges WHERE EXISTS (SELECT * FROM r WHERE n = 50)")), [100]);
    assert_eq!(first(&format!("{numbers} SELECT count(*) FROM (SELECT DISTINCT n % 3 FROM r LIMIT 3) AS t")), [3]);
    assert_eq!(first(&format!("{numbers} SELECT * FROM (SELECT x FROM edges WHERE id < 2 UNION ALL SELECT n FROM r) AS t LIMIT 5")), [1, 2, 1, 2, 3]);
    assert_eq!(first(&format!("{numbers} SELECT * FROM (SELECT n FROM r UNION ALL SELECT x + 1000 FROM edges) AS t LIMIT 5")), [1, 2, 3, 4, 5]);
    // The same one several times, with and without a limit of its own.
    assert_eq!(first(&format!("{numbers} SELECT p.n FROM (SELECT n FROM r LIMIT 5) AS p JOIN (SELECT n FROM r WHERE n > 3 LIMIT 5) AS q ON p.n = q.n ORDER BY 1")), [4, 5]);
    assert_eq!(first(&format!("{numbers} SELECT n FROM r WHERE n > (SELECT max(n) FROM (SELECT n FROM r LIMIT 9) AS t) LIMIT 2")), [10, 11]);
    assert_eq!(numbers_of(&format!("{tree} SELECT n, level FROM r WHERE n = 5 LIMIT 2")), [[5, 4], [5, 104]]);
    // With `UNION`, the same row doesn't come again.
    assert_eq!(first("WITH RECURSIVE r (n) AS (SELECT 1 UNION SELECT x FROM r JOIN edges ON id = n) SELECT count(*) FROM r"), [100]);
}

/// Some rows aren't in the result anymore once there are more rounds, so these queries need all of them. The others can stop.
#[test]
fn limits_that_need_all_rounds() {
    let numbers = "WITH RECURSIVE r (n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM r WHERE n < 99)";
    let mut engine = engine();
    let ids: Vec<i64> = (0..100).collect();
    engine.add("ids", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&ids))]));
    let first = |sql: &str| {
        let result = run(&engine, &format!("{numbers} {sql}")).unwrap_or_else(|error| panic!("{sql}: {error}"));
        cells(&result)[0][0].as_ref().unwrap().number()
    };
    // All of them have a match in the end.
    assert_eq!(first("SELECT count(n) FROM (SELECT id, n FROM ids LEFT JOIN r ON n = id LIMIT 100) AS t"), 100);
    assert_eq!(first("SELECT count(n) FROM (SELECT id, n FROM r RIGHT JOIN ids ON n = id LIMIT 100) AS t"), 100);
    assert_eq!(first("SELECT count(n) FROM (SELECT id, n FROM ids FULL JOIN r ON n = id LIMIT 100) AS t"), 100);
    assert_eq!(first("SELECT count(*) FROM (SELECT id FROM ids WHERE NOT EXISTS (SELECT * FROM r WHERE n = id) LIMIT 5) AS t"), 0);
    assert_eq!(first("SELECT count(*) FROM (SELECT id FROM ids WHERE id NOT IN (SELECT n FROM r) LIMIT 5) AS t"), 0);
    assert_eq!(first("SELECT count(*) FROM (SELECT id, EXISTS (SELECT * FROM r WHERE n = id) AS is_there FROM ids LIMIT 100) AS t WHERE is_there"), 100);
    assert_eq!(first("SELECT sum(c) FROM (SELECT (SELECT count(*) FROM r WHERE n = id) AS c FROM ids LIMIT 100) AS t"), 100);
    // Groups, the best rows, and window functions.
    assert_eq!(first("SELECT sum(c) FROM (SELECT n % 3 AS k, count(*) AS c FROM r GROUP BY k LIMIT 3) AS t"), 100);
    assert_eq!(first("SELECT max(n) FROM (SELECT n FROM r ORDER BY n DESC LIMIT 1) AS t"), 99);
    assert_eq!(first("SELECT max(c) FROM (SELECT count(*) OVER () AS c FROM r LIMIT 3) AS t"), 100);
    assert_eq!(first("SELECT count(*) FROM (SELECT n FROM r EXCEPT SELECT id FROM ids LIMIT 3) AS t"), 0);
    assert_eq!(first("SELECT count(*) FROM (SELECT id FROM ids EXCEPT SELECT n FROM r LIMIT 3) AS t"), 0);
    // These have enough before that. But rows of other tables that come later don't count until then.
    assert_eq!(first("SELECT sum(n) FROM (SELECT n FROM (SELECT n FROM r UNION ALL SELECT id + 1000 FROM ids) AS u WHERE n > 3 LIMIT 5) AS t"), 4 + 5 + 6 + 7 + 8);
    assert_eq!(first("SELECT sum(n) FROM (SELECT n FROM (SELECT id + 1000 AS n FROM ids WHERE id < 2 UNION ALL SELECT n FROM r) AS u WHERE n > 3 LIMIT 5) AS t"), 2001 + 4 + 5 + 6);
    assert_eq!(first("SELECT count(*) FROM (SELECT id FROM ids WHERE id IN (SELECT n FROM r) LIMIT 100) AS t"), 100);
    assert_eq!(first("SELECT count(*) FROM (SELECT id FROM ids JOIN r ON n >= id LIMIT 200) AS t"), 200);
}

/// An error in a round only counts if the rows before it weren't enough.
#[test]
fn errors_in_later_rounds() {
    let engine = engine();
    let r = "WITH RECURSIVE r (n) AS (SELECT 5 UNION ALL SELECT CASE WHEN 60 // n > 1000 THEN 0 ELSE n - 1 END FROM r)";
    // 5, 4, 3, 2, 1, 0, and then it fails. The last query below needs no column at all, but without the error, it would never end.
    let first = |limit: usize| run(&engine, &format!("{r} SELECT n FROM r LIMIT {limit}")).map(|result| rows(&result).len());
    assert_eq!([1, 3, 5, 6].map(|limit| first(limit).unwrap()), [1, 3, 5, 6]);
    assert!(matches!(first(7), Err(runtime::Error::Compiler(Error::DivisionByZero))));
    let filtered = |condition: &str| run(&engine, &format!("{r} SELECT n FROM r WHERE {condition} LIMIT 1")).map(|result| rows(&result)[0][0].unwrap());
    assert_eq!(filtered("n = 0").unwrap(), 0);
    assert!(matches!(filtered("n = 6"), Err(runtime::Error::Compiler(Error::DivisionByZero))));
    assert!(matches!(run(&engine, &format!("{r} SELECT count(*) FROM r")), Err(runtime::Error::Compiler(Error::DivisionByZero))));
    // Values grow until they don't fit anymore, although nothing says so in the first rounds.
    let overflow = |ty: &str| run(&engine, &format!("WITH RECURSIVE r (n) AS (SELECT 1::{ty} UNION ALL SELECT n * 2 FROM r) SELECT count(*) FROM r"));
    assert!(["INTEGER", "BIGINT"].into_iter().all(|ty| matches!(overflow(ty), Err(runtime::Error::Compiler(Error::OutOfRange)))));
}

/// Nothing else ends these.
#[test]
fn memory_and_cancelling() {
    let grows = "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r UNION ALL SELECT n + 2 FROM r) SELECT count(*) FROM r";
    let engine = Engine::new(Options { threads: 2, query_memory: 10 << 20, ..Default::default() });
    assert!(matches!(run(&engine, grows), Err(runtime::Error::QueryMemory(_))));
    let stays = "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT 1 - n FROM r) SELECT count(*) FROM r";
    let cancel = Cancel::new();
    let start = Instant::now();
    let result = std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(100));
            cancel.cancel();
        });
        engine.query_with(stays, &cancel)
    });
    assert!(matches!(result, Err(runtime::Error::Cancelled)));
    assert!(start.elapsed() < Duration::from_secs(5), "it goes on for {:?}", start.elapsed());
}

#[test]
fn not_supported() {
    let engine = engine();
    let error = |sql: &str| run(&engine, sql).err().unwrap_or_else(|| panic!("{sql}")).to_string();
    for (step, reason) in [
        ("SELECT max(n) FROM r", "an aggregate over `r` within `r` itself"),
        ("SELECT max(n) FROM (SELECT n FROM r) AS t", "an aggregate over `r`"),
        ("SELECT n FROM r GROUP BY n HAVING count(*) > 1", "an aggregate over `r`"),
        ("SELECT t.n FROM (SELECT 1 AS n) AS t LEFT JOIN r ON r.n = t.n", "an outer join that also keeps rows without a match in `r`"),
        ("SELECT t.n FROM r RIGHT JOIN (SELECT 1 AS n) AS t ON r.n = t.n", "an outer join"),
        ("SELECT t.n FROM r FULL JOIN (SELECT 1 AS n) AS t ON r.n = t.n", "an outer join"),
        ("SELECT n FROM (SELECT 1 AS n) AS t WHERE n NOT IN (SELECT n FROM r)", "a subquery in an expression that reads `r`"),
        ("SELECT n FROM r WHERE EXISTS (SELECT * FROM r AS q WHERE q.n > r.n)", "a subquery in an expression that reads `r`"),
        ("(SELECT 1 EXCEPT SELECT n FROM r)", "a right side of `EXCEPT` that reads `r`"),
        ("SELECT n + 1 FROM r LIMIT 5", "`ORDER BY` and `LIMIT` have to be in the query around it"),
        ("SELECT n + 0.5 FROM r", "`n` of `r` is INTEGER in the first part, and DECIMAL(12, 1) in the one that uses `r` itself. A `CAST`"),
        ("SELECT 'x' FROM r", "`n` of `r` is INTEGER in the first part, and VARCHAR"),
        ("SELECT n, n FROM r", "has 1 columns, and the other one 2"),
    ] {
        let error = error(&format!("WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL {step}) SELECT * FROM r"));
        assert!(error.contains(reason), "{step}: {error}");
    }
    assert!(error("WITH RECURSIVE r (n) AS (SELECT n + 1 FROM r) SELECT * FROM r").contains("unless it's a `UNION`"));
    assert!(error("WITH RECURSIVE r (n) AS (SELECT n + 1 FROM r UNION ALL SELECT n FROM r) SELECT * FROM r").contains("without a first part"));
    // Without the keyword, the name is a table.
    assert!(error("WITH r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r) SELECT * FROM r").contains("there is no table `r`"));
}

/// The types of columns that both parts decide about. DuckDB takes the one of the first part in any case.
#[test]
fn types_of_both_parts() {
    let engine = engine();
    let values = |first: &str, next: &str| {
        let sql = format!("WITH RECURSIVE r (n, level) AS (SELECT {first}, 0 UNION ALL SELECT {next}, level + 1 FROM r WHERE level < 3) SELECT n FROM r");
        let result = run(&engine, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.rows.iter().map(|mut row| row.next().unwrap().map_or("NULL".into(), |value| value.to_string())).collect::<Vec<String>>().join(" ")
    };
    // Sums of decimals get more digits.
    assert_eq!(values("9.5", "n + 1"), "9.5 10.5 11.5 12.5");
    assert_eq!(values("9.5", "n * 1000"), "9.5 9500.0 9500000.0 9500000000.0");
    let too_many = "WITH RECURSIVE r (n, level) AS (SELECT 9.5, 0 UNION ALL SELECT n * 1000000, level + 1 FROM r WHERE level < 3) SELECT n FROM r";
    assert!(run(&engine, too_many).err().unwrap().to_string().contains("out of range"));
    // If there's only null at first, the other part decides.
    assert_eq!(values("NULL", "'x' || level"), "NULL x0 x1 x2");
    assert_eq!(values("NULL", "coalesce(n + 1.5, 7)"), "NULL 7.0 8.5 10.0");
    assert_eq!(values("NULL", "coalesce(n, 0) + 5000000000"), "NULL 5000000000 10000000000 15000000000");
    // The type of a subquery depends on that as well: at first, it has 32 bits.
    assert_eq!(values("NULL", "coalesce((SELECT max(n + x) FROM (VALUES (1), (0)) AS e (x)), 5000000000)"), "NULL 5000000000 5000000001 5000000002");
    assert_eq!(values("9.5", "(SELECT max(n * x) FROM (VALUES (1000), (0)) AS e (x))"), "9.5 9500.0 9500000.0 9500000000.0");
    assert_eq!(values("NULL", "NULL"), "NULL NULL NULL NULL");
    assert_eq!(values("1", "NULL"), "1 NULL NULL NULL");
}
