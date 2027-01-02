//! `random()`, `uuid()` and samples. What they return is different each time, so the tests are about what has to be the same, what has to be different, and how often something comes.

use crate::common::*;
use runtime::{Cancel, Engine, Filtering, MemoryColumn, MemoryTable, Options};
use std::sync::LazyLock;

const ROWS: usize = 20_000;

/// The same 20,000 rows in each kind of table. All of them come twice, so only their numbers tell them apart.
struct Tables {
    directory: Directory,
}

impl Tables {
    fn new() -> Self {
        let directory = Directory::new("random-numbers");
        let path = directory.0.display();
        let rows = |from: usize, to: usize| format!("SELECT x // 2 AS id, x // 2 % 7 AS k, 'text ' || (x // 2 % 100) AS s, [1, 1] AS l FROM range({from}, {to}) AS t (x)");
        let (all, half) = (rows(0, ROWS), ROWS / 2);
        duckdb(&format!(
            "COPY ({all}) TO '{path}/t.parquet' (ROW_GROUP_SIZE 3000);
             COPY ({}) TO '{path}/half_1.parquet' (ROW_GROUP_SIZE 5000); COPY ({}) TO '{path}/half_2.parquet';
             COPY (SELECT * EXCLUDE l FROM ({all})) TO '{path}/t.csv'; COPY ({all}) TO '{path}/t.json'; COPY ({all}) TO '{path}/array.json' (FORMAT json, ARRAY true);
             COPY (SELECT * EXCLUDE l FROM ({all})) TO '{path}/u.csv.gz' (COMPRESSION gzip)",
            rows(0, half),
            rows(half, ROWS)
        ));
        Tables { directory }
    }

    fn names(&self) -> Vec<String> {
        let of_file = |name: &str| format!("'{}/{name}'", self.directory.0.display());
        [of_file("t.parquet"), of_file("half_?.parquet"), of_file("t.csv"), of_file("t.json"), of_file("array.json"), of_file("u.csv.gz"), "memory".into()].into()
    }

    /// An engine that has the one in memory as well.
    fn engine(&self, options: Options) -> Engine {
        let mut engine = make_engine(options);
        let ids: Vec<i64> = (0..ROWS as i64).map(|x| x / 2).collect();
        let texts: Vec<Option<String>> = ids.iter().map(|id| Some(format!("text {}", id % 100))).collect();
        let ks: Vec<i64> = ids.iter().map(|id| id % 7).collect();
        engine.add("memory", MemoryTable::new(vec![("id".into(), MemoryColumn::int64(&ids)), ("k".into(), MemoryColumn::int64(&ks)), ("s".into(), MemoryColumn::text(&texts))]));
        engine.add("one", MemoryTable::new(vec![("x".into(), MemoryColumn::int64(&[5]))]));
        engine
    }
}

static TABLES: LazyLock<Tables> = LazyLock::new(Tables::new);

/// The values of all rows, or the first error.
fn run(engine: &Engine, sql: &str) -> Result<String, String> {
    let mut all = vec![];
    let result = engine.run_all(sql, &Cancel::new(), |result| all.push(result));
    result.map_err(|error| error.to_string())?;
    let rows = all.last().expect("something returns rows").rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" "));
    Ok(rows.collect::<Vec<_>>().join("|"))
}

#[track_caller]
fn check(sql: &str, expected: &str) {
    assert_eq!(run(&TABLES.engine(options()), sql).as_deref(), Ok(expected), "{sql}");
}

#[track_caller]
fn check_error(sql: &str, expected: &str) {
    let result = run(&TABLES.engine(options()), sql);
    assert!(result.as_ref().is_err_and(|error| error.contains(expected)), "{sql}: {result:?}");
}

/// Checks that a query returns this many values, and that all of them are different.
#[track_caller]
fn check_different(sql: &str, rows: usize) {
    check(&format!("SELECT count(*), count(DISTINCT r), min(r) >= 0 AND max(r) < 1 FROM ({sql}) AS q"), &format!("{rows} {rows} true"));
}

#[test]
fn each_row_of_a_table_has_its_own() {
    for table in TABLES.names() {
        check_different(&format!("SELECT random() AS r FROM {table}"), ROWS);
        // Also if only some rows are read, or none of the other columns.
        check(&format!("SELECT count(*), count(DISTINCT r), count(DISTINCT id) FROM (SELECT id, s, random() AS r FROM {table} WHERE k = 3)"), "2858 2858 1429");
        check(&format!("SELECT count(DISTINCT uuid()), count(DISTINCT gen_random_uuid()), min(length(uuidv4()::VARCHAR)) FROM {table}"), &format!("{ROWS} {ROWS} 36"));
    }
}

/// All uses of a value are the same one, wherever the optimizer moves them.
#[test]
fn a_value_stays_the_same() {
    for table in TABLES.names() {
        for filtering in [Filtering::First, Filtering::Together, Filtering::Adaptive, Filtering::AnyOrder] {
            let engine = TABLES.engine(Options { filtering, ..options() });
            let check = |sql: String, expected: &str| assert_eq!(run(&engine, &sql).as_deref(), Ok(expected), "{sql}");
            // The filter and the result calculate it at different times, for all rows and for those that are left.
            check(format!("SELECT count(*) > 100, max(r) < 0.1 FROM (SELECT s, random() AS r FROM {table} WHERE k < 5) WHERE r < 0.1 AND s <> 'text 7'"), "true true");
            check(format!("SELECT bool_and(r < 0.01), bool_and(t = 'text ' || (id % 100)) FROM (SELECT id, s AS t, random() AS r FROM {table}) WHERE r < 0.01"), "true true");
            // A name from `WITH` has the same rows each time.
            let twice = "WITH q AS (SELECT id, k, random() AS r FROM {} WHERE random() < 0.2) SELECT count(*) > 1000, count(*) = (SELECT count(*) FROM q) FROM q AS a JOIN q AS b ON a.r = b.r AND a.id = b.id";
            check(twice.replace("{}", &table), "true true");
        }
    }
    check("SELECT count(*) FROM (SELECT random() AS r, r AS s, r + 0 AS t FROM memory) WHERE r <> s OR r <> t", "0");
    check("WITH q AS (SELECT id FROM memory ORDER BY random() LIMIT 100) SELECT (SELECT sum(id) FROM q) = (SELECT sum(id) FROM q)", "true");
    check("WITH q AS (SELECT DISTINCT k FROM memory), p AS (SELECT k, random() AS r FROM q) SELECT count(*) FROM p AS a JOIN p AS b USING (r)", "7");
    // What's written the same in `ORDER BY` or `GROUP BY` as in `SELECT` is the same call, as in PostgreSQL and DuckDB.
    check("SELECT count(*) FROM (SELECT r, lag(r) OVER () AS before FROM (SELECT random() AS r FROM memory ORDER BY random() LIMIT 500)) WHERE r < before", "0");
    check("SELECT sum(n), count(*) FROM (SELECT floor(random() * 4), count(*) AS n FROM memory GROUP BY floor(random() * 4))", "20000 4");
}

#[test]
fn calls_are_different() {
    check("SELECT count(*) FROM memory WHERE random() = random()", "0");
    check("SELECT random() = random(), uuid() = uuid(), (SELECT random()) = (SELECT random())", "false false false");
    check("SELECT sum(random()) = sum(random()) FROM memory", "false");
    check("SELECT count(*) FROM (SELECT random() AS r FROM memory UNION SELECT random() FROM memory)", "40000");
    check("SELECT count(*) FROM (SELECT * FROM (SELECT random() AS r FROM memory) INTERSECT SELECT random() FROM memory)", "0");
    // Each column has its own.
    check("SELECT count(*) FROM (SELECT COLUMNS('^k|^id') * 0 + random() FROM memory) WHERE id = k", "0");
    // Statements have other seeds.
    let engine = engine();
    assert_ne!(run(&engine, "SELECT random()"), run(&engine, "SELECT random()"));
    // As in the other engines, each use of a view makes new ones.
    check("CREATE VIEW v AS SELECT id, random() AS r FROM memory; SELECT count(*) FROM v AS a JOIN v AS b ON a.r = b.r", "0");
    check("CREATE VIEW v AS SELECT random() AS r; CREATE VIEW w AS SELECT * FROM v UNION ALL SELECT v.r FROM v; SELECT count(DISTINCT r) FROM (FROM w UNION ALL FROM w UNION ALL FROM v)", "5");
}

/// What tells the rows of subqueries, joins and groups apart.
#[test]
fn rows_that_are_not_from_a_table() {
    let few = |rows: usize| format!("(SELECT * FROM memory LIMIT {rows})");
    let sides = format!("SELECT k FROM {} UNION ALL (SELECT k FROM memory ORDER BY id LIMIT 5) UNION ALL SELECT DISTINCT k FROM memory UNION ALL VALUES (1), (1)", few(20));
    for (from, rows) in [
        (few(1000), 1000),
        ("(SELECT DISTINCT k FROM memory)".into(), 7),
        ("(SELECT DISTINCT ON (k) k, 1 AS one FROM memory)".into(), 7),
        ("(SELECT 1 AS x, count(*) FROM memory GROUP BY k)".into(), 7),
        ("(SELECT k, count(*) FROM memory GROUP BY ALL)".into(), 7),
        ("(SELECT 1 AS one, count(*) FROM memory GROUP BY GROUPING SETS ((k), (k % 2, k), ()))".into(), 15),
        ("(SELECT count(*) FROM memory)".into(), 1),
        ("(SELECT 1 AS one, row_number() OVER (ORDER BY id) > 0 AS yes FROM memory)".into(), ROWS),
        (format!("({sides})"), 34),
        ("(SELECT k FROM memory UNION SELECT 100)".into(), 8),
        ("(SELECT k FROM memory INTERSECT ALL SELECT k FROM memory)".into(), ROWS),
        ("(SELECT k FROM memory EXCEPT ALL SELECT 1)".into(), ROWS - 1),
        ("(SELECT unnest([1, 1, 1]) FROM memory)".into(), 3 * ROWS),
        ("(VALUES (1), (1), (1)) AS t (x)".into(), 3),
        ("one".into(), 1),
        (format!("{} AS a, one", few(20)), 20),
        ("generate_series(1, 1000)".into(), 1000),
        ("unnest([5, 5, 5]) AS u (x)".into(), 3),
        ("unnest([5, 5, 5]) WITH ORDINALITY AS u (x, place)".into(), 3),
        ("(VALUES ([1, 1]), ([1, 1])) AS t (l), unnest(t.l) AS u (x)".into(), 4),
        ("(VALUES ([1, 1]), ([])) AS t (l) LEFT JOIN unnest(t.l) AS u (x) ON true".into(), 3),
        (format!("{} AS a, {} AS b", few(20), few(30)), 600),
        (format!("{} AS a LEFT JOIN {} AS b ON a.id = b.id AND b.id < 3", few(20), few(30)), 26),
        (format!("{} AS a FULL JOIN {} AS b ON a.id = b.id + 5", few(20), few(30)), 50),
        (format!("({} AS a JOIN {} AS b USING (id)) AS j", few(20), few(30)), 40),
        (format!("memory AS a SEMI JOIN {} AS b ON a.id = b.id", few(10)), 10),
        (format!("{} AS a, LATERAL (SELECT 1 FROM memory AS b WHERE b.id = a.id) AS q", few(20)), 40),
        (format!("{} AS a, LATERAL (SELECT sum(k) FROM memory AS b WHERE b.id = a.id) AS q", few(20)), 20),
        (format!("{} AS a, LATERAL (SELECT 1 FROM memory AS b WHERE b.k = a.k LIMIT 2) AS q", few(20)), 40),
        ("(WITH a AS (SELECT 1 AS x FROM memory LIMIT 10) SELECT 1 FROM a UNION ALL SELECT 1 FROM a)".into(), 20),
        ("(WITH RECURSIVE a AS (SELECT 1 AS n, 1 AS x UNION ALL SELECT n + 1, 1 FROM a WHERE n < 5) SELECT a.x FROM a, a AS b)".into(), 25),
    ] {
        check_different(&format!("SELECT random() AS r FROM {from}"), rows);
        check_different(&format!("SELECT random() AS r FROM (SELECT 1 FROM {from}) AS q"), rows);
    }
    check_different("SELECT random() AS r FROM memory GROUP BY k", 7);
    check_different("SELECT random() AS r FROM memory GROUP BY ROLLUP (k)", 8);
    check_different("SELECT random() AS r, unnest([1, 1]) AS u FROM memory", 2 * ROWS);
    check_different("SELECT random() AS r, unnest(generate_series(1, 3)) AS u", 3);
    check_different("SELECT unnest(list_transform([1, 1, 1], x -> random())) AS r FROM memory", 3 * ROWS);
    // A round of a recursion makes new ones from those of the round before.
    check_different("WITH RECURSIVE w AS (SELECT 1 AS n, random() AS r FROM memory WHERE id < 50 UNION ALL SELECT n + 1, random() FROM w WHERE n < 10) SELECT r FROM w", 1000);
    check_different("WITH RECURSIVE w AS (SELECT 1 AS n, 0.5::DOUBLE AS r UNION SELECT n + 1, random() FROM w WHERE n < 10) SELECT r FROM w", 10);
}

/// A subquery runs once, unless it depends on the row around it, as in PostgreSQL and DuckDB.
#[test]
fn subqueries() {
    let same = "(VALUES (1), (1), (1), (1)) AS t (k)";
    check(&format!("SELECT count(DISTINCT a), count(DISTINCT b) FROM (SELECT (SELECT random()) AS a, (SELECT random() + k * 0) AS b FROM {same})"), "1 4");
    check(&format!("SELECT count(DISTINCT r) FROM {same}, LATERAL (SELECT random() AS r)"), "1");
    // The usual way to pick another row for each one.
    check(&format!("SELECT count(DISTINCT x) > 1 FROM (SELECT (SELECT id FROM memory WHERE t.k = t.k ORDER BY random() LIMIT 1) AS x FROM {same})"), "true");
    check(&format!("SELECT count(DISTINCT x) FROM (SELECT (SELECT id FROM memory ORDER BY random() LIMIT 1) AS x FROM {same})"), "1");
    check(&format!("SELECT count(*), count(DISTINCT id) > 4 FROM {same}, LATERAL (SELECT id FROM memory WHERE t.k = t.k ORDER BY random() LIMIT 3)"), "12 true");
    check(&format!("SELECT count(DISTINCT n) > 1 FROM (SELECT (SELECT count(*) FROM memory AS m WHERE m.k = t.k AND random() < 0.5) AS n FROM {same})"), "true");
    check(&format!("SELECT count(DISTINCT n) FROM (SELECT (SELECT max(k) * 0 + random() FROM memory AS m WHERE m.k = t.k) AS n FROM {same})"), "4");
    check("SELECT count(*) BETWEEN 9000 AND 11000 FROM memory AS a WHERE EXISTS (SELECT 1 FROM generate_series(1, 7) AS b (x) WHERE b.x = a.k + 1 AND random() < 0.5)", "true");
    check("SELECT count(*) BETWEEN 9000 AND 11000 FROM memory AS a WHERE (SELECT random() + a.k * 0) < 0.5", "true");
    // One in `IN` that doesn't depend on anything is the same for all rows.
    check("SELECT count(*) % (20000 // 10) FROM (SELECT x % 10 AS x FROM generate_series(1, 20000) AS t (x)) WHERE x IN (SELECT y FROM generate_series(0, 9) AS u (y) WHERE random() < 0.5)", "0");
    // A condition isn't used twice, for example already for the first ones of the tables.
    check("SELECT count(*) BETWEEN 9000 AND 11000 FROM memory AS a, LATERAL (SELECT count(*) AS n FROM generate_series(1, 2) AS s (x) WHERE s.x > a.k) AS q WHERE a.k * 0 + random() < 0.5", "true");
}

/// With `setseed`, a statement always returns the same, also with another number of threads and with other ways to run it.
#[test]
fn seeds() {
    let engines = [(1, Filtering::First), (3, Filtering::Together), (8, Filtering::Adaptive)].map(|(threads, filtering)| TABLES.engine(Options { threads, filtering, ..options() }));
    for table in TABLES.names() {
        for sql in [
            format!("SELECT sum(id), count(*) FROM {table} WHERE random() < 0.3"),
            format!("SELECT id FROM {table} ORDER BY random() LIMIT 5"),
            format!("SELECT k, round(sum(random()), 6), min(uuid()) FROM {table} GROUP BY k ORDER BY k"),
            format!("SELECT count(*), sum(a.id) FROM {table} AS a JOIN {table} AS b ON a.id = b.id AND random() < 0.5"),
        ] {
            let results = engines.each_ref().map(|engine| run(engine, &format!("SELECT setseed(0.25); {sql}")).unwrap());
            assert!(results.iter().all(|result| *result == results[0]), "{sql}: {results:?}");
            assert_ne!(run(&engines[0], &format!("SELECT setseed(-0.25); {sql}")).unwrap(), results[0], "{sql}");
        }
    }
    // It also counts for the statement that it's in, and for all after it.
    assert_eq!(run(&engines[0], "SELECT setseed(0.5), random(); SELECT random()"), run(&engines[1], "SELECT setseed(0.5); SELECT random()"));
    assert_ne!(run(&engines[0], "SELECT setseed(0.5); SELECT random(); SELECT random()"), run(&engines[0], "SELECT setseed(0.5); SELECT random()"));
    check("SELECT setseed(1), setseed(-1.0)", "NULL NULL");
    check_error("SELECT setseed(1.5)", "a seed is a number from -1 to 1");
    check_error("SELECT setseed(id) FROM memory", "a seed has to be a constant number");
}

/// With a fixed seed, these are no accident: the numbers are spread evenly, and those of rows next to each other have nothing in common.
#[test]
fn numbers_are_spread_evenly() {
    for table in TABLES.names() {
        // The sum of the squared distances from what's expected is about as large as the number of buckets.
        let squares = |bucket: &str, buckets: usize| {
            let each = ROWS as f64 / buckets as f64;
            format!("SELECT setseed(0.1); SELECT sum((n - {each}) * (n - {each}) / {each}) < {} AND count(*) = {buckets} FROM (SELECT count(*) AS n FROM (SELECT id, random() AS r FROM {table}) GROUP BY {bucket})", buckets as f64 * 1.4)
        };
        check(&squares("floor(r * 100)", 100), "true");
        check(&squares("floor(r * 1000000) % 100", 100), "true");
        check(&squares("floor(r * 10) * 10 + id % 10", 100), "true");
        check(&format!("SELECT setseed(0.1); SELECT abs(corr(r, s)) < 0.03 FROM (SELECT random() AS r, lag(random()) OVER () AS s FROM {table})"), "true");
        check(&format!("SELECT setseed(0.1); SELECT abs(corr(random(), random())) < 0.03, abs(corr(random(), id)) < 0.03 FROM {table}"), "true true");
    }
    // Every digit of a UUID that isn't fixed can be anything.
    check("SELECT count(DISTINCT substring(u, 1, 2)), count(DISTINCT substring(u, 15, 1)), string_agg(DISTINCT substring(u, 20, 1), '' ORDER BY substring(u, 20, 1)), count(DISTINCT right(u, 2)) FROM (SELECT uuid()::VARCHAR AS u FROM memory)", "256 1 89ab 256");
    check("SELECT count(DISTINCT substring(u, 16, 1)), string_agg(DISTINCT substring(u, 20, 1), '' ORDER BY substring(u, 20, 1)), count(DISTINCT right(u, 2)), count(DISTINCT left(u, 15)), min(substring(u, 15, 1)) FROM (SELECT uuidv7()::VARCHAR AS u FROM memory)", "16 89ab 256 1 7");
    check("SELECT bool_and(uuid_extract_version(a) = 4 AND uuid_extract_version(b) = 7 AND uuid_extract_timestamp(b) = date_trunc('milliseconds', now())) FROM (SELECT uuid() AS a, uuidv7() AS b FROM memory)", "true");
}

#[test]
fn samples() {
    for table in TABLES.names() {
        let count = |sample: &str| format!("SELECT count(*) FROM {table} TABLESAMPLE {sample}");
        for sample in ["10%", "10 PERCENT", "(10%)", "BERNOULLI (10)", "SYSTEM (10)", "bernoulli (10 percent)", "RESERVOIR (10%)"] {
            check(&format!("SELECT n BETWEEN 1700 AND 2300 FROM ({}) AS q (n)", count(sample)), "true");
        }
        for sample in ["10", "(10)", "10 ROWS", "(10 ROWS)", "RESERVOIR (10 ROWS)", "RESERVOIR (10)"] {
            check(&count(sample), "10");
        }
        check(&count("BERNOULLI (0)"), "0");
        check(&count("SYSTEM (100)"), "20000");
        // With a seed, it's always the same one.
        let sum = |seed: &str| run(&TABLES.engine(options()), &format!("SELECT sum(id) FROM {table} TABLESAMPLE BERNOULLI (20) REPEATABLE ({seed})")).unwrap();
        assert_eq!(sum("42"), sum("42"));
        assert_ne!(sum("42"), sum("43"));
        assert_ne!(sum("0.5"), sum("0.25"));
    }
    // Its columns have the names that they have in the table.
    let path = TABLES.directory.0.display();
    check(&format!("SELECT count(t.id) FROM '{path}/t.parquet' TABLESAMPLE 5 ROWS"), "5");
    check("SELECT count(m.id), count(memory.k) FROM memory AS m TABLESAMPLE 5 ROWS, memory TABLESAMPLE 3 ROWS", "15 15");
    check("SELECT count(*) = count(DISTINCT id) + 0 * max(x) FROM (SELECT DISTINCT id, 1 AS x FROM memory) AS q TABLESAMPLE 50%", "true");
    check("WITH q AS (SELECT * FROM memory WHERE id < 100) SELECT count(*) FROM q TABLESAMPLE 7 ROWS", "7");
    check_error("SELECT * FROM memory TABLESAMPLE 101%", "a percentage is a number from 0 to 100");
    // At the end of a query, but about what's in `FROM`.
    for sample in ["10%", "10 PERCENT", "(10%)", "BERNOULLI (10)", "system(10%)", "10 PERCENT (bernoulli)", "10% (system, 7)", "bernoulli(10%) REPEATABLE (5)"] {
        check(&format!("SELECT count(*) BETWEEN 1700 AND 2300 FROM memory USING SAMPLE {sample}"), "true");
        check(&format!("SELECT count(*) BETWEEN 800 AND 1200 FROM memory AS m WHERE m.id < 5000 USING SAMPLE {sample} ORDER BY 1"), "true");
    }
    for sample in ["10", "(10)", "10 ROWS", "(10 ROWS)", "reservoir(10 ROWS)", "RESERVOIR (10)", "10 ROWS (reservoir)", "10 (reservoir, 7)", "reservoir(10) REPEATABLE (7)"] {
        check(&format!("SELECT count(*), count(m.id) FROM memory m USING SAMPLE {sample}"), "10 10");
        check(&format!("SELECT count(*) FROM (SELECT id % 2 AS n, max(id) FROM memory WHERE id IS DISTINCT FROM -1 GROUP BY ALL HAVING count(*) > 0 USING SAMPLE {sample} LIMIT 5) WHERE n > 5"), "0");
    }
    check("SELECT count(*) FROM (SELECT * FROM memory USING SAMPLE 5 UNION ALL FROM memory SELECT * USING SAMPLE 7 UNION ALL (FROM memory USING SAMPLE 1))", "13");
    check("SELECT count(*) BETWEEN 3600 AND 4400 FROM memory AS a JOIN memory AS b ON a.id = b.id USING SAMPLE 10%", "true");
    check("SELECT count(*) BETWEEN 1700 AND 2300, max(b.id) < 5000 FROM memory AS a, memory AS b WHERE a.id = b.id AND a.id < 5000 OR a.id < 0 USING SAMPLE 10%", "true true");
    check("SELECT count(*) FROM memory AS a JOIN memory AS b USING (id) USING SAMPLE 100%", "40000");
    check_error("SELECT 5 USING SAMPLE 10", "without `FROM`");
    check_error("SELECT * FROM memory AS a, memory AS b USING SAMPLE 10", "over several tables, unless it's a percentage");
    check_error("SELECT * FROM memory USING SAMPLE 101%", "a percentage is a number from 0 to 100");
    check_error("SELECT * FROM memory TABLESAMPLE BERNOULLI (-1)", "a percentage is a number from 0 to 100");
    check_error("SELECT * FROM memory TABLESAMPLE BERNOULLI (k)", "a percentage is a number from 0 to 100");
}

#[test]
fn names_and_mistakes() {
    let engine = TABLES.engine(options());
    let names = |sql: &str| engine.query(sql).unwrap().names;
    assert_eq!(names("SELECT random(), RANDOM() * 2, uuidv4(), random() AS r, list_transform([1], x -> random()), sum(random()) FROM memory"), [
        "random()", "RANDOM() * 2", "uuidv4()", "r", "list_transform([1], lambda x : random())", "sum(random())",
    ]);
    assert_eq!(names("SELECT 'numbered list (a)', 'numbered random' || random()"), ["'numbered list (a)'", "'numbered random' || random()"]);
    assert_eq!(names("SELECT * FROM (SELECT random(), k FROM (SELECT k FROM memory LIMIT 1))"), ["random()", "k"]);
    for (sql, expected) in [
        ("SELECT random(1)", "random(1)"),
        ("SELECT random(*)", "random(*)"),
        ("SELECT random() OVER ()", "random() OVER ()"),
        ("SELECT random(DISTINCT 1)", "random"),
        ("SELECT \"number of the row\" FROM memory", "there is no column `number of the row`"),
        ("SELECT \"number of the row\" FROM (SELECT random() AS r, k FROM (SELECT k FROM memory LIMIT 1))", "there is no column `number of the row`"),
        ("SELECT k FROM memory GROUP BY k HAVING random() < id", "`id`"),
        ("SELECT sqrt(random() - 2) FROM memory", "a negative number has no square root"),
    ] {
        check_error(sql, expected);
    }
    check("SELECT typeof(random()), typeof(uuid()), typeof(uuidv7()), typeof(uuid_string())", "DOUBLE UUID UUID VARCHAR");
}

#[test]
fn explained() {
    let path = TABLES.directory.0.display();
    let explained = run(&TABLES.engine(options()), &format!("EXPLAIN SELECT id, random() FROM '{path}/t.parquet' TABLESAMPLE 1% WHERE uuid()::VARCHAR <> s ORDER BY random() LIMIT 5")).unwrap();
    for part in ["first 5 rows by random()", "2 of 4 columns", "random() < 0.01", "uuid()::VARCHAR <> s"] {
        assert!(explained.contains(part), "`{part}` isn't in: {explained}");
    }
}

/// Rows with other groups, windows and orders than usual.
#[test]
fn with_groups_and_windows() {
    let table = &TABLES.names()[0];
    for (name, engine) in all_grouping_engines() {
        for sql in [
            format!("SELECT count(*), count(DISTINCT r), sum(n) FROM (SELECT id, random() AS r, count(*) AS n FROM {table} GROUP BY id)"),
            format!("SELECT count(*), count(DISTINCT r), count(DISTINCT s) FROM (SELECT DISTINCT id, id AS r, s FROM {table} WHERE random() >= 0)"),
        ] {
            let expected = if sql.contains("sum(n)") { "10000 10000 20000" } else { "10000 10000 100" };
            assert_eq!(run(&engine, &sql).as_deref(), Ok(expected), "{name}: {sql}");
        }
    }
    for (name, engine) in sorting_engines() {
        let sql = format!("SELECT count(*), sum(n), max(n) FROM (SELECT row_number() OVER (PARTITION BY k ORDER BY random()) AS n FROM {table} WHERE k < 2)");
        assert_eq!(run(&engine, &sql).as_deref(), Ok("5716 8171022 2858"), "{name}");
        // Whoever is first isn't always the same.
        let first = format!("SELECT id FROM {table} ORDER BY random() LIMIT 20");
        assert_ne!(run(&engine, &first), run(&engine, &first), "{name}");
    }
    check("SELECT count(DISTINCT x) FROM (SELECT unnest(array_agg(id ORDER BY random())) AS x FROM memory)", "10000");
}
