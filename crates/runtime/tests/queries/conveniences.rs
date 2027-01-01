//! What makes writing queries by hand comfortable: `*` with options, `COLUMNS`, names from the same `SELECT`, `GROUP BY ALL`, `FROM` first, and small functions.

use crate::common::make_engine;
use crate::subqueries::{compare_fixed, compare_rewritten};
use runtime::{Engine, Error, Options};

/// The names of a result, and its rows.
pub fn rows(engine: &Engine, sql: &str) -> Result<(String, Vec<String>), Error> {
    let result = engine.query(sql)?;
    let text = |value: Option<runtime::Value>| value.map_or("NULL".to_string(), |value| value.to_string());
    Ok((result.names.join(" "), result.rows.iter().map(|row| row.map(text).collect::<Vec<_>>().join(" ")).collect()))
}

fn engine() -> Engine {
    make_engine(Options { threads: 2, ..Default::default() })
}

/// Checks the names and the only row of these.
fn check(queries: &[(&str, &str, &str)]) {
    let engine = engine();
    for (sql, names, row) in queries {
        match rows(&engine, sql) {
            Ok(result) => assert_eq!(result, (names.to_string(), vec![row.to_string()]), "{sql}"),
            Err(error) => panic!("{sql}: {error}"),
        }
    }
}

/// Checks a part of the errors.
pub fn check_errors(queries: &[(&str, &str)]) {
    check_errors_of(&engine(), queries);
}

pub fn check_errors_of(engine: &Engine, queries: &[(&str, &str)]) {
    for (sql, expected) in queries {
        match rows(engine, sql) {
            Ok(result) => panic!("{sql} returns {result:?}"),
            Err(error) => assert!(error.to_string().contains(expected), "{sql}: {error}"),
        }
    }
}

// ---- `*` ----

#[test]
fn star_with_options() {
    let t = "FROM (VALUES (1, 2, 3)) AS t (a, b, \"C d\")";
    let both = "FROM (VALUES (1, 2)) AS t (a, b), (VALUES (3, 4)) AS u (b, c)";
    let using = "FROM (VALUES (1, 2)) AS t (a, b) JOIN (VALUES (2, 4)) AS u (b, c) USING (b)";
    let full = "FROM (VALUES (1, 2)) AS t (a, b) FULL JOIN (VALUES (3, 4)) AS u (b, c) USING (b) WHERE a IS NULL";
    let queries = [
        (t, "* EXCLUDE (b)", "a C d", "1 3"),
        (t, "* EXCLUDE b", "a C d", "1 3"),
        (t, "* EXCEPT (b, a)", "C d", "3"),
        (t, "* EXCLUDE (B, \"c D\")", "a", "1"),
        (t, "* EXCLUDE (t.b), 5 AS e", "a C d e", "1 3 5"),
        (t, "* EXCLUDE (a, b, \"C d\"), 5 AS e", "e", "5"),
        (t, "t.* EXCLUDE (a), a", "b C d a", "2 3 1"),
        (t, "* REPLACE (b + 1 AS B)", "a B C d", "1 3 3"),
        (t, "* REPLACE (a + 1 AS b, b + 1 AS a)", "a b C d", "3 2 3"),
        (t, "* RENAME (b AS z)", "a z C d", "1 2 3"),
        (t, "* RENAME b AS z", "a z C d", "1 2 3"),
        (t, "* EXCLUDE (a) REPLACE (b * 2 AS b) RENAME (\"C d\" AS z)", "b z", "4 3"),
        (t, "* LIKE 'C%'", "C d", "3"),
        (t, "* NOT LIKE 'C%'", "a b", "1 2"),
        (t, "* ILIKE 'c%'", "C d", "3"),
        (t, "t.* NOT ILIKE 'c%'", "a b", "1 2"),
        // A name that several tables have.
        (both, "* EXCLUDE (b)", "a c", "1 4"),
        (both, "* EXCLUDE (u.b)", "a b c", "1 2 4"),
        (both, "t.*, u.* EXCLUDE (b)", "a b c", "1 2 4"),
        (both, "u.* REPLACE (t.b + u.b AS b)", "b c", "5 4"),
        // `USING` makes a single one of them.
        (using, "* EXCLUDE (b)", "a c", "1 4"),
        (using, "* REPLACE (b + 1 AS b)", "a b c", "1 3 4"),
        (using, "* RENAME (b AS z)", "a z c", "1 2 4"),
        (using, "u.* EXCLUDE (c)", "b", "2"),
        (full, "* EXCLUDE (a)", "b c", "3 4"),
        (full, "* REPLACE (b + 1 AS b)", "a b c", "NULL 4 4"),
        // Subqueries.
        ("FROM (SELECT * EXCLUDE (a) FROM (VALUES (1, 2, 3)) AS t (a, b, c))", "* EXCLUDE (b)", "c", "3"),
        ("FROM (SELECT 1 AS x, 2 AS y, 3 AS x)", "* EXCLUDE (y)", "x x", "1 3"),
    ];
    let queries: Vec<(String, &str, &str)> = queries.iter().map(|(from, select, names, row)| (format!("SELECT {select} {from}"), *names, *row)).collect();
    check(&queries.iter().map(|(sql, names, row)| (&sql[..], *names, *row)).collect::<Vec<_>>());
}

#[test]
fn star_with_mistakes() {
    let t = "FROM (VALUES (1, 2, 3)) AS t (a, b, c)";
    let queries = [
        (format!("SELECT * EXCLUDE (z) {t}"), "there is no column `z`"),
        (format!("SELECT * EXCLUDE (u.b) {t}"), "there is no column `u.b`"),
        (format!("SELECT * REPLACE (a + 1 AS z) {t}"), "there is no column `z`"),
        (format!("SELECT * RENAME (z AS y) {t}"), "there is no column `z`"),
        (format!("SELECT * EXCLUDE (a, A) {t}"), "`a` twice"),
        (format!("SELECT * EXCLUDE (a) REPLACE (1 AS a) {t}"), "`a` twice"),
        (format!("SELECT * EXCLUDE (a, b, c) {t}"), "without any columns"),
        (format!("SELECT * LIKE 'z%' {t}"), "no column has a name like that"),
        (format!("SELECT * REPLACE (0 AS b) {t}, (VALUES (1)) AS u (b)"), "`b` is ambiguous"),
        (format!("SELECT z.* EXCLUDE (a) {t}"), "there is no column `z.*`"),
        (format!("SELECT count(* EXCLUDE (a)) {t}"), "not supported"),
    ];
    check_errors(&queries.iter().map(|(sql, error)| (&sql[..], *error)).collect::<Vec<_>>());
}

/// In groups, in subqueries and next to other joins.
#[test]
fn star_in_larger_queries() {
    compare_fixed("stars", &[
        "SELECT * EXCLUDE (id, s) FROM a WHERE x > 5",
        "SELECT * REPLACE (x + 1 AS x) RENAME (m AS n) FROM a",
        "SELECT * EXCLUDE (id, x, y, money, day, m), count(*), sum(x) FROM a GROUP BY k, s",
        "SELECT * EXCLUDE (id, y, money, day, m) REPLACE (sum(x) AS x) FROM a GROUP BY k, s",
        "SELECT * EXCLUDE (y) REPLACE (row_number() OVER (PARTITION BY k ORDER BY id) AS m) FROM a",
        "SELECT * EXCLUDE (id) REPLACE ((SELECT max(b.x) FROM b WHERE b.k = a.k) AS x) FROM a",
        "SELECT k, (SELECT count(*) FROM (SELECT * EXCLUDE (id) FROM b WHERE b.k = a.k)) FROM a",
        "SELECT a.* EXCLUDE (s), b.* EXCLUDE (k) FROM a LEFT JOIN b ON a.k = b.k AND b.x > 3",
        "SELECT * EXCLUDE (id, x, y, money, s, day) FROM a FULL JOIN b USING (k, m)",
        "SELECT * EXCLUDE (id) FROM (SELECT * EXCLUDE (s, day) FROM a UNION ALL SELECT * EXCLUDE (s, day) FROM b)",
        "SELECT DISTINCT * EXCLUDE (id, x, y, money, day) FROM a",
        "SELECT * LIKE '%o%' FROM a",
        "SELECT * NOT LIKE '%o%' FROM a",
    ]);
}

// ---- `COLUMNS` ----

#[test]
fn columns_in_expressions() {
    let t = "FROM (VALUES (1, 2, 3)) AS t (a, ab, c)";
    let both = "FROM (VALUES (1, 2)) AS t (a, b), (VALUES (3, 4)) AS u (b, c)";
    let queries = [
        (t, "COLUMNS('a')", "a ab", "1 2"),
        (t, "COLUMNS('^a$')", "a", "1"),
        (t, "COLUMNS(*)", "a ab c", "1 2 3"),
        (t, "COLUMNS(* EXCLUDE (a)) + 1", "ab c", "3 4"),
        (t, "COLUMNS(* LIKE 'a%') * 2", "a ab", "2 4"),
        (t, "COLUMNS(* REPLACE (a + 10 AS a) RENAME (c AS z))", "a ab z", "11 2 3"),
        (t, "COLUMNS(['c', 'A'])", "a c", "1 3"),
        (t, "COLUMNS(t.*)", "a ab c", "1 2 3"),
        (t, "COLUMNS(*) + COLUMNS(*)", "a ab c", "2 4 6"),
        (t, "COLUMNS('^a')::VARCHAR || '!' AS x", "x x", "1! 2!"),
        (t, "COLUMNS('(a)(.*)') AS '\\1_\\2_\\0'", "a__a a_b_ab", "1 2"),
        (t, "COLUMNS(*) + 1 AS \"\\0 + 1\"", "a + 1 ab + 1 c + 1", "2 3 4"),
        (t, "max(COLUMNS(*))", "a ab c", "1 2 3"),
        (t, "coalesce(COLUMNS('^a'), 0), 7 AS x", "a ab x", "1 2 7"),
        (both, "COLUMNS(*)", "a b b c", "1 2 3 4"),
        (both, "COLUMNS('b') + 1", "b b", "3 4"),
        ("FROM (VALUES (1, 2)) AS t (a, b) FULL JOIN (VALUES (3, 4)) AS u (b, c) USING (b) WHERE a IS NULL", "COLUMNS(*) + 1", "a b c", "NULL 4 5"),
    ];
    let queries: Vec<(String, &str, &str)> = queries.iter().map(|(from, select, names, row)| (format!("SELECT {select} {from}"), *names, *row)).collect();
    check(&queries.iter().map(|(sql, names, row)| (&sql[..], *names, *row)).collect::<Vec<_>>());
    let queries = [
        (format!("SELECT COLUMNS('z') {t}"), "no column has a name like that"),
        (format!("SELECT COLUMNS('(') {t}"), "the regular expression `(`"),
        (format!("SELECT COLUMNS(['a', 'z']) {t}"), "there is no column `z`"),
        (format!("SELECT COLUMNS('a') + COLUMNS('c') {t}"), "have to be the same"),
        (format!("SELECT COLUMNS('a') AS '\\1' {t}"), "groups"),
        (format!("SELECT COLUMNS(*) AS '\\1' {t}"), "without a regular expression"),
        (format!("SELECT COLUMNS(a) {t}"), "not supported"),
        (format!("SELECT * REPLACE (COLUMNS('^a$') AS a) {t}"), "not supported"),
        ("SELECT COLUMNS(*) + 1 FROM (SELECT 1 AS x, 2 AS x)".into(), "several columns are called `x`"),
    ];
    check_errors(&queries.iter().map(|(sql, error)| (&sql[..], *error)).collect::<Vec<_>>());
}

#[test]
fn columns_in_larger_queries() {
    let numbers = "* EXCLUDE (s, day, money)";
    let queries = [
        format!("SELECT k, max(COLUMNS({numbers})), count(*) FROM a GROUP BY k"),
        format!("SELECT k, sum(COLUMNS(* EXCLUDE (k, s, day))) FROM a GROUP BY ALL"),
        format!("SELECT id FROM a WHERE COLUMNS({numbers}) >= 0"),
        format!("SELECT id FROM a WHERE COLUMNS({numbers}) >= 0 AND k > 2 AND COLUMNS('^[xy]$') < 20"),
        "SELECT id FROM a WHERE COLUMNS(*) IS NOT NULL".into(),
        "SELECT id, k, m FROM a ORDER BY COLUMNS('^[km]$') DESC, id LIMIT 7".into(),
        format!("SELECT a.k, (SELECT count(*) FROM b WHERE b.k = a.k AND COLUMNS({numbers}) >= 0) FROM a"),
        "SELECT * FROM (SELECT COLUMNS('^[kx]$') + 1 FROM a) AS t JOIN (SELECT min(COLUMNS('^[mx]$')) FROM b GROUP BY k) AS u ON t.x > u.x".into(),
        "WITH t AS (SELECT COLUMNS('^[kmx]$') FROM a) SELECT count(COLUMNS(*)) FROM t UNION ALL SELECT max(COLUMNS(*)) FROM t".into(),
    ];
    compare_fixed("columns", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
    // DuckDB only has them in `SELECT`, `WHERE` and `ORDER BY`.
    compare_rewritten("more-columns", &[
        ("SELECT k, max(x) FROM a GROUP BY k HAVING max(COLUMNS('^[xy]$')) > 10", "SELECT k, max(x) FROM a GROUP BY k HAVING max(x) > 10 AND max(y) > 10"),
        ("SELECT k, m, max(x) FROM a GROUP BY COLUMNS('^[km]$')", "SELECT k, m, max(x) FROM a GROUP BY k, m"),
        ("SELECT id FROM a QUALIFY row_number() OVER (PARTITION BY COLUMNS('^[km]$') ORDER BY id) = 1", "SELECT id FROM a QUALIFY row_number() OVER (PARTITION BY k ORDER BY id) = 1 AND row_number() OVER (PARTITION BY m ORDER BY id) = 1"),
    ]);
}

// ---- Names from the same `SELECT` ----

#[test]
fn names_of_the_same_select() {
    compare_fixed("names", &[
        "SELECT x + 1 AS p, p * 2 AS q, q - p FROM a",
        "SELECT x + 1 AS p, P FROM a WHERE p > 5",
        "SELECT x AS p, x + 1 AS p, p FROM a",
        // Of several items with the same name, it's the last one.
        "SELECT x AS p, -x AS p FROM a WHERE p > 0 ORDER BY p, id LIMIT 5",
        "SELECT x AS p, -x AS p FROM a ORDER BY p + 1, id LIMIT 5",
        "SELECT id AS p, -id AS p FROM a QUALIFY row_number() OVER (ORDER BY p) <= 3 AND p < 0",
        "SELECT k AS p, sum(x) AS p FROM a GROUP BY k HAVING p > 5 ORDER BY p, k",
        "SELECT sum(x) AS p, k AS p FROM a GROUP BY p HAVING p > 2",
        "SELECT DISTINCT ON (p) k % 2 AS p, k AS p FROM a ORDER BY p",
        // But without `AS`, it isn't a new name, wherever it is.
        "SELECT -id AS id, id FROM a ORDER BY id LIMIT 5",
        "SELECT a.id, -b.id AS id FROM a JOIN b ON a.k = b.k ORDER BY id, a.id LIMIT 5",
        // A column of the table comes first.
        "SELECT x + 1 AS m, m, k AS x, x FROM a WHERE m > 2",
        "SELECT x + 1 AS m, count(*) FROM a GROUP BY m, x HAVING m > 2",
        // Groups.
        "SELECT sum(x) AS total, total / 2, count(*) AS n, total + n FROM a",
        "SELECT k + 1 AS p, p * 2, sum(x) AS total, total + p FROM a GROUP BY p",
        "SELECT k + 1 AS p, sum(p), count(*) FILTER (WHERE p > 3) FROM a GROUP BY k",
        "SELECT k AS p, m AS q, sum(x) AS total, total - p FROM a GROUP BY ROLLUP (k, m) HAVING total + p > 3",
        "SELECT k AS p, max(x) AS most FROM a GROUP BY k HAVING most > 5 ORDER BY most + p DESC, p",
        // Window functions.
        "SELECT id, x + 1 AS p, row_number() OVER (PARTITION BY p ORDER BY id) AS n, n * 2 FROM a",
        "SELECT id, -id AS p FROM a QUALIFY row_number() OVER (ORDER BY p) <= 3",
        "SELECT k + 1 AS p, sum(x) AS total, rank() OVER (ORDER BY total, p) AS r, r + 1 FROM a GROUP BY k",
        "SELECT k + 1 AS p, rank() OVER (ORDER BY p) AS r, r + 1 AS next FROM a GROUP BY k HAVING p > 3",
        // Subqueries, from the outside, in between and from the inside.
        "SELECT a.x + 1 AS p, (SELECT max(b.y) FROM b WHERE b.x < p) FROM a",
        "SELECT a.k + 1 AS p, EXISTS (SELECT * FROM b WHERE b.k = p) AS q FROM a WHERE p > 2",
        "SELECT id FROM a WHERE EXISTS (SELECT b.x + a.x AS p FROM b WHERE b.k = a.k AND p > 10)",
        "SELECT id FROM a WHERE EXISTS (SELECT b.k + 1 AS p FROM b WHERE p = a.k)",
        "SELECT id FROM a WHERE x IN (SELECT b.x + 1 AS p FROM b WHERE p > a.y)",
        "SELECT p, q FROM (SELECT x * 2 AS p, p + 1 AS q FROM a) WHERE q > 5",
        "SELECT a.id, t.q FROM a, LATERAL (SELECT b.x + a.x AS p, p * 2 AS q FROM b WHERE b.k = a.k AND p > 3) AS t",
        "SELECT a.id, t.q FROM a, LATERAL (SELECT sum(b.x) AS p, p * 2 AS q FROM b WHERE b.k = a.k) AS t",
        "SELECT DISTINCT k % 2 AS p, p + 1 FROM a",
        "SELECT x + 1 AS p, p + 1 AS q FROM a UNION ALL SELECT x AS p, p - 1 FROM b",
        "WITH t AS (SELECT k AS p, p + 1 AS q FROM a) SELECT t.q, u.q FROM t JOIN t AS u ON t.p = u.p",
        "SELECT a.k AS p, b.m AS q, p + q FROM a JOIN b ON a.k = b.k WHERE p + q > 3",
    ]);
    // DuckDB doesn't allow these.
    compare_rewritten("more-names", &[
        ("SELECT (SELECT max(x) FROM b) AS p, p + x FROM a", "SELECT (SELECT max(x) FROM b) AS p, (SELECT max(x) FROM b) + x FROM a"),
        ("SELECT (SELECT max(b.x) FROM b WHERE b.k = a.k) AS p, p + x FROM a WHERE p > 3", "SELECT p, p + x FROM (SELECT x, (SELECT max(b.x) FROM b WHERE b.k = a.k) AS p FROM a) WHERE p > 3"),
        // As in standard SQL, a column of the query around it comes first, but not something that's only a name there as well.
        ("SELECT a.x AS p, (SELECT max(q) FROM (SELECT b.x AS p, p + 1 AS q FROM b)) FROM a", "SELECT a.x AS p, (SELECT max(b.x + 1) FROM b) FROM a"),
        ("SELECT o.n, t.q FROM (SELECT x AS n FROM a) AS o, LATERAL (SELECT b.x AS n, n * 2 AS q FROM b) AS t", "SELECT o.n, o.n * 2 FROM (SELECT x AS n FROM a) AS o, b"),
        ("SELECT o.n FROM (SELECT x AS n FROM a) AS o WHERE EXISTS (SELECT b.x AS n FROM b WHERE n > 5)", "SELECT x FROM a WHERE x > 5 AND EXISTS (FROM b)"),
    ]);
}

#[test]
fn names_that_come_too_late() {
    check_errors(&[
        ("SELECT p * 2, a + 1 AS p FROM (VALUES (1)) AS t (a)", "there is no column `p`"),
        ("SELECT a + p AS p FROM (VALUES (1)) AS t (a)", "there is no column `p`"),
        ("SELECT t.p, a + 1 AS p FROM (VALUES (1)) AS t (a)", "there is no column `t.p`"),
        ("SELECT sum(a) AS p FROM (VALUES (1)) AS t (a) WHERE p > 1", "not supported"),
        ("SELECT sum(a) AS p, sum(p) FROM (VALUES (1)) AS t (a)", "not supported"),
        ("SELECT row_number() OVER () AS p, sum(p) OVER () FROM (VALUES (1)) AS t (a)", "not within each other"),
    ]);
}

/// Each item has two copies of the one before, or is only a bit larger.
#[test]
fn long_chains_of_names() {
    let chain = |count: usize, next: &dyn Fn(usize) -> String| (1..count).map(|i| format!("{} AS c{i}", next(i - 1))).collect::<Vec<_>>().join(", ");
    let engine = engine();
    let sum = format!("SELECT a AS c0, {}, c400 + 1 AS last FROM (VALUES (1)) AS t (a)", chain(401, &|i| format!("c{i} + 1")));
    let (_, rows_of_sum) = rows(&engine, &sum).unwrap();
    assert!(rows_of_sum[0].ends_with(" 402"), "{rows_of_sum:?}");
    let doubled = format!("SELECT a AS c0, {} FROM (VALUES (0)) AS t (a)", chain(60, &|i| format!("c{i} + c{i}")));
    let error = rows(&engine, &doubled).unwrap_err();
    assert!(error.to_string().contains("too large to plan"), "{error}");
}

// ---- `GROUP BY ALL` ----

#[test]
fn group_by_all() {
    compare_fixed("group-by-all", &[
        "SELECT k, sum(x) FROM a GROUP BY ALL",
        "SELECT k + 1 AS p, s, count(*) FROM a GROUP BY ALL HAVING count(*) > 1",
        "SELECT k, 5, count(*) FROM a GROUP BY ALL ORDER BY ALL",
        "SELECT count(*), max(x) FROM a GROUP BY ALL",
        "SELECT count(*), max(x) FROM a WHERE k > 100 GROUP BY ALL",
        "SELECT k, m FROM a GROUP BY ALL",
        "SELECT k FROM a GROUP BY ALL HAVING count(*) > 1 ORDER BY sum(x), k",
        "SELECT * EXCLUDE (id, x, y, day), count(*) FROM a GROUP BY ALL",
        "SELECT * EXCLUDE (id, y, day, money) REPLACE (sum(x) AS x) FROM a GROUP BY ALL",
        "SELECT * EXCLUDE (id, y, day, money) REPLACE (x // 10 AS x), count(*) FROM a GROUP BY ALL",
        "SELECT a.* EXCLUDE (id, x, y, day, money), b.m, count(*) FROM a JOIN b ON a.k = b.k GROUP BY ALL",
        "SELECT k, rank() OVER (ORDER BY sum(x)) FROM a GROUP BY ALL",
        "SELECT k, (SELECT max(b.x) FROM b WHERE b.k = a.k) AS p, count(*) FROM a GROUP BY ALL",
        "SELECT id, (SELECT sum(b.x) FROM b WHERE b.k = a.k GROUP BY ALL) FROM a",
        "SELECT a.id, t.n FROM a, LATERAL (SELECT b.m, count(*) AS n FROM b WHERE b.k = a.k GROUP BY ALL) AS t",
    ]);
    // In DuckDB, these are errors.
    compare_rewritten("group-by-more", &[
        ("SELECT k AS p, sum(x) AS total, total + p FROM a GROUP BY ALL", "SELECT k AS p, sum(x) AS total, total + p FROM a GROUP BY k"),
        ("SELECT k, k + sum(x) FROM a GROUP BY ALL", "SELECT k, k + sum(x) FROM a GROUP BY k"),
        ("SELECT k, rank() OVER (ORDER BY sum(x), k) FROM a GROUP BY ALL", "SELECT k, rank() OVER (ORDER BY sum(x), k) FROM a GROUP BY k"),
        ("SELECT k, rank() OVER (ORDER BY k) FROM a GROUP BY ALL", "SELECT k, rank() OVER (ORDER BY k) FROM a GROUP BY k"),
    ]);
    check_errors(&[("SELECT a + sum(b) FROM (VALUES (1, 2)) AS t (a, b) GROUP BY ALL", "column `a` is neither in `GROUP BY`")]);
}

// ---- Other ways to write something ----

#[test]
fn from_first() {
    compare_fixed("from-first", &[
        "FROM a",
        "FROM a WHERE x > 5",
        "FROM a SELECT k, x WHERE x > 5",
        "FROM a JOIN b USING (k) SELECT a.id, b.id WHERE a.x > b.x",
        "FROM a WHERE x > 5 ORDER BY id LIMIT 3",
        "FROM a SELECT k, count(*) GROUP BY k HAVING count(*) > 1",
        "WITH t AS (FROM a WHERE k > 2), u AS (FROM b SELECT k) FROM t JOIN u USING (k)",
        "SELECT count(*) FROM (FROM a WHERE x > 5)",
        "SELECT id FROM a WHERE EXISTS (FROM b WHERE b.k = a.k)",
        "SELECT id, (FROM b SELECT max(x)) FROM a WHERE k IN (FROM b SELECT m)",
        "FROM a UNION ALL FROM b WHERE k = 1",
        "(FROM a) EXCEPT (FROM b)",
        "FROM (FROM a SELECT k, x WHERE x > 5) AS t JOIN (FROM b SELECT max(x) AS most GROUP BY k) AS u ON t.x < u.most SELECT t.k, count(*) GROUP BY t.k ORDER BY t.k LIMIT 5",
        "FROM a SELECT * EXCLUDE (id), id UNION ALL FROM b SELECT * EXCEPT (id), id",
        "SELECT trim(BOTH FROM s), extract(YEAR FROM day), substring(s FROM 2) FROM a",
    ]);
}

#[test]
fn small_functions() {
    check(&[
        ("SELECT if(1 > 0, 'a', 'b') AS a, if(NULL, 1, 2.5) AS b, if(a > 1, 1, NULL) AS c FROM (VALUES (1)) AS t (a)", "a b c", "a 2.5 NULL"),
        // Only what's picked can fail.
        ("SELECT if(a = 0, 'none', 'x' || 10 // a) AS a FROM (VALUES (0)) AS t (a)", "a", "none"),
        ("SELECT 0x1F AS a, 0Xff AS b, 0x7fffffffffffffff AS c, -0x10 AS d, 0b101 AS e, 0o17 AS f", "a b c d e f", "31 255 9223372036854775807 -16 5 15"),
        ("SELECT 0x1ffffffffffffffff AS a", "a", "36893488147419103231"),
        ("SELECT -9223372036854775808 AS a, -(-9223372036854775807) AS b", "a b", "-9223372036854775808 9223372036854775807"),
        ("SELECT 1_000 AS a, 1_000.5 AS b, 0xff_ff AS c, 1_0e1 AS d", "a b c d", "1000 1000.5 65535 100.0"),
        ("SELECT a, b, FROM (VALUES (1, 2, ), ) AS t (a, b, ) GROUP BY a, b, ORDER BY a, b,", "a b", "1 2"),
        ("SELECT greatest(1, 2, ) AS a, 1 IN (1, 2, ) AS b, [1, 2, ] AS c", "a b c", "2 true [1, 2]"),
    ]);
    check(&[
        ("SELECT md5('abc') AS a, md5('') AS b, md5(NULL) AS c", "a b c", "900150983cd24fb0d6963f7d28e17f72 d41d8cd98f00b204e9800998ecf8427e NULL"),
        ("SELECT hash(1) = hash(1::BIGINT) AS a, hash(1) = hash(2) AS b, hash('-0'::DOUBLE) = hash(0::DOUBLE) AS c, hash(1.5::REAL) = hash(1.5::DOUBLE) AS d", "a b c d", "true false true true"),
        ("SELECT hash(NULL) = hash(NULL::VARCHAR) AS a, hash(1, 2) = hash(2, 1) AS b, hash([1, 2]) = hash([1, 2]) AS c, hash('a', 'b') = hash('ab', '') AS d", "a b c d", "true false true false"),
    ]);
    compare_fixed("md5", &["SELECT id, md5(s), md5(repeat(s, 5)) FROM a", "SELECT md5(s) AS h, count(*) FROM a GROUP BY h HAVING h LIKE '%a%'", "SELECT md5(k::VARCHAR || s) FROM a ORDER BY id LIMIT 5"]);
    // There are far fewer rows than numbers.
    compare_rewritten("hash", &[
        ("SELECT count(DISTINCT hash(k, m, s, day, money)) FROM a", "SELECT count(*) FROM (SELECT DISTINCT k, m, s, day, money FROM a)"),
        ("SELECT a.id, b.id FROM a JOIN b ON hash(a.k, a.s) = hash(b.m, b.s)", "SELECT a.id, b.id FROM a JOIN b ON a.k IS NOT DISTINCT FROM b.m AND a.s IS NOT DISTINCT FROM b.s"),
        ("SELECT id FROM a WHERE hash(s) >= 0 AND hash(k, id) % 10 BETWEEN 0 AND 9", "SELECT id FROM a"),
        ("SELECT max(hash(s)) = max(hash(t)) FROM (SELECT s, s AS t FROM a ORDER BY id)", "SELECT count(*) > 0 OR NULL FROM a"),
    ]);
    check_errors(&[("SELECT if(1 > 0, 1)", "not supported")]);
}
