//! Several statements in one call, views, and statements about others: `DESCRIBE`, `typeof`, `EXPLAIN` and `EXPLAIN ANALYZE`.

use crate::conveniences::{check_errors_of, rows};
use runtime::{Cancel, Engine, MemoryColumn, MemoryTable, Options};

fn engine() -> Engine {
    let mut engine = Engine::new(Options { threads: 2, ..Default::default() });
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&[1, 2, 3])), ("s".into(), MemoryColumn::text(&[Some("x"), None, Some("y")]))]));
    engine.add("u", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&[2, 3, 4])), ("b".into(), MemoryColumn::int64(&[20, 30, 40]))]));
    engine
}

/// All results of a script, each as its names and rows, and the error at the end if there is one.
fn results(engine: &Engine, sql: &str) -> (Vec<String>, Option<String>) {
    let mut all = vec![];
    let done = engine.run_all(sql, &Cancel::new(), |result| {
        let rows: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect();
        all.push(format!("{}: {}", result.names.join(" "), rows.join(", ")));
    });
    (all, done.err().map(|error| error.to_string()))
}

#[test]
fn several_statements() {
    let engine = engine();
    let check = |sql: &str, expected: &[&str], error: Option<&str>| {
        let (found, failed) = results(&engine, sql);
        assert_eq!(found, expected, "{sql}: {failed:?}");
        assert!(failed.is_some() == error.is_some() && failed.iter().zip(error).all(|(failed, error)| failed.contains(error)), "{sql}: {failed:?}");
    };
    check("SELECT 1 AS a; SELECT a FROM t WHERE a > 1", &["a: 1", "a: 2, 3"], None);
    check(";; SELECT 1 AS a ;\n-- the end; or not\n;", &["a: 1"], None);
    check("SELECT ';' AS a; FROM t SELECT max(a) AS m; VALUES (5); (SELECT 6 AS b)", &["a: ;", "m: 3", "col0: 5", "b: 6"], None);
    check("", &[], None);
    // Nothing runs after an error, but what came before it did.
    check("SELECT 1 AS a; SELECT 1 // (a - 1) AS b FROM t; SELECT 3 AS c", &["a: 1"], Some("divided by 0"));
    check("SELECT 1 AS a; SELECT nothing FROM t; SELECT 3 AS c", &["a: 1"], Some("`nothing`"));
    check("SELECT 1 AS a; CREATE VIEW v AS SELECT nothing FROM t; SELECT 3 AS c", &["a: 1"], Some("`nothing`"));
    // Mistakes in the syntax are found before.
    check("SELECT 1 AS a; SELECT FROM WHERE", &[], Some("Expected"));
    check("SELECT 1 AS a; INSERT INTO t VALUES (1)", &[], Some("a statement that starts with `INSERT`"));
    check("CREATE TABLE x (a INTEGER)", &[], Some("`CREATE` of anything but views"));
}

#[test]
fn views() {
    let engine = engine();
    for (sql, expected) in [
        ("CREATE VIEW v AS SELECT a + 1 AS b FROM t; SELECT * FROM v WHERE b > 2", "3, 4"),
        ("CREATE VIEW v(x, y) AS SELECT a, s FROM t; SELECT x, y FROM v WHERE y IS NOT NULL", "1 x, 3 y"),
        ("CREATE TEMP VIEW \"My View\" AS FROM t SELECT max(a) AS m; FROM \"My View\"", "3"),
        ("create or replace view v as select 1 as a; create or replace view v as select 2 as a; select * from V", "2"),
        ("CREATE VIEW v AS SELECT 1 AS a; CREATE VIEW IF NOT EXISTS v AS SELECT 2 AS a; SELECT * FROM v", "1"),
        ("CREATE VIEW v AS SELECT 1 AS a; DROP VIEW v; DROP VIEW IF EXISTS v; CREATE VIEW v AS SELECT 3 AS a; SELECT * FROM v", "3"),
        // Nothing runs for a view that's created.
        ("CREATE VIEW v AS SELECT 1 // 0 AS a, (SELECT a FROM t) AS b; SELECT 5", "5"),
        // Views of others, which count as they are when they're used.
        ("CREATE VIEW v AS SELECT 1 AS a; CREATE VIEW w AS SELECT * FROM v; CREATE OR REPLACE VIEW v AS SELECT 5 AS a; SELECT * FROM w, v", "5 5"),
        ("CREATE VIEW v AS SELECT a FROM t; CREATE VIEW w AS SELECT v.a, b FROM v JOIN u USING (a); SELECT x.b, v.a FROM w AS x JOIN v ON v.a = x.a ORDER BY 1", "20 2, 30 3"),
        // The name of a view hides a table, and one from `WITH` hides a view.
        ("CREATE VIEW u AS SELECT 7 AS a; SELECT * FROM u", "7"),
        ("CREATE VIEW v AS SELECT 1 AS a; WITH v AS (SELECT 2 AS a) SELECT * FROM v", "2"),
        // Also if other views need the hidden one.
        ("CREATE VIEW v AS SELECT 1 AS a; CREATE VIEW w AS SELECT * FROM v; WITH v AS (SELECT 2 AS a) SELECT w.a, v.a FROM w, v", "1 2"),
        ("CREATE VIEW v AS SELECT 1 AS a; CREATE VIEW w AS SELECT * FROM v; WITH v AS (SELECT a FROM t) SELECT v.a AS x, w.a FROM v, w ORDER BY x DESC LIMIT 2", "3 1, 2 1"),
        ("CREATE VIEW v AS SELECT 1 AS a; WITH x AS (SELECT * FROM v), V AS (SELECT 7 AS a) SELECT x.a, v.a FROM x, v", "1 7"),
        ("CREATE VIEW v AS SELECT 1 AS a; WITH v AS (SELECT a + 1 AS a FROM v) SELECT * FROM v", "2"),
        ("CREATE VIEW v AS SELECT 10 AS a; CREATE VIEW w AS SELECT a + 1 AS b FROM v; WITH RECURSIVE v AS (SELECT 1 AS i UNION ALL SELECT i + 1 FROM v WHERE i < 3) SELECT i, b FROM v, w ORDER BY i", "1 11, 2 11, 3 11"),
        ("CREATE VIEW v AS SELECT 1 AS a; SELECT (WITH v AS (SELECT 5 AS a) SELECT a FROM v), a FROM v", "5 1"),
        ("CREATE VIEW v AS SELECT 1 AS a; SELECT x.a, v.a FROM (WITH v AS (SELECT a + 1 AS a FROM v) SELECT a FROM v) x, v", "2 1"),
        ("CREATE VIEW u AS SELECT 7 AS a; CREATE VIEW w AS SELECT * FROM u; WITH u AS (SELECT 8 AS a) SELECT w.a, u.a, (SELECT max(a) FROM u) FROM w, u", "7 8 8"),
        ("CREATE VIEW v AS SELECT max(a) AS a FROM t; WITH t AS (SELECT 100 AS a) SELECT v.a, t.a FROM v, t", "3 100"),
        ("CREATE VIEW v AS WITH t AS (SELECT 5 AS a) SELECT * FROM t; SELECT v.a + max(t.a) FROM v, t GROUP BY v.a", "8"),
        ("CREATE VIEW v AS SELECT 3 AS n; WITH RECURSIVE r AS (SELECT 1 AS i UNION ALL SELECT i + 1 FROM r, v WHERE i < n) SELECT * FROM r ORDER BY i", "1, 2, 3"),
        ("CREATE VIEW v AS SELECT a FROM t UNION ALL SELECT a FROM u; SELECT a, count(*) FROM v GROUP BY a HAVING count(*) > 1 ORDER BY a", "2 2, 3 2"),
        ("CREATE VIEW v AS SELECT a, row_number() OVER (ORDER BY a DESC) AS n FROM t; SELECT a FROM v WHERE n = (SELECT max(n) FROM v)", "1"),
        ("CREATE VIEW v AS SELECT COLUMNS('a|b') FROM u; SELECT a, (SELECT sum(b) FROM v WHERE v.a >= t.a) FROM t ORDER BY a", "1 90, 2 90, 3 70"),
        ("CREATE VIEW v AS SELECT 1 AS a; EXPLAIN SELECT * FROM v WHERE false", "Each line gets its rows from the lines below it that are further to the right., , 0 rows from the statement itself,   where false"),
    ] {
        match rows(&engine, sql) {
            Ok((_, rows)) => assert_eq!(rows.join(", "), expected, "{sql}"),
            Err(error) => panic!("{sql}: {error}"),
        }
    }
    check_errors_of(&engine, &[
        ("CREATE VIEW v AS SELECT 1 AS a; CREATE VIEW v AS SELECT 2 AS a; SELECT * FROM v", "a second view called `v`"),
        ("CREATE VIEW v AS SELECT 1 AS a; DROP VIEW v; SELECT * FROM v", "there is no table `v`"),
        ("DROP VIEW v; SELECT 1", "there is no view `v`"),
        ("CREATE VIEW v AS SELECT * FROM t; CREATE OR REPLACE VIEW t AS SELECT * FROM v; SELECT * FROM v", "it uses itself"),
        ("CREATE VIEW v AS SELECT 1 AS a; CREATE OR REPLACE VIEW v AS SELECT a + 1 AS a FROM v; SELECT * FROM v", "it uses itself"),
        ("CREATE VIEW v AS SELECT FROM; SELECT 1", "Expected"),
        ("CREATE VIEW v; SELECT 1", "the end in place of `AS`"),
        // Also if nothing uses it.
        ("CREATE VIEW v AS SELECT * FROM w; SELECT 5", "there is no table `w`"),
        ("CREATE VIEW w AS SELECT * FROM v; CREATE VIEW v AS SELECT * FROM t; SELECT * FROM w", "there is no table `v`"),
        ("CREATE VIEW v AS SELECT b FROM t; SELECT 5", "in the view `v`: there is no column `b`"),
        ("CREATE VIEW v AS SELECT a FROM t; CREATE VIEW w AS SELECT a, s FROM v; SELECT 5", "in the view `w` or one that it uses: there is no column `s`"),
        ("CREATE VIEW v AS SELECT s FROM u; CREATE VIEW w AS SELECT * FROM v; SELECT 5", "in the view `w` or one that it uses: there is no column `s`"),
        ("CREATE VIEW v AS SELECT s FROM u; CREATE OR REPLACE VIEW v AS SELECT a FROM u; SELECT 5", "in the view `v`: there is no column `s`"),
        ("CREATE VIEW v AS SELECT s FROM u; DROP VIEW v; SELECT 5", "in the view `v`: there is no column `s`"),
        ("CREATE VIEW v(x, y) AS SELECT a FROM t; SELECT 5", "in the view `v`: "),
        ("CREATE VIEW v AS SELECT nothing(a) FROM t; SELECT 5", "in the view `v`: not supported: nothing(a)"),
        ("CREATE VIEW v AS SELECT a, count(*) FROM t; SELECT 5", "in the view `v`: "),
        // The columns that another view needs may be gone later.
        ("CREATE VIEW v AS SELECT a FROM t; CREATE VIEW w AS SELECT a FROM v; CREATE OR REPLACE VIEW v AS SELECT s FROM t; SELECT * FROM w", "there is no column `a`"),
        ("CREATE VIEW a.b AS SELECT 1; SELECT 1", "names with a schema"),
        ("CREATE VIEW v AS SELECT 1", "exactly one query"),
        ("SELECT 1; SELECT 2", "exactly one query"),
    ]);
}

#[test]
fn types() {
    let engine = engine();
    let check = |sql: &str, expected: &str| {
        let (names, rows) = rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!((names.as_str(), rows.join(", ").as_str()), ("column_name column_type", expected), "{sql}");
    };
    check("DESCRIBE t", "a BIGINT, s VARCHAR");
    check("DESC SELECT a, count(*) AS n FROM t GROUP BY a", "a BIGINT, n BIGINT");
    check("DESCRIBE FROM t SELECT s", "s VARCHAR");
    check("CREATE VIEW v AS SELECT a AS x FROM t; DESCRIBE v", "x BIGINT");
    check(
        "DESCRIBE SELECT 1 AS a, 1.5 AS b, 'x' AS c, [1] AS d, DATE '2024-01-01' AS e, now() AS f, 1::DOUBLE AS h, INTERVAL '1 day' AS i, true AS j, 5000000000 AS k, [[1.25]] AS l, now()::TIMESTAMP AS m, TIME '10:00' AS n",
        "a INTEGER, b DECIMAL(2,1), c VARCHAR, d INTEGER[], e DATE, f TIMESTAMP WITH TIME ZONE, h DOUBLE, i INTERVAL, j BOOLEAN, k BIGINT, l DECIMAL(3,2)[][], m TIMESTAMP, n TIME",
    );
    // Nothing runs for that.
    check("DESCRIBE SELECT 1 // 0 AS a, (SELECT a FROM t) AS b", "a INTEGER, b BIGINT");
    let (_, rows) = rows(&engine, "SELECT typeof(a), typeof(s), typeof(a / 2), typeof(NULL), typeof(1.25 * 2.5), typeof([s]) FROM t LIMIT 1").unwrap();
    assert_eq!(rows, ["BIGINT VARCHAR DOUBLE \"NULL\" DECIMAL(5,3) VARCHAR[]"]);
}

/// All lines of a plan, or of what happened.
fn plan(engine: &Engine, sql: &str) -> String {
    let (names, rows) = rows(engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    assert_eq!(names, "plan");
    rows.join("\n")
}

#[test]
fn explaining() {
    let engine = engine();
    let check = |sql: &str, expected: &str| {
        let plan = plan(&engine, &format!("EXPLAIN {sql}"));
        let lines = plan.strip_prefix("Each line gets its rows from the lines below it that are further to the right.\n\n").unwrap();
        assert_eq!(lines, expected.trim_end().trim_start_matches('\n'), "{sql}");
    };
    check("SELECT s, sum(a * 2) AS total FROM t WHERE a > 1 AND s LIKE 'x%' GROUP BY s HAVING count(*) > 1 ORDER BY total DESC LIMIT 5", "
first 5 rows by sum(a * 2) DESC
  only where count(*) > 1
    group by s: sum(a * 2), count(*)
      read t: 3 rows, 2 of 2 columns
        where a > 1 AND s LIKE 'x%'
");
    check("SELECT t.a, b FROM t JOIN u ON t.a = u.a WHERE b > (SELECT avg(a) FROM t) AND coalesce(s, 'none') <> 'y'", "
join on t.a = u.a
  read t: 3 rows, 2 of 2 columns
    where CASE WHEN s IS NOT NULL THEN s <> 'y' ELSE true END
  read u: 3 rows, 2 of 2 columns
    where b::DOUBLE > (a subquery)

Before that, a subquery whose value is needed:
  total: avg(a)
    read t: 3 rows, 1 of 2 columns
");
    check("WITH RECURSIVE r AS (SELECT 1 AS i UNION ALL SELECT i * 2 FROM r WHERE i < 100) SELECT i FROM r EXCEPT SELECT a FROM t LIMIT 1", "
first 1 row
  only where max((which side it's from)) = 0
    group by i: max((which side it's from))
      all rows of 2 sides, one after the other
        repeat until there are no more rows
          first:
            a single row
          then, in each round:
            the rows of the round before
              where i < 100
        read t: 3 rows, 1 of 2 columns
");
    check("SELECT max(trunc(a / 2)), sum(ln(a / 2)) FROM t WHERE log10(a) < 5 AND a / 2 IN (0.5, 1.5) AND make_timestamp(a)::TIME > '10:00'", "
total: max(trunc(a::DOUBLE * 0.5)), sum(ln(a::DOUBLE * 0.5))
  read t: 3 rows, 1 of 2 columns
    where log10(a::DOUBLE) < 5.0 AND (a::DOUBLE * 0.5) IN (0.5, 1.5) AND ((a * 1) % 86400000000) > '10:00:00'
");
    check("SELECT i->>'sku' AS sku, count(*) FROM (SELECT s::JSON AS j FROM t) t, unnest(j->'items') AS u(i) WHERE (i->>'n')::INT > 3 AND json_contains(j, '\"vip\"') GROUP BY 1", "
group by (a value of s->'items'->'$[*]')->>'sku': count(*)
  a row for each value of s->'items'->'$[*]'
    where (a value of s->'items'->'$[*]')->>'n'::INTEGER > 3 AND json_contains(s, '\"vip\"')
    read t: 3 rows, 1 of 2 columns
");
    let ran = plan(&engine, "EXPLAIN ANALYZE SELECT t.a, sum(b) FROM t JOIN u ON t.a = u.a WHERE b > (SELECT avg(a) FROM t) GROUP BY t.a");
    for expected in ["ms in total, and 2 rows. ", "part 0, a constant:", "    total: avg(a)", "part 0 has 1 row, after ", "part 1, the result:", "join on t.a = u.a", "part 1 has 2 rows, after "] {
        assert!(ran.contains(expected), "`{expected}` isn't in {ran}");
    }
}
