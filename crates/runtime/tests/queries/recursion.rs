//! `WITH RECURSIVE`, compared with DuckDB: series of numbers, walks through graphs with and without cycles, and random ones.

use crate::{common::*, memory::table, subqueries::{TABLES, compare_fixed, compare_without_each, random_tables}};
use compiler::Error;
use runtime::{Cancel, Engine, GroupOptions, MemoryColumn, MemoryTable, Optimization, OptimizerOptions, Options, ResultOptions, Type};
use std::time::{Duration, Instant};

/// All of these are quick, but not if many tests run at once. Some have no end if something is wrong.
fn run(engine: &Engine, sql: &str) -> runtime::Result<runtime::QueryResult> {
    query_in_time(engine, sql, 120)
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
        // Conditions about columns that every round passes on as they are, and about others.
        "WITH RECURSIVE r (start, id, level) AS (SELECT id, id, 0 FROM a UNION ALL SELECT start, b.x, level + 1 FROM r JOIN b ON b.id = r.id WHERE level < 4) SELECT id, level FROM r WHERE start = 3",
        "WITH RECURSIVE r (start, id, level) AS (SELECT id, id, 0 FROM a UNION ALL SELECT start, b.x, level + 1 FROM r JOIN b ON b.id = r.id WHERE level < 4) SELECT * FROM r WHERE start > 3 AND id < 5",
        "WITH RECURSIVE r (start, id) AS (SELECT k, id FROM a UNION SELECT start, b.x FROM r JOIN b ON b.id = r.id) SELECT p.id, q.start FROM r AS p JOIN r AS q ON p.id = q.id WHERE p.start = 1 AND q.start IN (2, 3)",
        "WITH RECURSIVE r (s, id, level) AS (SELECT s, id, 0 FROM a UNION ALL SELECT r.s, b.x, level + 1 FROM b JOIN r ON b.id = r.id WHERE level < 4) SELECT * FROM r WHERE s = 'x' AND id > (SELECT count(*) FROM r WHERE s = 'one')",
        "WITH RECURSIVE r (a, b, level) AS (SELECT k, m::INTEGER, 0 FROM a UNION ALL SELECT b, a, level + 1 FROM r WHERE level < 3) SELECT * FROM r WHERE a = 3",
        "WITH RECURSIVE r (start, id, level) AS (SELECT id, id, 0 FROM a UNION ALL SELECT start, b.x, level + 1 FROM r JOIN b ON b.id = r.id WHERE level < 4) SELECT * FROM r WHERE start < id",
        // Only the first part has nulls, or only the second one. They are different from 0 and from an empty string.
        "WITH RECURSIVE r (n) AS (SELECT * FROM (VALUES (NULL::INTEGER), (5)) AS v (x) UNION SELECT n - 5 FROM r WHERE n = 5) SELECT * FROM r",
        "WITH RECURSIVE r (n, s) AS (SELECT * FROM (VALUES (1, NULL::VARCHAR)) AS v (a, b) UNION SELECT n, '' FROM r) SELECT * FROM r",
        "WITH RECURSIVE r (n, s) AS (SELECT 0, '' UNION SELECT nullif(n, 0), nullif(s, '') FROM r) SELECT * FROM r",
        // Both zeros are the same, and so is every NaN.
        "WITH RECURSIVE r (n, i) AS (SELECT * FROM (VALUES (0.0::DOUBLE), ('nan'::DOUBLE)) AS v (x), (VALUES (1)) AS w (i) UNION SELECT -n, i FROM r) SELECT count(*), sum(i) FROM r",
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
    // Two that both have no end.
    let two = "WITH RECURSIVE p (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM p), q (n) AS (SELECT 20 UNION ALL SELECT n + 1 FROM q)";
    assert_eq!(first(&format!("{two} SELECT p.n FROM p JOIN q ON p.n = q.n LIMIT 1")), [20]);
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
    // Generated code goes from round to round in the first one, and all rounds run at once in the second one. Each round of the last one is planned.
    let engine = Engine::new(Options { threads: 2, query_memory: 4 << 30, ..Default::default() });
    for stays in ["SELECT 1 UNION ALL SELECT 1 - n FROM r WHERE n < 5", "SELECT 'a' UNION ALL SELECT reverse(n) FROM r WHERE n < 'b'", "SELECT 1 UNION ALL SELECT max(n) OVER () FROM r"] {
        let cancel = Cancel::new();
        let start = Instant::now();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                cancel.cancel();
            });
            engine.query_with(&format!("WITH RECURSIVE r (n) AS ({stays}) SELECT count(n) FROM r"), &cancel)
        });
        assert!(matches!(result, Err(runtime::Error::Cancelled)), "{stays}: {:?}", result.map(|result| result.rows.len()));
        assert!(start.elapsed() < Duration::from_secs(5), "{stays}: it goes on for {:?}", start.elapsed());
    }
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
    // A smaller type becomes the one of the first part, as in PostgreSQL. A small integer can also become a larger one.
    assert_eq!(values("1::BIGINT", "level + 4000000000"), "1 4000000000 4000000001 4000000002");
    assert_eq!(values("1.5::DOUBLE", "n + level"), "1.5 1.5 2.5 4.5");
    assert_eq!(values("5", "level::SMALLINT"), "5 0 1 2");
    assert_eq!(values("32767::SMALLINT", "n + 1"), "32767 32768 32769 32770");
    assert_eq!(values("[1::SMALLINT]", "[n[1] + 1]"), "[1] [2] [3] [4]");
}

// ---- All rounds at once ----

/// Trees and graphs that are large enough for several threads, and for many rounds with few rows. `chain` leads from each row to the next one, `tree` has ten children for
/// each row, `graph` connects 3,000 points at random, some of them with null, and `loops` has many small circles.
fn large_tables() -> Vec<(&'static str, Vec<TestColumn>)> {
    let mixed = |i: i64, below: i64| (i * 2_654_435_761 % 4_294_967_291) % below;
    let ints = |name: &str, values: Vec<Option<i64>>| TestColumn { nullable: values.contains(&None), ..TestColumn::new(name, Type::Int32, values, false) };
    let all = |rows: i64, value: &dyn Fn(i64) -> i64| (0..rows).map(|row| Some(value(row))).collect::<Vec<_>>();
    let texts: Vec<String> = (0..500).map(|i| if i % 3 == 0 { format!("{i}") } else { format!("a name that doesn't fit into a number, {i}") }).collect();
    let name = |rows: i64| TestColumn { name: "name".into(), ty: Type::Text, values: (0..rows).map(|row| (row % 11 > 0).then_some(row % 500)).collect(), texts: texts.clone(), nullable: true };
    // In another order than the one of the numbers.
    let shuffled = |row: i64, rows: i64| row * 7919 % rows;
    const CHAIN: i64 = 5000;
    const TREE: i64 = 60_000;
    vec![
        ("chain", vec![ints("id", all(CHAIN, &|row| shuffled(row, CHAIN))), ints("next", all(CHAIN, &|row| shuffled(row, CHAIN) + 1)), name(CHAIN)]),
        ("tree", vec![ints("id", all(TREE, &|row| shuffled(row, TREE))), ints("parent", (0..TREE).map(|row| shuffled(row, TREE)).map(|id| (id > 0).then(|| (id - 1) / 10)).collect()), name(TREE)]),
        ("graph", vec![ints("a", all(20_000, &|row| mixed(row, 3000))), ints("b", (0..20_000).map(|row| (row % 50 > 0).then(|| mixed(row + 77_777, 3000))).collect()), name(20_000)]),
        ("loops", vec![ints("a", all(20_000, &|row| row)), ints("b", all(20_000, &|row| row / 5 * 5 + (row + 1) % 5)), name(20_000)]),
    ]
}

const LARGE: [&str; 20] = [
    // Many rounds with a single row.
    "WITH RECURSIVE r (id, n) AS (SELECT 0, 0 UNION ALL SELECT c.next, n + 1 FROM r JOIN chain AS c ON c.id = r.id) SELECT count(*), sum(n), max(id) FROM r",
    "WITH RECURSIVE r (id, last) AS (SELECT 4000, 'start' UNION ALL SELECT c.next, c.name FROM r JOIN chain AS c ON c.id = r.id) SELECT * FROM r",
    // Few rounds, with up to 50,000 rows.
    "WITH RECURSIVE r (id, level) AS (SELECT id, 0 FROM tree WHERE parent IS NULL UNION ALL SELECT t.id, level + 1 FROM r JOIN tree AS t ON t.parent = r.id) SELECT level, count(*), sum(id) FROM r GROUP BY level",
    "WITH RECURSIVE r (id, name, path) AS (SELECT id, name, 'top' FROM tree WHERE parent IS NULL UNION ALL SELECT t.id, t.name, r.path || '/' || coalesce(t.name, '-') FROM r JOIN tree AS t ON t.parent = r.id) SELECT count(*), count(name), max(path), sum(length(path)) FROM r",
    "WITH RECURSIVE r (id, name) AS (SELECT id, name FROM tree WHERE id < 100 UNION ALL SELECT t.id, r.name FROM r JOIN tree AS t ON t.parent = r.id WHERE t.id % 3 > 0) SELECT name, count(*) FROM r GROUP BY name",
    // From many rows up to the top, and with a condition about both sides.
    "WITH RECURSIVE r (start, id) AS (SELECT id, parent FROM tree UNION ALL SELECT start, t.parent FROM r JOIN tree AS t ON t.id = r.id) SELECT count(*), count(id), sum(start), sum(id) FROM r",
    "WITH RECURSIVE r (id, sum) AS (SELECT id, 0::BIGINT FROM tree WHERE id < 10 UNION ALL SELECT t.id, r.sum + t.id FROM r JOIN tree AS t ON t.parent = r.id AND t.id > r.sum) SELECT count(*), sum(sum) FROM r",
    // Without a match, with an outer join and with subqueries.
    "WITH RECURSIVE r (id, level) AS (SELECT id, 0 FROM tree WHERE id % 7 = 0 UNION ALL SELECT t.parent, level + 1 FROM r LEFT JOIN tree AS t ON t.id = r.id AND t.id > 50 WHERE level < 8) SELECT level, count(*), count(id), sum(id) FROM r GROUP BY level",
    "WITH RECURSIVE r (id, level) AS (SELECT id, 0 FROM tree UNION ALL SELECT id + 1, level + 1 FROM r WHERE level < 5 AND EXISTS (SELECT * FROM chain AS c WHERE c.next = r.id AND c.id % 3 > 0)) SELECT level, count(*), sum(id) FROM r GROUP BY level",
    "WITH RECURSIVE r (id, level) AS (SELECT id, 0 FROM tree WHERE id < 6000 UNION ALL SELECT (SELECT max(b) FROM graph AS g WHERE g.a = r.id), level + 1 FROM r WHERE level < 4) SELECT level, count(id), sum(id) FROM r GROUP BY level",
    // Two tables, one of which is looked up from the other one.
    "WITH RECURSIVE r (id, level) AS (SELECT id, 0 FROM tree WHERE id < 1000 UNION ALL SELECT l.b, level + 1 FROM r JOIN graph AS g ON g.a = r.id JOIN loops AS l ON l.a = g.b WHERE level < 2) SELECT level, count(*), sum(id) FROM r GROUP BY level",
    // Only rows that are new.
    "WITH RECURSIVE r (id) AS (SELECT 5 UNION SELECT g.b FROM r JOIN graph AS g ON g.a = r.id) SELECT count(*), count(id), sum(id) FROM r",
    "WITH RECURSIVE r (start, id) AS (SELECT a, a FROM loops UNION SELECT start, l.b FROM r JOIN loops AS l ON l.a = r.id) SELECT count(*), sum(start), sum(id) FROM r",
    "WITH RECURSIVE r (id, name) AS (SELECT a, name FROM graph WHERE a < 20 UNION SELECT g.b, r.name FROM r JOIN graph AS g ON g.a = r.id WHERE g.a % 5 > 0) SELECT count(*), count(name), sum(id), max(name) FROM r",
    // Up to 600,000 rows in a round, few of which are new. That's enough for several threads.
    "WITH RECURSIVE r (id) AS (SELECT 1 UNION SELECT (r.id * 10 + v.x) % 60007 FROM r, (VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9)) AS v (x)) SELECT count(*), sum(id), min(id), max(id) FROM r",
    "WITH RECURSIVE r (id, x) AS (SELECT 1, 1 UNION SELECT nullif((r.id * 10 + v.x) % 60007, 77), nullif(v.x % 2, 0) FROM r, (VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9)) AS v (x)) SELECT count(*), count(id), count(x), sum(id), sum(x) FROM r",
    "WITH RECURSIVE r (id, name) AS (SELECT 1, 'a' UNION SELECT (r.id * 10 + v.x) % 40009, 'the number has a remainder of ' || (r.id * 10 + v.x) % 40009 % 7 FROM r, (VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9)) AS v (x)) SELECT count(*), sum(id), min(name), max(name), count(DISTINCT name) FROM r",
    // Only calculations, from one row and from many.
    "WITH RECURSIVE r (n, x) AS (SELECT 0, 7::BIGINT UNION ALL SELECT n + 1, (x * 31 + n) % 1000003 FROM r WHERE n < 40000) SELECT count(*), sum(n), sum(x), max(x) FROM r",
    "WITH RECURSIVE r (id, n) AS (SELECT id, 0 FROM tree UNION ALL SELECT id // 2, n + 1 FROM r WHERE id > 1) SELECT n, count(*), sum(id) FROM r GROUP BY n",
    "WITH RECURSIVE r (n, f, even) AS (SELECT 1, 1.5::DOUBLE, false UNION ALL SELECT n + 1, f / 2 + n, n % 2 = 1 FROM r WHERE n < 6000) SELECT count(*), sum(n), max(f), min(f), count(*) FILTER (WHERE even) FROM r",
];

#[test]
fn all_rounds_at_once() {
    let tables = large_tables();
    let directory = Directory::new("recursion-large");
    let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let queries: Vec<String> = LARGE.iter().map(|query| query.to_string()).collect();
    let expected = expected(&setup, &queries);
    for (threads, first_rounds, without) in [(1, Some(0), vec![]), (4, Some(0), vec![]), (4, Some(3), vec![]), (3, None, vec![Optimization::RoundsAtOnce])] {
        let optimizer = OptimizerOptions { without: without.iter().copied().collect(), first_rounds, ..Default::default() };
        let mut engine = Engine::new(Options { threads, optimizer, query_memory: 1 << 30, record: true, ..Default::default() });
        tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
        for (query, expected) in queries.iter().zip(&expected) {
            // Planning thousands of rounds takes too long.
            if !without.is_empty() && (query.contains("JOIN chain") || query.contains("40000") || query.contains("6000)")) {
                continue;
            }
            let result = run(&engine, query).unwrap_or_else(|error| panic!("{query}: {error}"));
            let runs_at_once = result.record.iter().any(|note| note.text.contains("all rounds of query") && note.text.starts_with("part "));
            // Some have fewer than three rounds.
            assert!(runs_at_once == without.is_empty() || first_rounds == Some(3), "{query}: {:#?}", result.record.iter().map(|note| &note.text).collect::<Vec<_>>());
            check(&format!("{query} -- {threads} threads, the first {first_rounds:?} rounds are planned, without {without:?}"), Ok(result), expected);
        }
    }
}

/// The first part has more rows than fit into a chunk, and several threads make them. Later rounds are added at the end.
#[test]
fn many_rows_at_the_start() {
    let count = 300_000i64;
    let engine = engine();
    let numbers = |sql: &str| -> Vec<i64> { rows(&run(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}"))).concat().into_iter().map(|value| value.unwrap() as i64).collect() };
    // Every third number goes on twice.
    let (third, sum) = (count / 3, |from: i64, to: i64, step: i64| (from..to).step_by(step as usize).sum::<i64>());
    let expected = [count + 2 * third, sum(0, count, 1) + 2 * sum(0, count, 3) + 3 * count * third];
    for first in ["SELECT i FROM range(300000) AS t(i)", "SELECT i FROM range(600000) AS t(i) WHERE i < 300000", "SELECT i % 300000 AS i FROM range(600000) AS t(i) GROUP BY 1"] {
        for (union, second) in [
            // All rounds at once, and one after the other, because each one needs all of the rows before.
            ("UNION ALL", "SELECT i + 300000 FROM r WHERE i % 3 = 0 AND i < 600000"),
            ("UNION ALL", "SELECT DISTINCT i + 300000 FROM r WHERE i % 3 = 0 AND i < 600000"),
            ("UNION", "SELECT i + 300000 FROM r WHERE i % 3 = 0 AND i < 600000"),
            ("UNION ALL", "SELECT r.i + 300000 FROM r JOIN (SELECT i FROM range(600000) AS s(i) WHERE i % 3 = 0) AS s ON s.i = r.i"),
        ] {
            let sql = format!("WITH RECURSIVE r AS ({first} {union} {second}) SELECT count(*), sum(i) FROM r");
            assert_eq!(numbers(&sql), expected, "{sql}");
            // Something else reads the same rows, and must not get the ones of later rounds.
            let sql = format!("WITH RECURSIVE a AS ({first}), r AS (SELECT i FROM a {union} {second}) SELECT count(*), sum(i), (SELECT count(*) FROM a), (SELECT max(i) FROM a) FROM r");
            assert_eq!(numbers(&sql), [expected[0], expected[1], count, count - 1], "{sql}");
        }
    }
}

/// If only calculations are needed, rows come in the order of the rounds, however they run.
#[test]
fn rounds_are_in_order() {
    let sql = "WITH RECURSIVE r (id, n) AS (SELECT * FROM (VALUES (10, 0), (20, 0), (30, 0)) UNION ALL SELECT id + 1, n + 1 FROM r WHERE n < 3 AND id <> 21) SELECT id FROM r";
    for without in [vec![], vec![Optimization::RoundsAtOnce]] {
        let engine = Engine::new(Options { optimizer: OptimizerOptions { without: without.into_iter().collect(), ..Default::default() }, ..Default::default() });
        let ids: Vec<i64> = cells(&run(&engine, sql).unwrap()).into_iter().map(|row| row[0].as_ref().unwrap().number()).collect();
        assert_eq!(ids, [10, 20, 30, 11, 21, 31, 12, 32, 13, 33]);
    }
}

/// The value of a subquery is there, or fails, while the recursion that it's from is still running. `r` has 1 to 5, and `e` never ends.
#[test]
fn single_values() {
    let recursions = "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 5), e (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM e), v (x) AS (VALUES (1), (2))";
    for first_rounds in [None, Some(1), Some(3)] {
        let engine = Engine::new(Options { threads: 2, optimizer: OptimizerOptions { first_rounds, ..Default::default() }, ..Default::default() });
        let run = |select: &str| run(&engine, &format!("{recursions} {select}"));
        for (select, expected) in [
            ("SELECT (SELECT n FROM r LIMIT 1)", vec![1]),
            ("SELECT (SELECT n FROM e LIMIT 1)", vec![1]),
            ("SELECT (SELECT n FROM r WHERE n > 4)", vec![5]),
            ("SELECT (SELECT n FROM e WHERE n > 4 LIMIT 1)", vec![5]),
            ("SELECT x + (SELECT n FROM r LIMIT 1 OFFSET 2) FROM v ORDER BY x", vec![4, 5]),
            ("SELECT count(*) FROM v WHERE x = (SELECT n FROM e LIMIT 1)", vec![1]),
        ] {
            let result = run(select).unwrap_or_else(|error| panic!("{select}: {error}"));
            assert_eq!(rows(&result), expected.into_iter().map(|value| vec![Some(value)]).collect::<Vec<_>>(), "{select}");
        }
        for select in ["SELECT (SELECT n FROM r)", "SELECT (SELECT 1 FROM r)", "SELECT (SELECT n FROM e)", "SELECT (SELECT 1 FROM e)", "SELECT (SELECT n FROM r LIMIT 2)", "SELECT x, (SELECT n FROM r) FROM v",
            "SELECT count(*) FROM v WHERE x = (SELECT n FROM r)", "SELECT (SELECT n FROM r) FROM e LIMIT 3", "SELECT (SELECT (SELECT n FROM e) + count(*) FROM r)"] {
            let result = run(select);
            assert!(matches!(result, Err(runtime::Error::Compiler(Error::SeveralRows))), "{select}: {:?}", result.map(|result| rows(&result)));
        }
        // The calculation fails before it's known how many rows there are.
        for select in ["SELECT (SELECT 1 // (n - 1) FROM r LIMIT 1)", "SELECT (SELECT 1 // (n - 1) FROM e LIMIT 1)", "SELECT x, (SELECT 7 // (n - 3) FROM e LIMIT 1 OFFSET 2) FROM v"] {
            let result = run(select);
            assert!(matches!(result, Err(runtime::Error::Compiler(Error::DivisionByZero))), "{select}: {:?}", result.map(|result| rows(&result)));
        }
    }
}

/// Without any column that's needed, nothing is stored for a row. So it would take billions of rounds to reach the limit.
#[test]
fn rounds_without_columns() {
    let engine = engine();
    for r in ["SELECT 1 UNION ALL SELECT n FROM r", "SELECT 'ab' UNION ALL SELECT n || n FROM r", "SELECT 1 UNION ALL SELECT r.n FROM r, (VALUES (1), (2)) AS t (x)"] {
        let count = |select: &str| run(&engine, &format!("WITH RECURSIVE r (n) AS ({r}) {select}"));
        assert!(matches!(count("SELECT count(*) FROM r"), Err(runtime::Error::Compiler(Error::Endless))), "{r}");
        // It's fine if only some of them are needed.
        assert_eq!(rows(&count("SELECT count(*) FROM (SELECT 1 FROM r LIMIT 1000) AS t").unwrap()), [[Some(1000)]], "{r}");
    }
    // These use no column either, but they end. In the last ones, how many rows there are depends on the whole round.
    let count = |next: &str| rows(&run(&engine, &format!("WITH RECURSIVE r (n) AS (SELECT * FROM (VALUES (1), (2), (3), (4), (5)) {next}) SELECT count(*) FROM r")).unwrap());
    for (next, expected) in [
        ("UNION ALL SELECT n FROM r WHERE false", 5),
        ("UNION ALL SELECT r.n FROM r, (SELECT 1 WHERE 1 > 2) AS t", 5),
        // Nobody knows before it runs that this table is empty.
        ("UNION ALL SELECT r.n FROM r, (SELECT x FROM (VALUES (1), (2)) AS v (x) WHERE x > 10) AS t", 5),
        ("UNION ALL SELECT r.n FROM r JOIN (VALUES (1), (2)) AS v (x) ON x > 10", 5),
        ("UNION ALL SELECT r.n FROM r WHERE EXISTS (SELECT * FROM (VALUES (1), (2)) AS v (x) WHERE x > 10)", 5),
        // None of them is empty here, but nothing matches.
        ("UNION ALL SELECT r.n FROM r, (VALUES (1), (2)) AS v (x), (VALUES (3), (4)) AS w (y) WHERE x > y + 1", 5),
        ("UNION ALL SELECT r.n FROM r JOIN (VALUES (1), (2)) AS v (x) ON true JOIN (VALUES (1, 5), (2, 6)) AS w (y, z) ON w.y = v.x AND w.z < v.x", 5),
        ("UNION SELECT 1 FROM r", 5),
        ("UNION SELECT 6 FROM r", 6),
        ("UNION ALL SELECT 1 FROM r QUALIFY row_number() OVER () > 2", 5 + 3 + 1),
        ("UNION ALL SELECT 1 FROM (SELECT row_number() OVER () AS k FROM r) AS t WHERE k > 2", 5 + 3 + 1),
        ("UNION ALL (SELECT 1 FROM r OFFSET 1)", 5 + 4 + 3 + 2 + 1),
    ] {
        assert_eq!(count(next), [[Some(expected)]], "{next}");
    }
    // Without an end, but some rows are enough, or nobody needs any.
    let five = "(VALUES (1), (2), (3), (4), (5)) AS v (x)";
    for (select, expected) in [
        ("SELECT count(*) FROM {five} WHERE EXISTS (SELECT * FROM r)", 5),
        ("SELECT count(*) FROM {five} WHERE NOT EXISTS (SELECT * FROM r)", 0),
        ("SELECT count(*) FROM (SELECT x FROM r, {five} LIMIT 7) AS q", 7),
        ("SELECT count(*) FROM (SELECT x FROM r JOIN {five} ON x > 3 LIMIT 7) AS q", 7),
        ("SELECT count(*) FROM (SELECT DISTINCT n FROM r LIMIT 1) AS q", 1),
        ("SELECT count(*) FROM {five}", 5),
        ("SELECT count(*) FROM r, (SELECT 1 WHERE 1 > 2) AS t", 0),
    ] {
        let sql = format!("WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT 1 FROM r) {}", select.replace("{five}", five));
        assert_eq!(rows(&run(&engine, &sql).unwrap_or_else(|error| panic!("{sql}: {error}"))), [[Some(expected)]], "{sql}");
    }
    // A column that fails at some point is always calculated, also if nobody needs it.
    for r in ["SELECT 1, 1 UNION ALL SELECT 1, m * 2 FROM r", "SELECT 1, 3 UNION ALL SELECT 1, CASE WHEN 60 // m > 1000 THEN 0 ELSE m - 1 END FROM r"] {
        let result = run(&engine, &format!("WITH RECURSIVE r (n, m) AS ({r}) SELECT count(*) FROM r"));
        assert!(matches!(result, Err(runtime::Error::Compiler(Error::OutOfRange | Error::DivisionByZero))), "{r}");
    }
}

/// Ways to run rounds: all at once, some or all of them one by one.
fn ways_to_run_rounds(query_memory: usize) -> Vec<Engine> {
    let ways = [(None, false), (Some(1), false), (Some(3), false), (None, true)];
    let engine = |(first_rounds, is_planned): (Option<usize>, bool)| {
        let without = is_planned.then_some(Optimization::RoundsAtOnce).into_iter().collect();
        let results = ResultOptions { chunk: 64, gathered: 0, ..Default::default() };
        Engine::new(Options { threads: 2, query_memory, results, optimizer: OptimizerOptions { first_rounds, without, ..Default::default() }, ..Default::default() })
    };
    ways.into_iter().map(engine).collect()
}

/// What's in a row makes no difference for how many come from it, so there's never an end. That's an error before the memory is full, also if all columns are needed.
#[test]
fn rounds_that_always_go_on() {
    let v = "v (x) AS (VALUES (1), (2))";
    let recursions = [
        "SELECT 3, m FROM r",
        "SELECT n, m FROM r",
        "SELECT m, n FROM r",
        // They fail after billions of rounds.
        "SELECT n + 1, m FROM r",
        "SELECT n, m + x FROM r, v",
        "SELECT n, x FROM r JOIN v ON x > 1",
        "SELECT n, x FROM r LEFT JOIN v ON x > 10",
        // It's a condition about a column that stays the same.
        "SELECT n, m + 1 FROM r WHERE n < 5",
        "SELECT n, m + 1 FROM r JOIN v ON x = n",
        "SELECT n, m FROM r WHERE n NOT IN (SELECT x + 5 FROM v) AND EXISTS (SELECT * FROM v WHERE x > 1)",
        "SELECT a.n, b.m FROM r AS a, r AS b",
        "SELECT a.n, b.m + 1 FROM r AS a JOIN r AS b ON true WHERE EXISTS (SELECT * FROM v WHERE x > 1)",
    ];
    for engine in ways_to_run_rounds(50 << 20) {
        for next in recursions {
            let run = |select: &str| run(&engine, &format!("WITH RECURSIVE {v}, r (n, m) AS (SELECT 1, 2 UNION ALL {next}) {select}"));
            for select in ["SELECT count(*) FROM r", "SELECT n FROM r", "SELECT n, m FROM r ORDER BY m", "SELECT sum(n) FROM r", "SELECT m, count(*) FROM r GROUP BY m", "SELECT max(n + m + x) FROM r, v"] {
                let result = run(select);
                assert!(matches!(result, Err(runtime::Error::Compiler(Error::Endless))), "{select} with {next}: {:?}", result.map(|result| result.rows.len()));
            }
            assert_eq!(rows(&run("SELECT count(*), min(n) FROM (SELECT n, m FROM r LIMIT 100) AS t").unwrap())[0][0], Some(100), "{next}");
            assert_eq!(rows(&run("SELECT count(*) FROM v WHERE EXISTS (SELECT * FROM r WHERE m > 0)").unwrap()), [[Some(2)]], "{next}");
        }
    }
    // Enough rows for something that needs many of them.
    let numbers = "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r)";
    assert_eq!(rows(&run(&engine(), &format!("{numbers} SELECT count(*), max(n) FROM (SELECT n FROM r LIMIT 1000000) AS t")).unwrap()), [[Some(1_000_000); 2]]);
}

/// These look similar, but they end.
#[test]
fn rounds_that_do_not_go_on() {
    let v = "v (x) AS (VALUES (1), (2))";
    let recursions = [
        ("UNION SELECT 3, m FROM r", 2),
        ("UNION SELECT n % 3 + 1, m FROM r", 3),
        ("UNION SELECT n, x FROM r, v", 2),
        // The columns change places, so what's true for a row may not be true for the next one.
        ("UNION ALL SELECT m, n FROM r WHERE n < 2", 2),
        ("UNION ALL SELECT m, n FROM r JOIN v ON x = n AND x < m", 2),
        ("UNION ALL SELECT n, m FROM r WHERE n > m", 1),
        ("UNION ALL SELECT n, m + 1 FROM r WHERE n < 5 AND m < 10", 9),
        ("UNION ALL SELECT n + 1, m FROM r WHERE m < 5 AND n < 4", 4),
        ("UNION ALL SELECT x, n FROM r JOIN v ON x = n + 1", 2),
        ("UNION ALL SELECT n, m FROM r, v WHERE x > 10", 1),
        ("UNION ALL SELECT n, m FROM r WHERE NOT EXISTS (SELECT * FROM v WHERE x > 1)", 1),
        ("UNION ALL SELECT n, m FROM r WHERE n NOT IN (SELECT x FROM v)", 1),
        ("UNION ALL SELECT a.n + 1, b.m FROM r AS a, r AS b WHERE a.n < 4", 4),
        ("UNION ALL SELECT a.n, b.n FROM r AS a JOIN r AS b ON a.n < b.m", 2),
    ];
    for engine in ways_to_run_rounds(50 << 20) {
        for (next, expected) in &recursions {
            for select in ["SELECT count(*) FROM r", "SELECT count(n + m) FROM r"] {
                let result = run(&engine, &format!("WITH RECURSIVE {v}, r (n, m) AS (SELECT 1, 2 {next}) {select}"));
                assert_eq!(rows(&result.unwrap_or_else(|error| panic!("{next}: {error}"))), [[Some(*expected)]], "{next}");
            }
        }
    }
}

/// Strings of stored results count as well, for as long as these are there.
#[test]
fn memory_of_strings() {
    let numbers: Vec<i64> = (0..100_000).collect();
    let fits = |megabytes: usize, sql: &str| {
        let mut engine = Engine::new(Options { threads: 2, query_memory: megabytes << 20, ..Default::default() });
        engine.add("numbers", MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&numbers))]));
        match run(&engine, sql) {
            Ok(_) => true,
            Err(runtime::Error::QueryMemory(_)) => false,
            Err(error) => panic!("{sql}: {error}"),
        }
    };
    // 20 MB of strings, in batches that don't need much themselves. The limit is never reached, but a query with one is always stored.
    let long = |start: &str| format!("(SELECT n, lpad('{start}' || n, 200, 'x') AS s FROM numbers LIMIT 1000000)");
    let one = format!("SELECT max(s) FROM {} AS a", long("a"));
    let two = |a: &str, b: &str| format!("SELECT max(a.s), max(b.s), count(*) FROM {a} AS a JOIN {b} AS b ON a.n = b.n");
    // The join needs both of them at the same time.
    assert!(fits(50, &one));
    assert!(fits(200, &two(&long("a"), &long("b"))));
    assert!(!fits(50, &two(&long("a"), &long("b"))));
    // The same in 100 rounds with 1,000 rows each.
    let r = "WITH RECURSIVE r (n, s) AS (SELECT n, lpad('a' || n, 200, 'x') FROM numbers WHERE n < 1000 UNION ALL SELECT n + 1000, lpad(n || 'b', 200, 'x') FROM r WHERE n < 99000)";
    assert!(fits(100, &format!("{r} SELECT max(s) FROM r")));
    assert!(!fits(15, &format!("{r} SELECT max(s) FROM r")));
    // The recursion and the other one need about 70 MB together, and 50 if the strings of the recursion weren't counted.
    assert!(!fits(60, &format!("{r} {}", two("r", &long("b")))));
    assert!(fits(200, &format!("{r} {}", two("r", &long("b")))));
}

/// With `UNION`, rows are only the same if all of their values are, and not only their hashes. Here, there are just four of these.
#[test]
fn different_rows_with_the_same_hash() {
    let groups = GroupOptions { hash_mask: 3 << 4, ..Default::default() };
    let optimizer = OptimizerOptions { first_rounds: Some(0), ..Default::default() };
    let engines = [Options { threads: 2, groups, optimizer: optimizer.clone(), ..Default::default() }, Options { optimizer: OptimizerOptions { without: [Optimization::RoundsAtOnce].into(), ..optimizer }, ..Default::default() }];
    let mut engines = engines.map(Engine::new);
    let text = |i: i64| (i % 7 > 0).then(|| if i % 2 == 0 { format!("{}", i % 9) } else { format!("a longer text with {}", i % 5) });
    let numbers = |value: &dyn Fn(i64) -> Option<i64>| MemoryColumn::nullable(Type::Int32, &(0..300).map(value).collect::<Vec<_>>());
    for engine in &mut engines {
        let columns = vec![("a".into(), numbers(&|i| Some(i % 50))), ("b".into(), numbers(&|i| (i % 6 > 0).then_some(i * 7 % 50))), ("s".into(), MemoryColumn::text(&(0..300).map(text).collect::<Vec<_>>()))];
        engine.add("edges", MemoryTable::new(columns));
    }
    for r in [
        "SELECT a, s FROM edges WHERE a < 3 UNION SELECT e.b, e.s FROM r JOIN edges AS e ON e.a = r.n",
        "SELECT a, NULL::VARCHAR FROM edges WHERE a < 3 UNION SELECT e.b, coalesce(e.s, '') FROM r JOIN edges AS e ON e.a = r.n",
        "SELECT 0, '' UNION SELECT e.b, nullif(e.s, '1') FROM r JOIN edges AS e ON e.a = r.n",
    ] {
        let rows = |engine: &Engine| cells(&run(engine, &format!("WITH RECURSIVE r (n, s) AS ({r}) SELECT n, s FROM r ORDER BY n, s")).unwrap());
        let (ours, expected) = (rows(&engines[0]), rows(&engines[1]));
        assert!(expected.len() > 5 && ours == expected, "{r}: {} rows instead of {}", ours.len(), expected.len());
    }
}

/// Threads add their rows in the order of the ones that these come from. So a query always returns the same, also with a limit. Each row only has a single match, because
/// joins don't promise an order for several of them.
#[test]
fn threads_keep_the_order() {
    let tables = large_tables();
    let engine = |threads: usize| {
        let mut engine = Engine::new(Options { threads, ..Default::default() });
        tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
        engine
    };
    let (one, several) = (engine(1), engine(4));
    let up = "WITH RECURSIVE r (start, id, name) AS (SELECT id, parent, name FROM tree UNION ALL SELECT start, t.parent, t.name FROM r JOIN tree AS t ON t.id = r.id)";
    let around = "WITH RECURSIVE r (start, id) AS (SELECT a, a FROM loops UNION SELECT start, l.b FROM r JOIN loops AS l ON l.a = r.id)";
    // Many new rows and many known ones in the same round.
    let digits = "WITH RECURSIVE r (id) AS (SELECT 1 UNION SELECT (r.id * 10 + v.x) % 60007 FROM r, (VALUES (0), (1), (2), (3), (4), (5), (6), (7), (8), (9)) AS v (x))";
    let queries = [
        format!("{up} SELECT start, id, name FROM r"), format!("{up} SELECT start, id FROM r LIMIT 100000"), format!("{up} SELECT start, id FROM r WHERE id % 7 = 3 LIMIT 12345"),
        format!("{around} SELECT start, id FROM r"), format!("{around} SELECT start, id FROM r LIMIT 50000"),
        format!("{digits} SELECT id FROM r"), format!("{digits} SELECT id FROM r LIMIT 40000"),
    ];
    for query in &queries {
        let expected = cells(&run(&one, query).unwrap());
        assert!(expected.len() > 10_000, "{query}: {} rows", expected.len());
        for _ in 0..3 {
            assert!(cells(&run(&several, query).unwrap()) == expected, "{query}: other rows, or in another order");
        }
    }
}

/// Storing a large table for all rounds can need more memory than joining it with each of them. Then the query still works.
#[test]
fn tables_that_are_too_large_to_store() {
    let mut engine = Engine::new(Options { threads: 2, query_memory: 2 << 20, record: true, ..Default::default() });
    const ROWS: i64 = 400_000;
    let ids: Vec<i64> = (0..ROWS).map(|row| row * 7919 % ROWS).collect();
    let next: Vec<i64> = ids.iter().map(|id| id + ROWS / 4).collect();
    engine.add("large", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&ids)), ("next".into(), MemoryColumn::int64(&next))]));
    let result = run(&engine, "WITH RECURSIVE r (id) AS (SELECT 5::BIGINT UNION ALL SELECT l.next FROM r JOIN large AS l ON l.id = r.id) SELECT count(*), max(id) FROM r").unwrap();
    assert_eq!(rows(&result), [[Some(5), Some((ROWS + 5) as i128)]]);
    assert!(result.record.iter().any(|note| note.text.contains("each round has to run on its own")));
}

// ---- Without an end, and without anything that needs it ----

/// `r` never ends, `s` has 1, 2 and 3, and `v` has 1 and 2.
const ENDLESS: &str = "WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT 1 FROM r), s (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 3), v (x) AS (VALUES (1), (2))";

/// These have a result in PostgreSQL, which is the second value, with all rows in order. Something else shows that they don't need all rows of `r`, but often only once it has run.
const NOT_NEEDED: [(&str, &str); 87] = [
    // Another table has no rows, or none that could have a match.
    ("SELECT count(*) FROM r, (SELECT x FROM v WHERE x > 10) AS e", "0"),
    ("SELECT count(*) FROM (SELECT x FROM v WHERE x > 10) AS e LEFT JOIN r ON true", "0"),
    ("SELECT count(*) FROM r, (SELECT x FROM v WHERE x > 10 GROUP BY x) AS e", "0"),
    ("SELECT count(*) FROM r WHERE false", "0"),
    ("SELECT count(*) FROM r LIMIT 0", ""),
    ("SELECT (SELECT count(*) FROM r, (SELECT x FROM v WHERE x > 10) AS e)", "0"),
    ("SELECT x FROM v UNION ALL SELECT x FROM r, v WHERE x > 10", "1|2"),
    ("SELECT count(*) FROM (SELECT x FROM v WHERE x > 10) AS e LEFT JOIN (r CROSS JOIN v AS w) ON true", "0"),
    ("SELECT count(*) FROM (v CROSS JOIN (SELECT x AS y FROM v WHERE x > 10) AS e) LEFT JOIN r ON true", "0"),
    ("SELECT count(*) FROM (SELECT count(*) AS c FROM r, (SELECT x FROM v WHERE x > 10) AS e) AS q", "1"),
    ("SELECT sum(c) FROM (SELECT x, count(*) AS c FROM r, v WHERE x > 10 GROUP BY x) AS q", "NULL"),
    ("SELECT count(*) FROM (SELECT x FROM v WHERE x > 10) AS e FULL JOIN (SELECT 1 AS y FROM r, v WHERE x > 10) AS q ON e.x = q.y", "0"),
    ("SELECT x FROM v LEFT JOIN (SELECT count(*) AS c FROM r) AS q ON x > 5", "1|2"),
    ("SELECT count(*) FROM (SELECT x FROM v WHERE x > 10) AS e JOIN r ON true LEFT JOIN r AS b ON true", "0"),
    // Whether there's a match depends on tables that are further inside.
    ("SELECT count(*) FROM r, v WHERE v.x NOT IN (SELECT x FROM v AS w)", "0"),
    ("SELECT count(*) FROM r, v WHERE NOT EXISTS (SELECT * FROM v AS w WHERE w.x < v.x + 5)", "0"),
    ("SELECT count(*) FROM (r CROSS JOIN v) LEFT JOIN v AS w ON w.x = v.x + 5 WHERE w.x > 0", "0"),
    ("SELECT count(*) FROM v LEFT JOIN r ON true JOIN v AS w ON w.x = v.x + 5", "0"),
    ("SELECT count(*) FROM v JOIN v AS w ON w.x = v.x + 5 LEFT JOIN r ON true", "0"),
    // Enough of its rows are there.
    ("SELECT count(*) FROM v WHERE EXISTS (SELECT * FROM r)", "2"),
    ("SELECT x, EXISTS (SELECT * FROM r) FROM v", "1,true|2,true"),
    ("SELECT count(*) FROM (SELECT 1 FROM r, v LIMIT 7) AS q", "7"),
    // A value that no row needs.
    ("SELECT CASE WHEN x > 5 THEN (SELECT count(*) FROM r) ELSE 0 END FROM v", "0|0"),
    ("SELECT CASE WHEN false THEN (SELECT count(*) FROM r) END", "NULL"),
    ("SELECT CASE WHEN (SELECT count(*) FROM v) = 2 THEN 0 ELSE (SELECT count(*) FROM r) END", "0"),
    ("SELECT coalesce(x, (SELECT count(*) FROM r)) FROM v", "1|2"),
    ("SELECT x FROM v WHERE x > 10 AND x < (SELECT count(*) FROM r)", ""),
    ("SELECT x FROM v WHERE x IN (SELECT count(*) FROM r) AND x > 10", ""),
    ("SELECT x FROM v WHERE x > 10 OR (x > 5 AND x < (SELECT count(*) FROM r))", ""),
    ("SELECT x, (SELECT count(*) FROM r) FROM v WHERE x > 10", ""),
    ("SELECT x, count(*) FROM v WHERE x > 10 GROUP BY x HAVING count(*) > (SELECT count(*) FROM r)", ""),
    ("SELECT CASE WHEN x > 5 THEN (SELECT (SELECT count(*) FROM r) + max(x) FROM v AS w) ELSE 0 END FROM v", "0|0"),
    ("SELECT CASE WHEN x > 5 THEN (SELECT 'the text ' || count(*) FROM r) ELSE 'none' END FROM v", "none|none"),
    ("SELECT count(*) FROM v LEFT JOIN (SELECT count(*) AS c FROM r) AS q ON x = c", "2"),
    // It depends on the outer row.
    ("SELECT x, (SELECT count(*) FROM r WHERE x > 5) FROM v", "1,0|2,0"),
    ("SELECT x, EXISTS (SELECT * FROM r WHERE x > 5) FROM v", "1,false|2,false"),
    ("SELECT x, (SELECT count(*) + x FROM r) FROM v WHERE x > 10", ""),
    ("SELECT CASE WHEN x > 5 THEN (SELECT count(*) + x FROM r) ELSE 0 END FROM v", "0|0"),
    ("SELECT x, (SELECT count(*) FROM r, v AS w WHERE w.x = v.x + 5) FROM v", "1,0|2,0"),
    // Next to another recursion, which ends.
    ("SELECT count(*) FROM (SELECT n FROM s WHERE n > 5) AS e, r", "0"),
    ("SELECT n, CASE WHEN n > 5 THEN (SELECT count(*) FROM r) ELSE (SELECT count(*) FROM s) END FROM s", "1,3|2,3|3,3"),
    ("SELECT (SELECT max(n) FROM s), (SELECT count(*) FROM r WHERE (SELECT count(*) FROM s) > 5)", "3,0"),
    // Further inside.
    ("SELECT x FROM v WHERE x > (SELECT count(*) FROM (SELECT x FROM r, v WHERE x > 10) AS q)", "1|2"),
    ("SELECT * FROM (SELECT x, (SELECT count(*) FROM (SELECT CASE WHEN x > 5 THEN (SELECT count(*) FROM r) END AS c FROM v AS w) AS q) AS c FROM v) AS p", "1,2|2,2"),
    ("SELECT x FROM v WHERE EXISTS (SELECT * FROM v AS w WHERE w.x > v.x AND (w.x < 5 OR w.x < (SELECT count(*) FROM r)))", "1"),
    // Any row of `r` is enough.
    ("SELECT x FROM v WHERE x IN (SELECT 6 FROM r)", ""),
    ("SELECT x FROM v WHERE x IN (SELECT 2 FROM r)", "2"),
    ("SELECT x FROM v WHERE x = ANY (SELECT 2 FROM r)", "2"),
    ("SELECT x FROM v WHERE (x, 2) IN (SELECT 2, 2 FROM r)", "2"),
    ("SELECT (SELECT count(*) FROM v WHERE x IN (SELECT 2 FROM r))", "1"),
    ("SELECT x, EXISTS (SELECT * FROM r WHERE x > 1) FROM v", "1,false|2,true"),
    ("SELECT x FROM v WHERE EXISTS (SELECT * FROM r WHERE x > 1)", "2"),
    ("SELECT x, (SELECT count(*) FROM v AS w WHERE w.x > v.x AND EXISTS (SELECT * FROM r WHERE w.x > 1)) FROM v", "1,1|2,0"),
    ("SELECT count(*) FROM (SELECT 10 AS x FROM r) AS p WHERE x IN (SELECT 11 FROM r)", "0"),
    // A condition rules out all rows without a match, so there are none if `v` has none that fit.
    ("SELECT y FROM (SELECT v.x AS y FROM r LEFT JOIN v ON v.x > 5) AS p GROUP BY y HAVING y > 0", ""),
    ("SELECT count(*) FROM (SELECT v.x AS y FROM r LEFT JOIN v ON v.x > 5) AS p WHERE y > 0", "0"),
    ("SELECT y FROM (SELECT v.x AS y FROM (SELECT 3 AS z FROM r) AS q LEFT JOIN v ON v.x = z) AS p GROUP BY y HAVING y < (SELECT count(*) FROM v)", ""),
    ("SELECT y FROM (SELECT v.x AS y FROM v FULL JOIN (SELECT 8 AS z FROM r) AS q ON z = v.x) AS p WHERE y > 10", ""),
    ("SELECT y FROM (SELECT z AS y FROM v RIGHT JOIN (SELECT 8 AS z FROM r) AS q ON true) AS p GROUP BY y HAVING y < (SELECT count(*) FROM v)", ""),
    ("SELECT y FROM (SELECT v.x AS y FROM r LEFT JOIN v ON v.x > 5) AS p GROUP BY y HAVING y < (SELECT count(*) FROM r)", ""),
    ("SELECT y FROM (SELECT z AS y FROM r LEFT JOIN (SELECT 9 AS z FROM r) AS q ON z > 9) AS p WHERE y < 5", ""),
    // These don't finish in PostgreSQL, but nothing needs `r` here either.
    ("SELECT x FROM v WHERE x NOT IN (SELECT 6 FROM r)", "1|2"),
    ("SELECT x FROM v WHERE x NOT IN (SELECT 2 FROM r)", "1"),
    ("SELECT x FROM v WHERE x NOT IN (SELECT NULL::INTEGER FROM r)", ""),
    ("SELECT x, x IN (SELECT 2 FROM r), x IN (SELECT NULL::INTEGER FROM r) FROM v", "1,false,NULL|2,true,NULL"),
    ("SELECT x FROM v WHERE NOT EXISTS (SELECT * FROM r WHERE x > 1)", "1"),
    ("SELECT x FROM v WHERE EXISTS (SELECT * FROM r, v AS w WHERE w.x = v.x + 1)", "1"),
    ("SELECT x FROM v WHERE x IN (SELECT w.x + 1 FROM r LEFT JOIN v AS w ON true)", "2"),
    ("SELECT v.x, z FROM v FULL JOIN (SELECT 8 AS z FROM r) AS q ON z = v.x WHERE v.x > 1", "2,NULL"),
    ("SELECT count(*) FROM r, v WHERE EXISTS (SELECT * FROM v AS w WHERE w.x = v.x + 5)", "0"),
    ("SELECT count(*) FROM r, (SELECT x FROM v EXCEPT SELECT x FROM v) AS e", "0"),
    ("SELECT count(*) FROM v LEFT JOIN r ON x > 10", "2"),
    ("SELECT count(*) FROM (SELECT count(*) AS c FROM r) AS q, (SELECT x FROM v WHERE x > 10) AS e", "0"),
    ("SELECT count(*) FROM r AS a, r AS b, (SELECT x FROM v WHERE x > 10) AS e", "0"),
    ("SELECT count(*) FROM (SELECT count(*) AS c FROM r) AS q", "1"),
    ("SELECT x FROM v, (SELECT count(*) AS c FROM r) AS q WHERE CASE WHEN x > 5 THEN c > 7 ELSE x = 2 END", "2"),
    ("SELECT DISTINCT x FROM v LEFT JOIN r ON true", "1|2"),
    ("SELECT count(*) FROM v WHERE x = 3 AND EXISTS (SELECT count(*) FROM r)", "0"),
    // The condition of another join needs a value of `r` as well.
    ("SELECT count(w.x) FROM (SELECT count(*) AS c FROM r) AS q CROSS JOIN v LEFT JOIN v AS w ON w.x = q.c WHERE v.x > 10", "0"),
    ("SELECT count(*) FROM (SELECT count(*) AS c FROM r) AS q, v WHERE v.x > 10 AND NOT EXISTS (SELECT * FROM v AS w WHERE w.x = q.c)", "0"),
    ("SELECT count(*) FROM (SELECT count(*) AS c FROM r) AS q, v WHERE v.x > 10 AND q.c NOT IN (SELECT x FROM v AS w)", "0"),
    ("SELECT count(*) FILTER (WHERE (q.c IN (SELECT nullif(x, 1) FROM v AS w)) IS NULL) FROM (SELECT sum(1) AS c FROM r) AS q, v WHERE v.x > 10", "0"),
    ("SELECT count(*) FROM (WITH q AS (SELECT c IN (SELECT nullif(x, 1) FROM v AS w) AS y FROM (SELECT sum(1) AS c FROM r) AS p CROSS JOIN v WHERE x > 10) SELECT a.y FROM q AS a, q AS b) AS t", "0"),
    ("SELECT count(*) FROM (WITH q AS (SELECT c FROM (SELECT sum(1) AS c FROM r) AS p JOIN v ON c = x + 5 WHERE x > 10 AND c IN (SELECT x FROM v AS w WHERE NOT EXISTS (SELECT * FROM v AS u WHERE u.x > w.x))) SELECT a.c FROM q AS a, q AS b) AS t", "0"),
    // Some rows of `s` are enough for one part, but all of them decide about `r`.
    ("SELECT count(*) FROM (SELECT n FROM s LIMIT 2) AS a, r, s AS b WHERE b.n > 100", "0"),
    ("SELECT count(*) FROM r, (SELECT n FROM s LIMIT 2) AS a, s AS b WHERE b.n > 100", "0"),
    ("SELECT count(*) FROM (WITH RECURSIVE q (n) AS (SELECT 1 UNION ALL SELECT q.n + 1 FROM q, r, v WHERE q.n < 6 AND v.x > 10) SELECT n FROM q) AS t", "1"),
];

/// These need every row, or are an error although they could do without some.
const NEEDED: [&str; 29] = [
    "SELECT count(*) FROM r",
    "SELECT count(*) FROM r, v",
    "SELECT x, (SELECT count(*) FROM r) FROM v",
    "SELECT CASE WHEN x > 1 THEN (SELECT count(*) FROM r) ELSE 0 END FROM v",
    "SELECT count(*) FROM v LEFT JOIN r ON x > 1",
    "SELECT coalesce(nullif(x, 1), (SELECT count(*) FROM r)) FROM v",
    "SELECT x, (SELECT count(*) + x FROM r) FROM v",
    "SELECT x FROM v WHERE x < (SELECT count(*) FROM r)",
    "SELECT x FROM v ORDER BY x + (SELECT count(*) FROM r)",
    "SELECT * FROM (VALUES ((SELECT count(*) FROM r)), (5)) AS w (y)",
    "SELECT count(*) FROM r, (SELECT n FROM s WHERE n > 2) AS e",
    "SELECT count(*) FROM v FULL JOIN (SELECT 1 AS y FROM r) AS q ON x = y",
    "SELECT sum(c) FROM (SELECT x, count(*) AS c FROM r, v WHERE x > 1 GROUP BY x) AS q",
    "SELECT x FROM v, (SELECT count(*) AS c FROM r) AS q WHERE CASE WHEN x > 1 THEN c > 7 ELSE true END",
    // Every outer row has a match in `v`.
    "SELECT x, (SELECT count(*) FROM r, v AS w WHERE w.x = v.x) FROM v",
    "SELECT count(*) FROM r, v WHERE NOT EXISTS (SELECT * FROM v AS w WHERE w.x < v.x)",
    "SELECT x FROM v WHERE (SELECT count(*) FROM r) IS NULL",
    // As the key of a join.
    "SELECT count(*) FROM v JOIN (SELECT count(*) AS c FROM r) AS q ON x = c",
    "SELECT count(c) FROM v LEFT JOIN (SELECT count(*) AS c FROM r) AS q ON x = c",
    "SELECT count(*) FROM v WHERE x IN (SELECT count(*) FROM r)",
    "SELECT count(*) FROM v WHERE x NOT IN (SELECT count(*) FROM r)",
    // Only the later rounds need `r`.
    "SELECT count(*) FROM (WITH RECURSIVE q (n) AS (SELECT 1 UNION ALL SELECT q.n + 1 FROM q LEFT JOIN r ON q.n > 3 WHERE q.n < 6) SELECT n FROM q) AS t",
    // Not every value has a match, or a row without one stays.
    "SELECT x FROM v WHERE x IN (SELECT n FROM r)",
    "SELECT count(*) FROM (SELECT v.x AS y FROM r LEFT JOIN v ON v.x > 1) AS p WHERE y > 0",
    "SELECT count(*) FROM (SELECT v.x AS y FROM r LEFT JOIN v ON v.x > 5) AS p WHERE y > 0 OR y IS NULL",
    "SELECT count(*) FROM r WHERE n IN (SELECT 1 FROM r)",
    "SELECT max(x) FROM v, r",
    // There could be a result for these, but it wouldn't be the one of a single row.
    "SELECT count(*) FROM (SELECT count(*) AS c FROM r, v GROUP BY x) AS q",
    "SELECT count(*) FROM (SELECT count(*) AS c FROM r GROUP BY GROUPING SETS ((), ())) AS q",
];

/// All rows in order, as in `1,true|2,NULL`.
fn as_text(result: &runtime::QueryResult) -> String {
    let mut rows: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(",")).collect();
    rows.sort();
    rows.join("|")
}

#[test]
fn endless_but_not_needed() {
    for first_rounds in [None, Some(2)] {
        let engine = Engine::new(Options { threads: 2, query_memory: 100 << 20, optimizer: OptimizerOptions { first_rounds, ..Default::default() }, ..Default::default() });
        for (select, expected) in NOT_NEEDED {
            let result = run(&engine, &format!("{ENDLESS} {select}")).unwrap_or_else(|error| panic!("{select}: {error}"));
            assert_eq!(as_text(&result), expected, "{select}");
        }
        for select in NEEDED {
            let result = run(&engine, &format!("{ENDLESS} {select}"));
            assert!(matches!(result, Err(runtime::Error::Compiler(Error::Endless))), "{select}: {:?}", result.map(|result| as_text(&result)));
        }
    }
}

/// A value that needs all rows isn't null, and it isn't anything else either, wherever it's used.
#[test]
fn values_without_an_end() {
    let engine = Engine::new(Options { threads: 2, ..Default::default() });
    for (value, other) in [("count(*)", "5"), ("count(*)::INTEGER", "5"), ("avg(1)", "5.5::DOUBLE"), ("sum(1.5)", "5.5"), ("count(*) > 5", "true"), ("DATE '2020-01-01' + count(*)::INTEGER", "DATE '2021-01-01'"),
        ("'text ' || count(*)", "'text 5'"), ("array_agg(1)", "[1]")] {
        let value = format!("(SELECT {value} FROM r)");
        let mut conditions = ["{} < {}", "{} = {}", "NOT ({} >= {})", "coalesce({}, {}) IS NOT NULL"].map(|condition| condition.replacen("{}", &value, 1).replacen("{}", other, 1)).to_vec();
        conditions.extend([format!("{value} IS NULL"), format!("{value} IS NOT NULL")]);
        if value.contains("text") {
            conditions.extend([format!("{value} LIKE '%5'"), format!("length({value}) > 100")]);
        }
        for condition in conditions {
            for select in ["SELECT count(*) FROM v WHERE {}", "SELECT count(*) FROM v LEFT JOIN v AS w ON w.x = v.x + 5 WHERE {}", "SELECT count(*) FROM v JOIN v AS w ON w.x = v.x WHERE {}",
                "SELECT count(*) FROM v LEFT JOIN v AS w ON w.x = v.x AND {}", "SELECT x FROM v GROUP BY x HAVING {}", "SELECT {} FROM v", "SELECT CASE WHEN {} THEN x END FROM v"] {
                let select = select.replace("{}", &condition);
                let result = run(&engine, &format!("{ENDLESS} {select}"));
                assert!(matches!(result, Err(runtime::Error::Compiler(Error::Endless))), "{select}: {:?}", result.map(|result| as_text(&result)));
            }
        }
    }
}

/// The same with a recursion that has an end.
#[test]
fn not_endless() {
    let with_end = ENDLESS.replace("SELECT 1 FROM r)", "SELECT n + 1 FROM r WHERE n < 4)");
    let queries: Vec<String> = NOT_NEEDED.iter().map(|(select, _)| *select).chain(NEEDED).filter(|select| !select.contains("LIMIT 0")).map(|select| format!("{with_end} {select}")).collect();
    compare_fixed("not-endless", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Random queries that only count the rows of `r`, or look for one, in all kinds of joins and subqueries.
struct Counting<'a>(&'a mut Random);

impl Counting<'_> {
    /// Something for `FROM` with a column `x`.
    fn rows(&mut self, depth: usize) -> String {
        let number = self.0.below(12);
        if depth == 0 {
            let table = *self.0.pick(&["a", "b", "c", "d", "e"]);
            return if self.0.below(3) == 0 { format!("(SELECT {number} AS x FROM r)") } else { format!("(SELECT k AS x FROM {table} WHERE k > {number})") };
        }
        match self.0.below(9) {
            0 => format!("(SELECT count(*)::INTEGER AS x FROM {} AS p WHERE {})", self.rows(depth - 1), self.condition(depth - 1, "p.x")),
            1 => format!("(SELECT x FROM {} AS p UNION ALL SELECT x FROM {} AS q)", self.rows(depth - 1), self.rows(depth - 1)),
            2 => format!("(SELECT x FROM {} AS p GROUP BY x HAVING {})", self.rows(depth - 1), self.condition(depth - 1, "p.x")),
            3 | 4 => format!("(SELECT p.x FROM {} AS p WHERE {})", self.rows(depth - 1), self.condition(depth - 1, "p.x")),
            5 => format!("(SELECT {}::INTEGER AS x FROM {} AS p)", self.value(depth - 1, "p.x"), self.rows(depth - 1)),
            _ => {
                let (kind, column) = (*self.0.pick(&["JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"]), *self.0.pick(&["p.x", "q.x"]));
                // Full joins need an equality.
                let on = if kind == "FULL JOIN" || self.0.below(3) == 0 { "p.x = q.x".into() } else if self.0.below(3) == 0 { "true".into() } else { format!("{column} > {number}") };
                format!("(SELECT {column} FROM {} AS p {kind} {} AS q ON {on})", self.rows(depth - 1), self.rows(depth - 1))
            }
        }
    }

    fn condition(&mut self, depth: usize, column: &str) -> String {
        let number = self.0.below(12);
        match self.0.below(7) {
            0 => format!("{column} > {number}"),
            1 => format!("{column} > {number} AND {}", self.condition(depth.saturating_sub(1), column)),
            2 => format!("({column} < {number} OR {})", self.condition(depth.saturating_sub(1), column)),
            3 => format!("{}EXISTS (SELECT * FROM {} AS w WHERE w.x > {number} OR {column} > {number})", self.0.pick(&["", "NOT "]), self.rows(depth.saturating_sub(1))),
            4 => format!("{column} IN (SELECT w.x FROM {} AS w)", self.rows(depth.saturating_sub(1))),
            _ => format!("{column} < {}", self.value(depth.saturating_sub(1), column)),
        }
    }

    fn value(&mut self, depth: usize, column: &str) -> String {
        let (number, rows) = (self.0.below(12), self.rows(depth));
        match self.0.below(4) {
            0 => format!("(SELECT count(*) FROM {rows} AS w)"),
            1 => format!("(SELECT count(*) FROM {rows} AS w WHERE {column} > {number})"),
            2 => format!("CASE WHEN {column} > {number} THEN (SELECT count(*) + {column} FROM {rows} AS w) ELSE 3 END"),
            _ => format!("coalesce({column}, (SELECT max(w.x) FROM {rows} AS w))"),
        }
    }
}

/// The first column of these tables, for a statement that needs nothing else.
fn as_values(tables: &[Vec<TestColumn>]) -> String {
    let value = |value: &Option<i64>| value.map_or("NULL::INTEGER".into(), |value| value.to_string());
    let rows = |column: &TestColumn| [None].iter().chain(&column.values).map(|number| format!("({})", value(number))).collect::<Vec<_>>().join(", ");
    TABLES.iter().zip(tables).map(|(name, columns)| format!(", {name} (k) AS (SELECT * FROM (VALUES {}) AS q (k) OFFSET 1)", rows(&columns[0]))).collect()
}

/// If a result doesn't need all rows of a recursion without an end, it's the same with many of them. If it's also the same with none and with one, the error may be wrong,
/// but that isn't certain. So this only prints these queries, to try them in PostgreSQL.
#[test]
fn random_and_endless() {
    let (mut results, mut errors, mut others, mut suspicious) = (0, 0, 0, vec![]);
    for seed in random::seeds("SUBQUERY_SEED", "SUBQUERY_SETS", 4) {
        let mut random = Random(seed);
        let tables = random_tables(&mut random);
        let mut engine = Engine::new(Options { threads: 2, query_memory: 4 << 20, ..Default::default() });
        TABLES.iter().zip(&tables).for_each(|(name, columns)| engine.add(*name, table(columns)));
        engine.add("many", MemoryTable::new(vec![("i".into(), MemoryColumn::int64(&(0..100).collect::<Vec<_>>()))]));
        for _ in 0..150 {
            let depth = 1 + random.below(3);
            let select = format!("SELECT count(*), sum(x), min(x), max(x) FROM {} AS t", Counting(&mut random).rows(depth));
            if !select.contains("FROM r)") {
                continue;
            }
            let with_rows = |rows: usize| run(&engine, &format!("WITH r (n) AS (SELECT 1 FROM many WHERE i < {rows}) {select}")).map(|result| as_text(&result));
            // With 50 rows, some have too many pairs.
            let (Ok(few), Ok(many)) = (with_rows(50), with_rows(51)) else { continue };
            match run(&engine, &format!("WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT 1 FROM r) {select}")) {
                Ok(result) => {
                    results += 1;
                    let result = as_text(&result);
                    assert!(result == few && result == many, "seed {seed}: {result} instead of {few} and {many} with 50 and 51 rows: {select}");
                }
                Err(runtime::Error::Compiler(Error::Endless)) => {
                    errors += 1;
                    if few == many && [0, 1].iter().all(|rows| with_rows(*rows).is_ok_and(|result| result == few)) {
                        suspicious.push(format!("WITH RECURSIVE r (n) AS (SELECT 1 UNION ALL SELECT 1 FROM r){} {select}", as_values(&tables)));
                    }
                }
                Err(_) => others += 1,
            }
        }
    }
    println!("{results} have a result, {errors} never end, {others} fail in another way, and {} of these errors may be wrong:\n{}", suspicious.len(), suspicious.join("\n"));
    assert!(results > 20 && errors > 20);
}
