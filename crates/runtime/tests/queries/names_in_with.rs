//! What names mean within a query of `WITH` or a view: whatever they mean where it's written, and never something of the query that uses it. An alias in there can have the name of a column that the other
//! query has as well, which is the usual case if that one reads the same rows.

use super::{common::*, conveniences::{check_errors_of, rows}, subqueries::compare_fixed};
use runtime::Options;

/// In all of these, `f` is an alias in the `WITH`, and also a column of the outer rows wherever a subquery reads it once more.
#[test]
fn aliases() {
    compare_fixed("names-in-with", &[
        "WITH w AS (SELECT id, x * 2 AS f FROM a WHERE f > 10) SELECT id, f, (SELECT count(*) FROM w) FROM w",
        "WITH w AS (SELECT id, x * 2 AS f FROM a WHERE f > 10) SELECT id FROM w WHERE (SELECT count(*) FROM w) > 20",
        "WITH w AS (SELECT k, count(*) AS f FROM a GROUP BY k HAVING f > 3) SELECT k, f, (SELECT count(*) FROM w), (SELECT sum(f) FROM w) FROM w",
        "WITH w AS (SELECT id, row_number() OVER (ORDER BY id) AS f FROM a QUALIFY f > 5) SELECT id, f, (SELECT count(*) FROM w) FROM w",
        "WITH w AS (SELECT x % 3 AS f, count(*) AS n FROM a GROUP BY f) SELECT f, n, (SELECT count(*) FROM w), (SELECT max(n) FROM w AS v WHERE v.f <> w.f) FROM w",
        "WITH w AS (SELECT id, -id AS f FROM a ORDER BY f LIMIT 3) SELECT f, (SELECT sum(id) FROM w), EXISTS (SELECT * FROM w WHERE id = 1) FROM w",
        "WITH w AS (SELECT id, 7 - id AS f FROM a ORDER BY abs(f), id LIMIT 3) SELECT f, (SELECT sum(id) FROM w) FROM w",
        "WITH w AS (SELECT DISTINCT ON (f) x % 4 AS f, id FROM a ORDER BY f, id) SELECT f, (SELECT sum(id) FROM w) FROM w",
        "WITH w AS (SELECT id, x * 2 AS f, f + 1 AS g FROM a) SELECT id, f, g, (SELECT sum(g) FROM w), (SELECT min(f) FROM w) FROM w",
        "WITH w AS (SELECT id, x AS f, sum(x) OVER (ORDER BY id) AS g FROM a WHERE f > 0) SELECT id, f, g, (SELECT max(g) FROM w) FROM w",
        "WITH w AS (SELECT id, x AS f FROM a WHERE f > 3 UNION ALL SELECT id, y AS f FROM b WHERE f < 3) SELECT f, (SELECT count(*) FROM w) FROM w",
        // In every place where a subquery can be.
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id FROM w WHERE f IN (SELECT f FROM w WHERE id < 50)",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id FROM w WHERE f >= ALL (SELECT f FROM w WHERE f IS NOT NULL)",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id, EXISTS (SELECT * FROM w AS v WHERE v.k = w.k AND v.id > w.id) FROM w",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id, (SELECT v.f FROM w AS v WHERE v.k = w.k AND v.id <= w.id ORDER BY v.id DESC LIMIT 1) FROM w",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT k, max(f) FROM w GROUP BY k HAVING max(f) >= (SELECT avg(f) FROM w)",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT w.id, b.id FROM w JOIN b ON b.k = w.k AND b.id < (SELECT count(*) FROM w)",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT w.id, b.id FROM b LEFT JOIN w ON b.k = w.k AND b.id < (SELECT count(*) FROM w)",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT w.id, q.n, q.g FROM w, LATERAL (SELECT count(*) AS n, max(f) AS g FROM w AS v WHERE v.k = w.k) AS q",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT w.id, q.n FROM w, LATERAL (SELECT (SELECT count(*) FROM w) + w.id AS n) AS q",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id, (SELECT (SELECT count(*) FROM w) + count(*) FROM b WHERE b.k = w.k) FROM w",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id, (SELECT count(*) FROM (SELECT * FROM w) AS q) FROM w",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id, (SELECT sum(n) FROM (SELECT q.k, count(*) AS n FROM w AS q JOIN b ON b.k = q.k GROUP BY q.k) AS r WHERE r.k = w.k) FROM w",
        "WITH w AS (SELECT id, k, x * 2 AS f FROM a WHERE f > 10) SELECT id, CASE WHEN f > 20 THEN (SELECT count(*) FROM w) ELSE (SELECT min(f) FROM w) END FROM w ORDER BY (SELECT count(*) FROM w), id",
        // Of other names from `WITH`.
        "WITH v AS (SELECT id, x AS f FROM a WHERE f > 3), w AS (SELECT v.id, v.f, (SELECT count(*) FROM v) AS n FROM v WHERE f > 5) SELECT id, f, n, (SELECT max(n) FROM w), (SELECT count(*) FROM v) FROM w",
        "WITH w AS (WITH v AS (SELECT id, x * 2 AS f FROM a WHERE f > 10) SELECT id, f, (SELECT count(*) FROM v) AS n FROM v) SELECT f, n, (SELECT sum(n) FROM w) FROM w",
        "WITH w AS (SELECT id, x * 2 AS f FROM a WHERE f > 10) SELECT id, (WITH v AS (SELECT id, f - 1 AS g FROM w WHERE g > 20) SELECT count(*) FROM v), (SELECT max(g) FROM (SELECT f - 1 AS g FROM w WHERE g > 20) AS v) FROM w",
        "WITH RECURSIVE r AS (SELECT 1 AS n, 10 AS f UNION ALL SELECT n + 1, f - 1 FROM r WHERE n < 5) SELECT n, f, (SELECT count(*) FROM r), (SELECT sum(f) FROM r WHERE n > 2) FROM r",
    ]);
}

/// A `WITH` in a subquery can use what's around that subquery, however far in it's used itself.
#[test]
fn outer_columns_that_are_meant() {
    compare_fixed("names-from-around-with", &[
        "SELECT id, (WITH w AS (SELECT b.x AS g FROM b WHERE b.k = a.k AND g > 1) SELECT count(*) FROM w) FROM a",
        "SELECT id, (WITH w AS (SELECT b.x AS g FROM b WHERE b.k = a.k) SELECT count(*) FROM w WHERE g >= (SELECT avg(g) FROM w)) FROM a",
        "SELECT id, (WITH w AS (SELECT b.x AS g FROM b WHERE b.k = a.k) SELECT sum(g) FROM (SELECT * FROM w) AS q) FROM a",
        "SELECT id, (WITH w AS (SELECT b.x AS g FROM b WHERE b.k = a.k AND g > 1) SELECT (SELECT count(*) FROM w) + (SELECT coalesce(max(g), 0) FROM w)) FROM a",
        "SELECT id, (WITH v AS (SELECT b.id, b.x AS g FROM b WHERE b.k = a.k), w AS (SELECT g + a.m AS h FROM v WHERE g < (SELECT max(g) FROM v)) SELECT max(h) FROM w) FROM a",
        // Aggregates can belong there as well, and have to be counted from where they are written.
        "SELECT k, (WITH w AS (SELECT (SELECT min(a.x) FROM (SELECT 7) AS b) AS c) SELECT c FROM (SELECT * FROM w) AS q) FROM a GROUP BY k",
        "SELECT k, count(*), (WITH w AS (SELECT (SELECT count(a.x) FROM (SELECT 7) AS b) AS c) SELECT c FROM (SELECT * FROM w) AS q) FROM a GROUP BY k",
        "SELECT k, (WITH w AS (SELECT max(a.x) AS c) SELECT (SELECT c FROM w)) FROM a GROUP BY k",
        "SELECT k, (WITH w AS (SELECT b.id FROM b WHERE b.x < max(a.x)) SELECT count(*) FROM w) FROM a GROUP BY k",
    ]);
    let engine = make_engine(Options { threads: 2, ..Default::default() });
    let from = "FROM (VALUES (1), (1), (2)) AS t(x) GROUP BY t.x ORDER BY t.x";
    for (select, expected) in [
        ("SELECT t.x, (WITH w AS (SELECT (SELECT min(t.x) FROM (SELECT 7) AS b) AS c) SELECT c FROM (SELECT * FROM w) AS q)", ["1 1", "2 2"]),
        ("SELECT t.x, count(*), (WITH w AS (SELECT (SELECT count(t.x) FROM (SELECT 7) AS b) AS c) SELECT c FROM (SELECT * FROM w) AS q)", ["1 2 2", "2 1 1"]),
        ("SELECT t.x, (WITH w AS (SELECT (SELECT sum(t.x) FROM (SELECT 7) AS b) AS c) SELECT (SELECT c FROM w))", ["1 2", "2 2"]),
    ] {
        assert_eq!(rows(&engine, &format!("{select} {from}")).unwrap_or_else(|error| panic!("{select}: {error}")).1, expected, "{select}");
    }
}

#[test]
fn views() {
    let engine = make_engine(Options { threads: 2, ..Default::default() });
    for (sql, expected) in [
        ("CREATE VIEW w AS SELECT i, i * 2 AS f FROM generate_series(1, 9) AS g(i) WHERE f > 10; SELECT i, f, (SELECT count(*) FROM w) FROM w ORDER BY i", "6 12 4|7 14 4|8 16 4|9 18 4"),
        ("CREATE VIEW w AS SELECT i % 3 AS k, count(*) AS f FROM generate_series(1, 10) AS g(i) GROUP BY k HAVING f > 3; SELECT k, f, (SELECT count(*) FROM w) FROM w", "1 4 1"),
        ("CREATE VIEW v AS SELECT i AS f FROM generate_series(1, 9) AS g(i) WHERE f > 5; CREATE VIEW w AS SELECT f, (SELECT count(*) FROM v) AS n FROM v WHERE n = 4; SELECT f, n, (SELECT sum(n) FROM w) FROM w ORDER BY f LIMIT 1", "6 4 16"),
    ] {
        assert_eq!(rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1.join("|"), expected, "{sql}");
    }
}

/// A name that isn't there is an error, although the query that uses the `WITH` has such a column.
#[test]
fn unknown_names() {
    let engine = make_engine(Options { threads: 2, ..Default::default() });
    let t = "(VALUES (1, 2), (4, 5)) AS t (z, n)";
    let named = |rest: &str, around: &str| format!("WITH w AS (SELECT i FROM generate_series(1, 9) AS g(i) {rest}) SELECT z, {around} FROM {t}");
    let errors: Vec<(String, &str)> = vec![
        (named("WHERE z > 3", "(SELECT count(*) FROM w)"), "`z`"), (named("WHERE t.z > 3", "(SELECT count(*) FROM w)"), "`t.z`"), (named("ORDER BY z", "(SELECT count(*) FROM w)"), "`z`"),
        (named("WHERE z > 3", "EXISTS (SELECT * FROM w)"), "`z`"), (named("WHERE z > 3", "z IN (SELECT i FROM w)"), "`z`"), (named("WHERE z > 3", "(SELECT (SELECT count(*) FROM w) + n)"), "`z`"),
        (named("QUALIFY row_number() OVER (ORDER BY z) < 3", "(SELECT count(*) FROM w)"), "`z`"), (named("GROUP BY i HAVING max(z) > 3", "(SELECT count(*) FROM w)"), "`z`"),
        (format!("WITH w AS (SELECT i, z FROM generate_series(1, 9) AS g(i)) SELECT (SELECT count(*) FROM w) FROM {t}"), "`z`"),
        (format!("WITH w AS (SELECT i, z FROM generate_series(1, 9) AS g(i)) SELECT q.n FROM {t}, LATERAL (SELECT count(*) AS n FROM w) AS q"), "`z`"),
        (format!("WITH v AS (SELECT z + 1 AS y), w AS (SELECT y FROM v) SELECT (SELECT y FROM w) FROM {t}"), "`z`"),
        (format!("CREATE VIEW w AS SELECT i, z FROM generate_series(1, 9) AS g(i); SELECT (SELECT count(*) FROM w) FROM {t}"), "`z`"),
        // That would be right, but names can't be passed on through a query that has the same one.
        (format!("SELECT z, (WITH w AS (SELECT count(*) AS c FROM generate_series(1, 9) AS g(i) WHERE i < t.z) SELECT max((SELECT c FROM w) + t.n) FROM (VALUES (7, 1)) AS t (z, n)) FROM {t}"), "has a column with that name as well"),
    ];
    check_errors_of(&engine, &errors.iter().map(|(sql, error)| (&sql[..], *error)).collect::<Vec<_>>());
}

/// Two columns of a subquery can have the same name until somebody uses it. Which queries work is the same as in PostgreSQL.
#[test]
fn same_names() {
    let engine = make_engine(Options { threads: 2, ..Default::default() });
    let both = "SELECT * FROM (SELECT 1 AS id, 2 AS x) AS a JOIN (SELECT 4 AS id, 3 AS y) AS b ON true";
    let sql = |sql: &str| sql.replace("BOTH", both);
    for (query, expected) in [
        ("SELECT * FROM (BOTH)", "1 2 4 3"),
        ("SELECT q.*, x + y FROM (BOTH) AS q ORDER BY x", "1 2 4 3 5"),
        ("SELECT x, y, count(*) FROM (BOTH) WHERE x < y GROUP BY ALL", "2 3 1"),
        ("WITH q AS (BOTH) SELECT p.x, q.y FROM q JOIN q AS p USING (x)", "2 3"),
        ("CREATE VIEW q AS BOTH; SELECT x, (SELECT count(*) FROM q) FROM q", "2 1"),
        ("SELECT * EXCLUDE (id) FROM (BOTH)", "2 3"),
        ("SELECT * FROM (SELECT DISTINCT * FROM (BOTH)) UNION ALL SELECT 5, 6, 7, 8", "1 2 4 3|5 6 7 8"),
        // Another name for the first one, or for the value that's sorted.
        ("SELECT id, k FROM (BOTH) AS q (k)", "4 1"),
        ("SELECT x AS id FROM (BOTH) ORDER BY id", "2"),
        ("WITH q (id, id) AS (SELECT 1, 2) SELECT count(*) FROM q", "1"),
        // These only have a single one.
        ("SELECT id FROM (SELECT * FROM (SELECT 1 AS id, 2 AS x) AS a JOIN (SELECT 1 AS id, 3 AS y) AS b USING (id))", "1"),
        ("SELECT id FROM (SELECT * FROM (SELECT 1 AS id, 2 AS x) AS a NATURAL FULL JOIN (SELECT 1 AS id, 3 AS y) AS b)", "1"),
    ] {
        assert_eq!(rows(&engine, &sql(query)).unwrap_or_else(|error| panic!("{query}: {error}")).1.join("|"), expected, "{query}");
    }
    let of_q = "the name `id` is ambiguous, because several columns of `q` have it. In there, all but one of them need another name, such as with `AS`, or can be left out";
    let errors: Vec<(String, &str)> = [
        ("SELECT id FROM (BOTH) AS q", of_q),
        ("SELECT q.id FROM (BOTH) AS q", of_q),
        ("WITH q AS (BOTH) SELECT ID FROM q", "the name `ID` is ambiguous, because several columns of `q` have it"),
        ("CREATE VIEW q AS BOTH; SELECT id FROM q", of_q),
        ("SELECT id FROM (BOTH)", "several columns of the subquery have it"),
        ("SELECT id FROM (VALUES (1, 2)) AS q (id, id)", of_q),
        ("SELECT id FROM (SELECT 1 AS id, 2 AS id UNION ALL SELECT 3, 4) AS q", of_q),
        // Also if both are the same.
        ("SELECT id FROM (SELECT *, id FROM (SELECT 1 AS id)) AS q", of_q),
        ("SELECT id FROM (SELECT a.*, b.* FROM (SELECT 1 AS id) AS a JOIN (SELECT 1 AS id) AS b USING (id)) AS q", of_q),
        // Everywhere in a query.
        ("SELECT * FROM (BOTH) AS q ORDER BY id", of_q),
        ("SELECT x FROM (BOTH) AS q ORDER BY q.id", of_q),
        ("SELECT x FROM (BOTH) AS q WHERE id = 1 OR true", of_q),
        ("SELECT x AS id FROM (BOTH) AS q GROUP BY id", of_q),
        ("SELECT max(id) FROM (BOTH) AS q", of_q),
        ("SELECT row_number() OVER (ORDER BY id) FROM (BOTH) AS q", of_q),
        ("SELECT * FROM (BOTH) AS q JOIN (SELECT 1 AS id) AS c USING (id)", of_q),
        ("SELECT * FROM (SELECT 1 AS id) AS c JOIN (BOTH) AS q USING (id)", of_q),
        ("SELECT * FROM (SELECT 1 AS id) AS c NATURAL JOIN (BOTH) AS q", of_q),
        ("SELECT * FROM (BOTH) AS q JOIN (SELECT 1 AS z) AS c ON q.id = z", of_q),
        ("SELECT 1 WHERE 1 IN (SELECT id FROM (BOTH) AS q)", of_q),
        // It's never the column of the query around it.
        ("SELECT (SELECT 1 FROM (BOTH) AS q WHERE id = 1) FROM (SELECT 7 AS id)", of_q),
    ]
    .into_iter()
    .map(|(query, error)| (sql(query), error))
    .collect();
    check_errors_of(&engine, &errors.iter().map(|(sql, error)| (&sql[..], *error)).collect::<Vec<_>>());
}
