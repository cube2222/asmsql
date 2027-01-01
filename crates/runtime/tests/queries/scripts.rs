//! Several statements in one call, views, and statements about others: `DESCRIBE`, `typeof`, `EXPLAIN` and `EXPLAIN ANALYZE`.

use crate::common::make_engine;
use crate::conveniences::{check_errors_of, rows};
use runtime::{Cancel, Engine, Init, MemoryColumn, MemoryTable, Options, Session};

pub fn engine() -> Engine {
    let mut engine = make_engine(Options { threads: 2, ..Default::default() });
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&[1, 2, 3])), ("s".into(), MemoryColumn::text(&[Some("x"), None, Some("y")]))]));
    engine.add("u", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&[2, 3, 4])), ("b".into(), MemoryColumn::int64(&[20, 30, 40]))]));
    engine
}

/// All results of a script, each as its names and rows, and the error at the end if there is one.
fn results(engine: &Engine, sql: &str) -> (Vec<String>, Option<String>) {
    results_in(&mut engine.single_call(), sql)
}

pub fn results_in(session: &mut Session, sql: &str) -> (Vec<String>, Option<String>) {
    let mut all = vec![];
    let done = session.run(sql, &Cancel::new(), |result| {
        let rows: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect();
        all.push(format!("{}: {}", result.names.join(" "), rows.join(", ")));
    });
    (all, done.err().map(|error| error.to_string()))
}

/// Views of a file that runs before everything else.
#[test]
fn before_everything_else() {
    let engine = make_engine(Options { threads: 2, ..Default::default() });
    let with = |init: &str, sql: &str| {
        let mut session = engine.single_call();
        match session.start(&Init { name: "init.sql".into(), sql: init.into() }) {
            Ok(()) => results_in(&mut session, sql),
            Err(error) => (vec![], Some(error.to_string())),
        }
    };
    let views = "CREATE VIEW v AS SELECT (SELECT 1) AS a, random() AS r;\n-- It uses the one before.\nCREATE VIEW u AS SELECT a + 6 AS b FROM v;";
    for (sql, expected) in [
        ("SELECT a, b FROM v, u", "a b: 1 7"),
        // They have the same place in their files.
        ("CREATE VIEW w AS SELECT (SELECT 2) AS a, random() AS r; SELECT v.a, w.a AS other, v.r = w.r AS same FROM v, w", "a other same: 1 2 false"),
        ("SELECT x.r = y.r AS same FROM v AS x, v AS y", "same: false"),
        ("CREATE OR REPLACE VIEW v AS SELECT 5 AS a; SELECT a FROM v", "a: 5"),
        ("DROP VIEW v; CREATE VIEW v AS SELECT 6 AS a; SELECT a FROM v", "a: 6"),
        ("CREATE OR REPLACE VIEW v AS SELECT 5 AS a; SELECT b FROM u", "b: 11"),
        ("CREATE TEMP TABLE t AS SELECT * FROM u; SELECT b FROM t", "b: 7"),
    ] {
        // Nothing is left from the session before.
        assert_eq!(with(views, sql), (vec![expected.to_string()], None), "{sql}");
    }
    let error = |init: &str, sql: &str| with(init, sql).1.unwrap();
    for (init, expected) in [
        ("SELECT 1", "in init.sql: not supported: anything but `ATTACH` and `CREATE VIEW` in a file that runs at the start"),
        ("CREATE VIEW v AS SELECT 1; COPY v TO 'x.csv'", "in init.sql: not supported: anything but `ATTACH` and `CREATE VIEW` in a file that runs at the start"),
        ("CREATE TEMP TABLE t AS SELECT 1", "in init.sql: not supported: anything but `ATTACH` and `CREATE VIEW` in a file that runs at the start"),
        ("CREATE VIEW v AS SELECT * FROM my-file.csv", "in init.sql: `my-file.csv` needs quotes, as in `FROM 'my-file.csv'`"),
        ("DROP VIEW v", "in init.sql: there is no view `v`"),
    ] {
        assert_eq!(error(init, "SELECT 1"), expected, "{init}");
    }
    assert_eq!(error("CREATE VIEW v AS SELECT 1", "CREATE VIEW v AS SELECT 2"), "not supported: a second view called `v`. `CREATE OR REPLACE VIEW` replaces the first one");
    // A value that's wrong isn't about the view.
    assert!(!error("CREATE VIEW v AS SELECT 'x' AS s", "SELECT s::INTEGER FROM v").contains("init.sql"));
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
    check("CREATE TABLE x (a INTEGER)", &[], Some("`CREATE TEMP TABLE ... AS SELECT` makes a table"));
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
        ("CREATE VIEW v AS SELECT a FROM t; CREATE VIEW w AS SELECT a, s FROM v; SELECT 5", "in the view `w`: there is no column `s`"),
        ("CREATE VIEW v AS SELECT s FROM u; CREATE VIEW w AS SELECT * FROM v; SELECT 5", "in the view `v`: there is no column `s`"),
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
fn temporary_tables() {
    let mut engine = engine();
    engine.add("nested", MemoryTable::new(vec![("a".into(), MemoryColumn::int32(&(0..300_000).collect::<Vec<_>>()))]));
    for (sql, expected) in [
        ("CREATE TEMP TABLE x AS SELECT a + 1 AS b, s FROM t; SELECT * FROM x WHERE b > 2 ORDER BY b", "3 NULL, 4 y"),
        ("CREATE TEMPORARY TABLE \"My Table\" (n) AS SELECT a, s FROM t; SELECT max(n), max(s) FROM \"my table\"", "3 y"),
        ("CREATE TEMP TABLE x AS SELECT 1 AS a, 2 AS a, 3; SELECT a, a_1, x.* FROM x", "1 2 1 2 3"),
        // Everything that a query does only happens once, and stays the same.
        ("CREATE TEMP TABLE x AS SELECT random() AS r FROM t; SELECT count(*) FROM x AS a JOIN x AS b USING (r)", "3"),
        ("CREATE TEMP TABLE x AS SELECT 1 AS a; CREATE OR REPLACE TEMP TABLE x AS SELECT a + 1 AS a FROM x; CREATE TEMP TABLE IF NOT EXISTS x AS SELECT 7 AS a; SELECT * FROM x", "2"),
        ("CREATE TEMP TABLE x AS SELECT 1 AS a; DROP TABLE x; DROP TABLE IF EXISTS x; CREATE TEMP TABLE x AS SELECT 3 AS a; FROM x", "3"),
        // It hides another table with this name until it's dropped.
        ("CREATE TEMP TABLE t AS SELECT max(a) AS a FROM t; SELECT * FROM t", "3"),
        ("CREATE TEMP TABLE t AS SELECT max(a) AS a FROM t; DROP TABLE t; SELECT count(*) FROM t", "3"),
        // Together with views.
        ("CREATE VIEW v AS SELECT a FROM t WHERE a > 1; CREATE TEMP TABLE x AS SELECT * FROM v; CREATE VIEW w AS SELECT a * 10 AS b FROM x; SELECT w.b, u.a FROM w JOIN u ON u.b = w.b ORDER BY 1", "20 2, 30 3"),
        ("CREATE TEMP TABLE x AS SELECT 1 AS a; CREATE VIEW v AS SELECT * FROM x; CREATE OR REPLACE TEMP TABLE x AS SELECT 2 AS a; SELECT * FROM v", "2"),
        ("CREATE TEMP TABLE x AS SELECT 1 AS a; WITH x AS (SELECT 5 AS a) SELECT * FROM x", "5"),
        // Types that are several columns, and those that are smaller.
        ("CREATE TEMP TABLE x AS SELECT {'a': a, 'l': [a, 7]} AS r, map {'k': s} AS m, a::SMALLINT AS n, a::DECIMAL(38, 2) * 100000000000000000000 AS d, ['x', s] AS l FROM t; SELECT r.l[1], m['k'], n, d, l, r FROM x WHERE n = 3",
            "3 y 3 300000000000000000000.00 [x, y] {'a': 3, 'l': [3, 7]}"),
        ("CREATE TEMP TABLE x AS SELECT * FROM t LIMIT 0; SELECT count(*), max(a), max(s) FROM x", "0 NULL NULL"),
        ("CREATE TEMP TABLE x AS SELECT {'a': a} AS r FROM t WHERE a > 5; SELECT count(*), max(r.a) FROM x", "0 NULL"),
        // Many rows, in the order of the query.
        ("CREATE TEMP TABLE x AS SELECT a, 'number ' || a || ' of many' AS s FROM nested ORDER BY a DESC; SELECT * FROM x LIMIT 2", "299999 number 299999 of many, 299998 number 299998 of many"),
        ("CREATE TEMP TABLE x AS SELECT a % 1000 AS k, count(*) AS n FROM nested GROUP BY k; CREATE TEMP TABLE y AS SELECT * FROM x WHERE k < 10; SELECT (SELECT sum(n) FROM x), (SELECT sum(n) FROM y)", "300000 3000"),
    ] {
        match rows(&engine, sql) {
            Ok((_, rows)) => assert_eq!(rows.join(", "), expected, "{sql}"),
            Err(error) => panic!("{sql}: {error}"),
        }
    }
    let (_, types) = rows(&engine, "CREATE TEMP TABLE x AS SELECT {'a': 1} AS r, 5::SMALLINT AS n, now() AS t, 1.5 AS d, [1] AS l; DESCRIBE x").unwrap();
    assert_eq!(types.join(", "), "r STRUCT(a INTEGER), n SMALLINT, t TIMESTAMP WITH TIME ZONE, d DECIMAL(2,1), l INTEGER[]");
    // They are gone after the script.
    assert!(rows(&engine, "SELECT * FROM x").unwrap_err().to_string().contains("there is no table `x`"));
    check_errors_of(&engine, &[
        ("CREATE TEMP TABLE x AS SELECT 1 AS a; CREATE TEMP TABLE x AS SELECT 2 AS a; SELECT * FROM x", "a second table called `x`. `CREATE OR REPLACE TEMP TABLE` replaces the first one"),
        ("CREATE TEMP TABLE x AS SELECT 1 AS a; DROP TABLE x; SELECT * FROM x", "there is no table `x`"),
        ("DROP TABLE t; SELECT 1", "there is no temporary table `t`"),
        ("CREATE TEMP TABLE x AS SELECT 1 AS a; CREATE VIEW x AS SELECT 2 AS a; SELECT * FROM x", "a view and a table that are both called `x`"),
        ("CREATE VIEW x AS SELECT 1 AS a; CREATE TEMP TABLE x AS SELECT 2 AS a; SELECT * FROM x", "a view and a table that are both called `x`"),
        ("CREATE TEMP TABLE x (a INTEGER, b TEXT); SELECT 1", "Its rows and types come from a query"),
        ("CREATE TEMP TABLE x (a, b) AS SELECT 1; SELECT 1", "2 names for its columns, but the query only returns 1"),
        ("CREATE TABLE x AS SELECT 1; SELECT 1", "nothing is stored after the last statement"),
        ("CREATE TEMP TABLE x AS SELECT nothing FROM t; SELECT 1", "there is no column `nothing`"),
        ("CREATE TEMP TABLE x AS SELECT 1", "exactly one query"),
    ]);
}

/// They count for all statements after them, also for those that don't use them.
#[test]
fn memory_of_temporary_tables() {
    let engine = make_engine(Options { threads: 2, query_memory: 100 << 20, ..Default::default() });
    let table = |name: &str| format!("CREATE OR REPLACE TEMP TABLE {name} AS SELECT x, x + 1 AS y FROM generate_series(1, 1500000) AS s (x)");
    let run = |statements: &[String]| results(&engine, &statements.join("; "));
    let last = "SELECT count(*) FROM generate_series(1, 5)".to_string();
    // Each of them takes 24 MB.
    assert_eq!(run(&[table("a"), last.clone()]), (vec!["count(*): 5".to_string()], None));
    // Those that were replaced or dropped don't count anymore.
    let many: Vec<String> = (0..6).map(|_| table("a")).chain([last.clone()]).collect();
    assert_eq!(run(&many).1, None);
    let dropped: Vec<String> = (0..6).flat_map(|_| [table("a"), "DROP TABLE a".to_string()]).chain([last.clone()]).collect();
    assert_eq!(run(&dropped).1, None);
    let (found, error) = run(&[table("a"), table("b"), table("c"), table("d"), table("e"), last]);
    assert!(found.is_empty() && error.as_ref().is_some_and(|error| error.contains("memory")), "{error:?}");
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
