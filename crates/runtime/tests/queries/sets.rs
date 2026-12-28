//! `UNION`, `INTERSECT` and `EXCEPT`. Random ones, also within each other and other queries, are among the [`subqueries`].
//!
//! [`subqueries`]: super::subqueries

use crate::{common::*, subqueries::compare_fixed};
use compiler::Error;
use runtime::{Engine, MemoryColumn, MemoryTable, Options, Type};
use std::time::{Duration, Instant};

#[test]
fn on_their_own() {
    compare_fixed("sets", &[
        "SELECT k FROM a UNION ALL SELECT k FROM b",
        "SELECT k FROM a UNION SELECT k FROM b",
        "SELECT k FROM a INTERSECT SELECT k FROM b",
        "SELECT k FROM a EXCEPT SELECT k FROM b",
        "SELECT k FROM a INTERSECT ALL SELECT k FROM b",
        "SELECT k FROM a EXCEPT ALL SELECT k FROM b",
        // Several columns, text, and a table that comes twice.
        "SELECT k, s FROM a UNION SELECT m, s FROM b",
        "SELECT s, day, money FROM a INTERSECT SELECT s, day, money FROM a WHERE x > 5",
        "SELECT * FROM a EXCEPT SELECT * FROM a WHERE k IS NULL OR s = 'x'",
        "SELECT s, m FROM a INTERSECT ALL SELECT s, k FROM a",
        "SELECT s, m FROM a EXCEPT ALL SELECT s, k FROM b",
        // `INTERSECT` comes first, and the others go from left to right.
        "SELECT k FROM a UNION SELECT k FROM b INTERSECT SELECT m FROM c",
        "SELECT k FROM a INTERSECT SELECT k FROM b UNION ALL SELECT m FROM c",
        "SELECT k FROM a EXCEPT SELECT k FROM b UNION SELECT m FROM c",
        "SELECT k FROM a UNION ALL SELECT k FROM b EXCEPT SELECT m FROM c",
        "SELECT k FROM a UNION SELECT k FROM b UNION ALL SELECT m FROM c",
        "SELECT k FROM a UNION ALL SELECT k FROM b UNION SELECT m FROM c",
        "SELECT k FROM a EXCEPT ALL SELECT k FROM b EXCEPT ALL SELECT m FROM c",
        "SELECT k FROM a EXCEPT ALL SELECT k FROM b EXCEPT SELECT m FROM c",
        // Unless there are brackets.
        "(SELECT k FROM a UNION SELECT k FROM b) INTERSECT SELECT m FROM c",
        "SELECT k FROM a EXCEPT (SELECT k FROM b EXCEPT SELECT m FROM c)",
        "SELECT k FROM a UNION ALL (SELECT k FROM b UNION SELECT m FROM c)",
        "((SELECT k FROM a) UNION ALL ((SELECT k FROM b)))",
        // The order and the limit are for everything, or for one side.
        "SELECT k, id FROM a UNION ALL SELECT m, id FROM b ORDER BY k, id LIMIT 7",
        "SELECT k, id FROM a UNION ALL SELECT m, id + 1000 FROM b ORDER BY id + k DESC, 2 LIMIT 7 OFFSET 3",
        "SELECT k, id FROM a UNION ALL (SELECT m, id FROM b ORDER BY id LIMIT 3)",
        "(SELECT k, id FROM a ORDER BY id DESC LIMIT 3) UNION ALL (SELECT m, id FROM b ORDER BY id LIMIT 3 OFFSET 1) ORDER BY 1, 2 LIMIT 4",
        "SELECT k FROM a UNION ALL (SELECT m FROM b LIMIT 0)",
        "(SELECT k FROM a LIMIT 0) UNION (SELECT m FROM b LIMIT 0)",
        "SELECT k FROM a EXCEPT (SELECT m FROM b LIMIT 0)",
        "(SELECT id FROM a ORDER BY id LIMIT 10) INTERSECT ALL (SELECT id FROM b ORDER BY id LIMIT 5)",
        // Sides of all kinds.
        "SELECT k, count(*) FROM a GROUP BY k UNION ALL SELECT DISTINCT m, 5 FROM b",
        "SELECT count(*) FROM a UNION SELECT max(x) FROM b UNION SELECT 42",
        "SELECT a.k, b.x FROM a JOIN b USING (k) UNION SELECT a.k, b.x FROM a LEFT JOIN b ON a.id = b.id",
        "VALUES (1, 'a'), (2, 'b') UNION ALL VALUES (1, 'a') UNION ALL SELECT k, s FROM a",
        "VALUES (1), (1), (NULL) EXCEPT ALL SELECT k FROM a",
        "SELECT 1 UNION ALL SELECT 1",
        "SELECT 1 EXCEPT SELECT 1",
    ]);
}

#[test]
fn within_others() {
    compare_fixed("within", &[
        "SELECT k, count(*), sum(x) FROM (SELECT k, x FROM a WHERE x > 5 UNION ALL SELECT m, y * 2 FROM b) AS t GROUP BY k",
        "SELECT count(*) FROM (SELECT k FROM a UNION SELECT k FROM b) AS t",
        "SELECT count(*) FROM (SELECT k, s FROM a UNION ALL SELECT k, s FROM b) AS t",
        // Here, a table only has to have a match, and the condition still says that something isn't null.
        "SELECT b.s FROM a JOIN b ON a.k = b.k WHERE b.s = b.s UNION SELECT 'x' FROM c",
        "SELECT DISTINCT b.x, b.s FROM a JOIN b ON a.x < b.x WHERE b.s = b.s AND length(b.s) = length(b.s)",
        "SELECT s FROM (SELECT k, s, id FROM a UNION ALL SELECT k, s, id FROM b) AS t (key, s, n) WHERE key > 3 AND n < 50",
        "SELECT c.id, t.x FROM c JOIN (SELECT k, x FROM a UNION ALL SELECT m, x FROM b) AS t ON t.k = c.k WHERE t.x > 3",
        "SELECT c.id, t.x FROM c LEFT JOIN (SELECT k, x FROM a EXCEPT SELECT m, x FROM b) AS t ON t.k = c.k",
        // It runs once, and is used several times.
        "WITH t AS (SELECT k, x FROM a UNION ALL SELECT m, x FROM b) SELECT * FROM t WHERE x = (SELECT max(x) FROM t)",
        "WITH t AS (SELECT k, x FROM a UNION SELECT m, x FROM b) SELECT p.k, count(*) FROM t AS p JOIN t AS q ON p.k = q.k GROUP BY p.k",
        "WITH t (n) AS (SELECT k FROM a UNION ALL SELECT m FROM b), u AS (SELECT n FROM t EXCEPT SELECT 3) SELECT n FROM u UNION ALL SELECT n FROM t",
        "SELECT k FROM a UNION ALL (WITH t AS (SELECT m FROM b) SELECT m FROM t UNION SELECT m + 1 FROM t)",
        // In expressions.
        "SELECT id FROM a WHERE k IN (SELECT k FROM b UNION SELECT m FROM c)",
        "SELECT id FROM a WHERE k NOT IN (SELECT k FROM b WHERE k IS NOT NULL EXCEPT SELECT m FROM c)",
        "SELECT id, (SELECT k FROM b WHERE id = 0 UNION SELECT k FROM b WHERE id = 0) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT k FROM b INTERSECT SELECT x FROM c)",
        "SELECT id FROM a WHERE x > ALL (SELECT x FROM b WHERE x < 0 UNION ALL SELECT k FROM c)",
        // With names of the query around it, on both sides or just on one of them.
        "SELECT id, (SELECT sum(x) FROM (SELECT x FROM b WHERE b.k = a.k UNION ALL SELECT x FROM c WHERE c.m = a.m) AS t) FROM a",
        "SELECT id, (SELECT count(*) FROM (SELECT x FROM b WHERE b.k = a.k UNION SELECT x FROM c) AS t) FROM a",
        "SELECT id FROM a WHERE x IN (SELECT x FROM b EXCEPT SELECT x FROM c WHERE c.k = a.k)",
        "SELECT id FROM a WHERE EXISTS (SELECT x FROM b WHERE b.k = a.k INTERSECT SELECT x FROM c WHERE c.m < a.m)",
        "SELECT id FROM a WHERE NOT EXISTS (SELECT k, m FROM b WHERE b.x = a.x UNION ALL SELECT k, m FROM c WHERE c.x = a.x)",
        "SELECT a.id, t.x FROM a, LATERAL (SELECT x FROM b WHERE b.k = a.k UNION ALL SELECT a.x) AS t",
        "SELECT a.id, t.x FROM a LEFT JOIN LATERAL (SELECT x FROM b WHERE b.k = a.k EXCEPT ALL SELECT k FROM c WHERE c.k < a.k) AS t ON true",
        // One side always has a row.
        "SELECT id, (SELECT max(n) FROM (SELECT count(*) AS n FROM b WHERE b.k = a.k UNION ALL SELECT sum(x) FROM c WHERE c.k = a.k) AS t) FROM a",
        "SELECT a.id, t.n FROM a, LATERAL (SELECT count(*) AS n FROM b WHERE b.k = a.k UNION ALL SELECT max(x) FROM c WHERE c.k = a.k) AS t",
        "SELECT a.id, t.x FROM a, LATERAL ((SELECT x FROM b WHERE b.k = a.k ORDER BY x, id LIMIT 2) UNION ALL (SELECT x FROM c WHERE c.k = a.k ORDER BY x DESC, id LIMIT 1)) AS t",
        // An aggregate that belongs to the query around it.
        "SELECT k, (SELECT count(*) FROM (SELECT x FROM b WHERE b.x < max(a.x) UNION ALL SELECT x FROM c WHERE c.x > a.k) AS t) FROM a GROUP BY k",
        "SELECT k, (SELECT max(n) FROM (SELECT max(b.x) + max(a.x) AS n FROM b UNION SELECT min(a.x)) AS t) FROM a GROUP BY k",
    ]);
}

/// The rows of a `UNION ALL` aren't stored if it's joined, so its sides are read by whatever needs them.
#[test]
fn in_joins() {
    let union = |sides: &str| format!("({}) AS u", sides.replace(" + ", " UNION ALL "));
    // Constants, nulls, other types, and text that's made for each row.
    let mixed = union("SELECT k, x, s, 'left' AS side, id FROM a + SELECT m, NULL, upper(s), 'right', id * 2 FROM b + SELECT 3, k, 'x', NULL, 7 FROM c WHERE id < 20");
    let filtered = union("SELECT k, x, id FROM a WHERE x > 5 AND s <> 'x' + (SELECT m, y, id FROM b WHERE y > 10 ORDER BY id LIMIT 30) + SELECT k, count(*), min(id) FROM c GROUP BY k");
    let nested = "(SELECT k + 1 AS k, x, id FROM (SELECT k, x, id FROM a UNION ALL SELECT m, x, id FROM b WHERE x < 20) AS t WHERE x > 0 UNION ALL SELECT k, x, id FROM c) AS u";
    // Functions of text, whose results are stored with fewer bits than these types have.
    let lengths = union("SELECT length(s) AS n, strpos(s, 'o') AS o, s LIKE '%t%' AS b, id FROM a + SELECT x, y, x > 5, id FROM b + SELECT length(upper(s) || 'a'), length(s), NULL, id * 2 FROM c WHERE k > 2");
    let json = union("SELECT k, '{\"a\": 5, \"b\": \"one\"}'::JSON AS j FROM a + SELECT m, ('{\"a\": ' || id || ', \"b\": \"' || k || '\"}')::JSON FROM b");
    let mut queries = vec![
        format!("SELECT d.id, u.x, u.s, u.side FROM d JOIN {mixed} ON u.k = d.k"),
        format!("SELECT d.id, u.id FROM d JOIN {mixed} ON u.k = d.k WHERE u.side = 'right' AND length(u.s) > 1"),
        format!("SELECT u.side, count(*), count(u.x), max(u.s) FROM d JOIN {mixed} ON u.k = d.k AND u.x < d.x GROUP BY u.side"),
        format!("SELECT d.id, u.s FROM d JOIN {mixed} ON u.s = d.s AND u.side IS NOT NULL"),
        format!("SELECT count(*), sum(u.x) FROM d JOIN {mixed} ON upper(u.side) = upper(d.s) OR u.k = d.m"),
        format!("SELECT d.id, u.n, u.o, u.b, u.id FROM d JOIN {lengths} ON u.n = d.k"),
        format!("SELECT d.id, u.n, u.o, u.b, u.id FROM {lengths} LEFT JOIN d ON u.o = d.k AND u.b"),
        format!("SELECT u.n, u.o, u.b, u.id FROM {lengths} WHERE u.n IN (SELECT k FROM d) OR u.o NOT IN (SELECT id FROM d)"),
        format!("SELECT d.k, u.j->>'a', u.j->>'b' FROM d JOIN {json} ON u.k = d.k WHERE (u.j->>'a')::INTEGER > 3"),
        // Functions of text that's calculated: some find nothing, and others return a number and whether something is wrong.
        format!("SELECT d.k, u.j->>'c', u.j->'a', length(u.j->>'b') FROM d JOIN {json} ON u.k = d.k WHERE u.j->>'d' IS NULL"),
        "SELECT d.k, u.n::INTEGER, TRY_CAST(u.s AS INTEGER), length(u.s) FROM d JOIN (SELECT k, '12' AS n, 'no' AS s FROM a UNION ALL SELECT m, '7', NULL FROM b UNION ALL SELECT k, '5', '6' FROM c) AS u ON u.k = d.k".into(),
        // If everything else has a single row, only the union is left.
        format!("SELECT u.id, u.s, u.x - m.x FROM {mixed}, (SELECT avg(x) AS x, min(k) AS k FROM d) AS m WHERE u.x > m.x OR u.k = m.k"),
        format!("SELECT u.side, count(*), max(u.x) FROM {mixed}, (SELECT avg(x) AS x FROM d) AS m WHERE u.x < m.x GROUP BY u.side"),
        // The same rows twice, and several unions.
        format!("SELECT count(*), sum(u.id) FROM {nested} JOIN {} ON v.k = u.k", filtered.replace("AS u", "AS v")),
        format!("WITH t AS (SELECT k, x FROM a UNION ALL SELECT m, x FROM b) SELECT p.k, count(*) FROM t AS p JOIN t AS q ON p.k = q.k AND p.x < q.x GROUP BY p.k"),
        format!("SELECT d.id FROM d JOIN {filtered} ON u.k = d.k ORDER BY d.id, u.id LIMIT 5"),
    ];
    for kind in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN", "SEMI JOIN", "ANTI JOIN"] {
        for union in [&mixed, &filtered, nested] {
            let value = if kind.starts_with("SEMI") || kind.starts_with("ANTI") { "d.x" } else { "u.x" };
            queries.push(format!("SELECT count(*), sum({value}), sum(d.id) FROM d {kind} {union} ON u.k = d.k AND u.id > d.m"));
            queries.push(format!("SELECT count(*), sum(u.x), min(u.id) FROM {union} {kind} d ON u.k = d.k"));
        }
    }
    compare_fixed("unions-in-joins", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

/// Whatever fails in a side fails for all of its rows, as if they were stored first, but not if the filter of the side rules them out.
#[test]
fn sides_that_fail_in_joins() {
    for threads in [1, 3] {
        let mut engine = Engine::new(Options { threads, ..Default::default() });
        let numbers = |rows: i64| MemoryColumn::int64(&(0..rows).collect::<Vec<_>>());
        engine.add("t", MemoryTable::new(vec![("x".into(), numbers(100_000))]));
        engine.add("few", MemoryTable::new(vec![("x".into(), numbers(10))]));
        let count = |side: &str| engine.query(&format!("SELECT count(*), sum(u.y) FROM few JOIN (SELECT x, x AS y FROM t UNION ALL {side}) AS u ON few.x = u.x")).map(|result| rows(&result));
        assert_eq!(count("SELECT x, 10 // (x + 1) FROM t").unwrap(), [[Some(20), Some(45 + 27)]]);
        assert_eq!(count("SELECT x, 10 // (x - 5) FROM t WHERE x <> 5").unwrap()[0][0], Some(19));
        for side in ["SELECT x, 10 // (x - 5) FROM t", "SELECT x, 10 // (x - 50000) FROM t", "SELECT x, x FROM t WHERE 10 // (x - 50000) < 3"] {
            assert!(matches!(count(side), Err(runtime::Error::Compiler(Error::DivisionByZero))), "{side}");
        }
    }
}

/// In every batch, other rows of a calculated column are null.
#[test]
fn nulls_of_calculated_columns_in_joins() {
    const ROWS: i64 = 100_000;
    let has_value = |x: &i64| x % 2 == x / 2048 % 2;
    for threads in [1, 3] {
        let mut engine = Engine::new(Options { threads, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&(0..ROWS).collect::<Vec<_>>()))]));
        let side = "SELECT x, CASE WHEN x % 2 = x // 2048 % 2 THEN x + 1 END AS y FROM t";
        let sum: i64 = (0..ROWS).filter(has_value).map(|x| x + 1).sum();
        for (other, count, total) in [("SELECT x, x FROM t", ROWS, ROWS * (ROWS - 1) / 2), ("SELECT x, NULL FROM t", 0, 0)] {
            let sql = format!("SELECT count(*), count(u.y), sum(u.y) FROM t JOIN ({side} UNION ALL {other}) AS u ON t.x = u.x");
            let with_value = (0..ROWS).filter(has_value).count() as i64;
            assert_eq!(rows(&engine.query(&sql).unwrap()), [[2 * ROWS, with_value + count, sum + total].map(|number| Some(number as i128))]);
        }
    }
}

/// Rows from several morsels of each side, where a limit needs some of the second one as well.
#[test]
fn limits_over_unions_in_joins() {
    const ROWS: usize = 300_000;
    for threads in [1, 3] {
        let mut engine = Engine::new(Options { threads, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&(0..ROWS as i64).collect::<Vec<_>>()))]));
        let union = "(SELECT x, 1 AS side FROM t UNION ALL SELECT x, 2 FROM t) AS u";
        for limit in [10, ROWS / 2, ROWS + 5, ROWS + ROWS / 2, 3 * ROWS] {
            let run = |from: &str| rows(&engine.query(&format!("SELECT u.side, u.x FROM {from} LIMIT {limit}")).unwrap());
            let mut joined = run(&format!("t JOIN {union} ON t.x = u.x"));
            joined.sort_unstable();
            joined.dedup();
            assert_eq!(joined.len(), limit.min(2 * ROWS), "{threads} threads, {limit} rows");
            // Only the union is left of this one, because the other table has a single row. So it comes in the order of its sides.
            let first = run(&format!("{union}, (SELECT min(x) - 1 AS x FROM t) AS m WHERE u.x > m.x"));
            let expected = (0..limit.min(2 * ROWS)).map(|row| vec![Some(1 + (row / ROWS) as i128), Some((row % ROWS) as i128)]);
            assert!(first.into_iter().eq(expected), "{threads} threads, {limit} rows");
        }
    }
}

#[test]
fn names_and_types() {
    compare_fixed("types", &[
        // The first side decides about names.
        "SELECT n FROM (SELECT k AS n FROM a UNION ALL SELECT m FROM b) AS t WHERE n > 3",
        "SELECT k AS n FROM a UNION SELECT m FROM b ORDER BY n",
        "SELECT k, x FROM a UNION ALL BY NAME SELECT x, m, k FROM b",
        "SELECT k, x FROM a UNION BY NAME SELECT s, X FROM b",
        "SELECT k AS u FROM a UNION BY NAME SELECT m AS v FROM b UNION ALL BY NAME SELECT 5 AS u, s FROM c",
        // Types of both sides.
        "SELECT k FROM a UNION SELECT y FROM b",
        "SELECT x FROM a UNION SELECT money FROM b",
        "SELECT money FROM a INTERSECT SELECT x FROM b",
        "SELECT money FROM a UNION ALL SELECT CAST(x AS DECIMAL(12, 4)) FROM b",
        "SELECT money FROM a EXCEPT SELECT CAST(x AS DOUBLE) FROM b",
        "SELECT y FROM a UNION ALL SELECT CAST(x AS FLOAT) FROM b",
        "SELECT day FROM a UNION SELECT CAST(day AS TIMESTAMP) FROM b",
        "SELECT x FROM a UNION ALL SELECT s FROM b",
        "SELECT money FROM a UNION SELECT s FROM b",
        "SELECT s FROM a UNION SELECT day FROM b UNION SELECT x > 3 FROM c",
        // Without brackets, each side becomes text on its own.
        "SELECT x FROM a UNION ALL SELECT money FROM b UNION ALL SELECT s FROM c",
        "SELECT x FROM a UNION SELECT money FROM b UNION SELECT s FROM c",
        "(SELECT x FROM a UNION ALL SELECT money FROM b) UNION ALL SELECT s FROM c",
        "SELECT x FROM a UNION SELECT money FROM b UNION ALL SELECT s FROM c",
        "SELECT s FROM a UNION ALL (SELECT x FROM b UNION ALL SELECT money FROM c)",
        // Without values, or with only nulls.
        "SELECT NULL AS n UNION ALL SELECT s FROM a",
        "SELECT day FROM a UNION SELECT NULL",
        "SELECT NULL AS n UNION SELECT NULL",
        "SELECT k, NULL AS x, s FROM a UNION ALL SELECT NULL, x, NULL FROM b",
        "SELECT sum(n) FROM (SELECT x AS n FROM a WHERE x > 1000 UNION ALL SELECT NULL UNION ALL SELECT k FROM b) AS t",
        // The rows of an empty side can't narrow down anything.
        "SELECT n, count(*) FROM (SELECT k AS n FROM a WHERE k > 1000 UNION ALL SELECT x FROM b) AS t GROUP BY n",
        "SELECT x FROM a WHERE x > 1000 INTERSECT SELECT x FROM b",
        "SELECT x FROM a EXCEPT SELECT x FROM b WHERE x > 1000",
    ]);
}

/// What's known about the columns of one side says nothing about the other one: how large they are, whether they can be null, and which
/// unusual floats there are.
#[test]
fn sides_that_are_very_different() {
    let mut random = Random(5);
    let rows = 5_000;
    let columns = |name: &str, random: &mut Random| {
        let mut column = |ty: Type, nullable: bool, value: &dyn Fn(&mut Random) -> i64| {
            let values: Vec<Option<i64>> = (0..rows).map(|_| (!nullable || random.below(10) > 0).then(|| value(random))).collect();
            (ty, nullable, values)
        };
        let floats = [f64::NAN, -f64::NAN, 0.0, -0.0, f64::INFINITY, 1.5, -1e300, 3.0];
        let columns = match name {
            "small" => [column(Type::Int64, false, &|random| random.below(5) as i64), column(Type::Int64, false, &|random| random.below(3) as i64 + 100), column(Type::Float64, false, &|random| (random.below(4) as f64).to_bits() as i64)],
            "large" => [
                column(Type::Int64, false, &|random| if random.below(2) == 0 { random.next() as i64 >> 2 } else { random.below(8) as i64 }),
                column(Type::Int64, true, &|random| -(random.below(5) as i64) << 40),
                column(Type::Float64, true, &|random| random.pick(&floats).to_bits() as i64),
            ],
            "nulls" => [Type::Int64, Type::Int64, Type::Float64].map(|ty| (ty, true, vec![None; 100])),
            _ => [Type::Int64, Type::Int64, Type::Float64].map(|ty| (ty, true, vec![])),
        };
        columns.into_iter().zip(["p", "q", "f"]).map(|((ty, nullable, values), name)| TestColumn::new(name, ty, values, nullable)).collect::<Vec<_>>()
    };
    let names = ["small", "large", "nulls", "nothing"];
    let tables: Vec<Vec<TestColumn>> = names.iter().map(|name| columns(name, &mut random)).collect();
    let directory = Directory::new("sets-different");
    let setup: String = names.iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let mut queries = vec![];
    for (i, left) in names.iter().enumerate() {
        for right in names.iter().skip(i).chain(&names[..i]) {
            for op in ["UNION ALL", "UNION", "INTERSECT", "INTERSECT ALL", "EXCEPT", "EXCEPT ALL"] {
                queries.push(format!("SELECT p, f FROM {left} {op} SELECT p, f FROM {right}"));
            }
            let both = format!("(SELECT p, q, f FROM {left} UNION ALL SELECT q, p, f FROM {right}) AS t");
            queries.push(format!("SELECT q, count(*), count(p), min(p), max(p), max(f) FROM {both} GROUP BY q"));
            queries.push(format!("SELECT p % 7, f, count(q), min(q) FROM {both} WHERE p < 1000 GROUP BY 1, 2"));
            queries.push(format!("SELECT count(*), count(p), min(p), max(q), min(f) FROM {both}"));
            queries.push(format!("SELECT p, q FROM {both} ORDER BY p DESC, q LIMIT 100"));
            queries.push(format!("SELECT count(DISTINCT p), count(DISTINCT f) FROM {both}"));
        }
    }
    for (engine_name, mut engine) in grouping_engines() {
        names.iter().zip(&tables).for_each(|(name, columns)| engine.add(*name, crate::memory::table(columns)));
        for (query, expected) in queries.iter().zip(expected(&setup, &queries)) {
            check(&format!("{query} -- {engine_name}"), engine.query(query), &expected);
        }
    }
}

/// Without `ORDER BY`, the rows of the first side come first, and those of each side in their order.
#[test]
fn rows_stay_in_order() {
    let mut engine = Engine::new(Options { threads: 3, ..Default::default() });
    let numbers = |from: i64| MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&(from..from + 100_000).collect::<Vec<_>>()))]);
    engine.add("a", numbers(0));
    engine.add("b", numbers(1_000_000));
    let rows = |sql: &str| engine.query(sql).unwrap().rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string().parse().unwrap()).collect::<Vec<i64>>();
    let all: Vec<i64> = (0..100_000).chain(1_000_000..1_100_000).collect();
    assert_eq!(rows("SELECT x FROM a UNION ALL SELECT x FROM b"), all);
    assert_eq!(rows("SELECT x FROM a UNION ALL SELECT x FROM b LIMIT 1000 OFFSET 99500"), all[99_500..100_500]);
    assert_eq!(rows("SELECT x FROM a UNION ALL (SELECT x FROM b LIMIT 5) UNION ALL SELECT x FROM a"), [&all[..100_000], &all[100_000..100_005], &all[..100_000]].concat());
    let some: Vec<i64> = all.iter().filter(|x| *x % 7 == 0).copied().collect();
    assert_eq!(rows("SELECT x FROM (SELECT x FROM a UNION ALL SELECT x FROM b) AS t WHERE x % 7 = 0"), some);
    assert_eq!(rows("SELECT x FROM (SELECT x FROM a UNION ALL SELECT x FROM b) AS t WHERE x % 7 = 0 LIMIT 100 OFFSET 14250"), some[14_250..14_350]);
}

/// Row groups can be skipped if they can't have the best rows, but not if something could fail in any of the tables.
#[test]
fn skipped_rows_do_not_hide_failures() {
    let directory = Directory::new("sets-failures");
    let path = directory.0.join("t.parquet");
    duckdb(&format!("COPY (SELECT range AS x FROM range(20000)) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    let mut engine = Engine::new(Options { threads: 2, ..Default::default() });
    engine.add("t", engine.open(&[&path]).unwrap());
    let run = |sql: &str| engine.query(sql).map(|result| rows(&result));
    let best = |y: &str| format!("SELECT x, x AS y FROM t UNION ALL SELECT x, {y} FROM t ORDER BY x, y LIMIT 3");
    assert_eq!(run(&best("x + 1")).unwrap(), [[Some(0), Some(0)], [Some(0), Some(1)], [Some(1), Some(1)]]);
    // That's 0 in the last row.
    assert!(matches!(run(&best("10 // (x - 19999)")), Err(runtime::Error::Compiler(Error::DivisionByZero))));
    let last = "SELECT x FROM t WHERE 10 // (x - 19999) < 5 UNION ALL SELECT x FROM t ORDER BY x LIMIT 3";
    assert!(matches!(run(last), Err(runtime::Error::Compiler(Error::DivisionByZero))));
}

/// People generate such queries.
#[test]
fn many_sides() {
    let mut engine = Engine::new(Options { threads: 2, ..Default::default() });
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&(0..1000).collect::<Vec<_>>()))]));
    for (op, rows) in [("UNION ALL", 300), ("UNION", 102)] {
        for sides in [100, 1000] {
            let start = Instant::now();
            let sql = (0..sides).map(|i| format!("SELECT x + {i} AS x FROM t WHERE x < 3")).collect::<Vec<_>>().join(&format!(" {op} "));
            assert_eq!(engine.query(&sql).unwrap().rows.len(), if sides == 100 { rows } else if op == "UNION" { 1002 } else { 3000 });
            println!("{op}, {sides} sides: {:?}", start.elapsed());
            assert!(sides > 100 || start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
        }
    }
}

#[test]
fn what_is_not_possible() {
    let mut engine = Engine::new(Options::default());
    engine.add("t", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&[1, 2])), ("d".into(), MemoryColumn::typed(Type::Date, &[1, 2]))]));
    let error = |sql: &str| engine.query(sql).map(|result| result.rows.len()).unwrap_err();
    assert!(matches!(error("SELECT x, d FROM t UNION SELECT x FROM t"), runtime::Error::Compiler(Error::DifferentColumns(2, 1))));
    for sql in ["SELECT x FROM t UNION SELECT d FROM t", "SELECT x, d AS x FROM t UNION BY NAME SELECT x FROM t"] {
        assert!(matches!(error(sql), runtime::Error::Compiler(Error::Unsupported(_))), "{sql}");
    }
}
