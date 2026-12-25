//! Window functions, compared with DuckDB.

use crate::{common::*, subqueries::compare_fixed};
use compiler::Error;

/// Aggregates over all rows of a partition, which are groupings that are joined with their own rows.
#[test]
fn whole_partitions() {
    compare_fixed("whole-partitions", &[
        "SELECT id, sum(x) OVER (PARTITION BY k) FROM a",
        "SELECT id, sum(x) OVER (PARTITION BY k, s), count(*) OVER (PARTITION BY s, k), min(money) OVER (PARTITION BY k % 3) FROM a",
        "SELECT id, count(*) OVER (), max(s) OVER (), avg(x) OVER (), min(day) OVER (), sum(money) OVER () FROM a",
        "SELECT id, x - avg(x) OVER (PARTITION BY m) AS d FROM a WHERE x > 3 ORDER BY d, id",
        "SELECT id, count(DISTINCT x) OVER (PARTITION BY k), sum(DISTINCT x) OVER (), median(x) OVER (PARTITION BY k), stddev(x) OVER (PARTITION BY s) FROM a",
        "SELECT id, count(*) FILTER (WHERE x > 5) OVER (PARTITION BY k), sum(x) FILTER (WHERE s = 'x') OVER (PARTITION BY k), median(x) FILTER (WHERE x > 5) OVER () FROM a",
        // An order makes no difference for these.
        "SELECT id, sum(x) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM a",
        "SELECT id, sum(x) OVER (ORDER BY y RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM a",
        // Keys that are the same for all rows, or that come twice.
        "SELECT id, count(*) OVER (PARTITION BY 1), sum(x) OVER (PARTITION BY k, k, 'x'), count(*) OVER (PARTITION BY NULL) FROM a",
        "SELECT id, sum(x) OVER (PARTITION BY CASE WHEN x > 5 THEN k END), count(s) OVER (PARTITION BY upper(s), day) FROM a",
        "SELECT *, count(*) OVER (PARTITION BY k) FROM a",
        "SELECT sum(x) OVER (PARTITION BY k) FROM a",
        // Several places, and names.
        "SELECT id FROM a ORDER BY sum(x) OVER (PARTITION BY k), id LIMIT 7",
        "SELECT id, sum(x) OVER w, count(*) OVER (w), max(x) OVER v FROM a WINDOW w AS (PARTITION BY k), v AS (PARTITION BY m) ORDER BY count(*) OVER (PARTITION BY k), id",
        "SELECT DISTINCT k, count(*) OVER (PARTITION BY k) FROM a",
        "SELECT id, sum(x) OVER (PARTITION BY k) + 1 FROM a QUALIFY sum(x) OVER (PARTITION BY k) > 20",
        "SELECT id, sum(x) OVER (PARTITION BY k) AS total FROM a WHERE x > 0 QUALIFY total > 20 AND id < 50 ORDER BY id",
        "SELECT id FROM a QUALIFY x = max(x) OVER (PARTITION BY k)",
        // Of joins, groups, and results of other queries.
        "SELECT a.id, b.id, sum(a.x) OVER (PARTITION BY b.m), count(*) OVER (PARTITION BY a.k) FROM a JOIN b ON a.k = b.k AND a.x < b.x",
        "SELECT a.id, b.id, count(b.x) OVER (PARTITION BY b.m) FROM a LEFT JOIN b ON a.id = b.id",
        "SELECT k, sum(x), sum(sum(x)) OVER (), sum(sum(x)) OVER (PARTITION BY k % 2), 100 * sum(x) / sum(sum(x)) OVER (PARTITION BY k % 2) FROM a GROUP BY k",
        "SELECT k, m, count(*) AS n, max(count(*)) OVER (PARTITION BY k) FROM a GROUP BY k, m HAVING n > 1 AND k > 1",
        "SELECT k, count(*) OVER () FROM a GROUP BY k HAVING sum(x) > (SELECT avg(x) FROM b) QUALIFY count(*) OVER (PARTITION BY k % 2) > 1",
        "SELECT k FROM a GROUP BY k ORDER BY sum(max(x)) OVER (PARTITION BY k % 2), k",
        "SELECT sum(count(*)) OVER () FROM a",
        "SELECT k, count(*) OVER (PARTITION BY k % 2) FROM (SELECT k FROM a GROUP BY k ORDER BY k LIMIT 5) AS t",
        "SELECT id, count(*) OVER (PARTITION BY k) FROM (SELECT * FROM a UNION ALL SELECT * FROM b) AS t",
        "SELECT x, count(*) OVER (PARTITION BY x) FROM (VALUES (1), (2), (1), (NULL)) AS t (x)",
        "SELECT count(*) OVER (), 5",
    ]);
}

#[test]
fn whole_partitions_within_other_queries() {
    compare_fixed("within-others", &[
        // Over the groups of several sets, where a key can be missing.
        "SELECT k, m, grouping(k, m), sum(x), sum(sum(x)) OVER (PARTITION BY grouping(k) + grouping(m)), count(*) OVER (PARTITION BY k) FROM a GROUP BY ROLLUP (k, m)",
        "SELECT k, m, sum(x) FROM a GROUP BY CUBE (k, m) QUALIFY max(sum(x)) OVER (PARTITION BY grouping(m), CASE WHEN grouping(m) = 0 THEN k END) = sum(x)",
        "SELECT k, max(n) FROM (SELECT k, count(*) OVER (PARTITION BY k) AS n FROM a) AS t GROUP BY k",
        "SELECT id, n FROM (SELECT id, k, sum(x) OVER (PARTITION BY k) AS n FROM a) AS t WHERE k > 2 AND id < 100",
        "SELECT t.id, b.id FROM (SELECT id, k, max(x) OVER (PARTITION BY k) AS n FROM a) AS t JOIN b ON t.k = b.k AND b.x > t.n",
        "WITH t AS (SELECT id, k, x, sum(x) OVER (PARTITION BY k) AS n FROM a) SELECT p.id, q.id FROM t AS p JOIN t AS q ON p.n = q.x",
        "SELECT id, sum(n) OVER (PARTITION BY k) FROM (SELECT id, k, count(*) OVER (PARTITION BY m) AS n FROM a) AS t",
        "SELECT id FROM a WHERE x IN (SELECT max(x) OVER (PARTITION BY k) FROM b)",
        "SELECT id, (SELECT max(n) FROM (SELECT count(*) OVER (PARTITION BY k) AS n FROM b) AS t) FROM a",
        "SELECT id, sum((SELECT max(x) FROM b WHERE b.k = a.k)) OVER (PARTITION BY m) FROM a",
        "SELECT id, count(*) OVER (PARTITION BY (SELECT count(*) FROM b WHERE b.k = a.k)) FROM a",
        "SELECT sum(x) OVER (PARTITION BY k) FROM a UNION ALL SELECT count(*) OVER () FROM b",
        // Each row of the outer query has partitions of its own.
        "SELECT id, (SELECT max(n) FROM (SELECT count(*) OVER (PARTITION BY m) AS n FROM b WHERE b.k = a.k) AS t) FROM a",
        "SELECT id, (SELECT sum(x) OVER () FROM b WHERE b.k = a.k ORDER BY id LIMIT 1) FROM a",
        "SELECT id FROM a WHERE x IN (SELECT max(x) OVER () FROM b WHERE b.k = a.k)",
        "SELECT id FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k QUALIFY count(*) OVER (PARTITION BY m) > 1)",
        "SELECT id, (SELECT sum(b.x + a.x) OVER (PARTITION BY m) FROM b WHERE b.k < a.k ORDER BY id LIMIT 1) FROM a",
        "SELECT a.id, t.id, t.n FROM a, LATERAL (SELECT id, count(*) OVER (PARTITION BY m) AS n FROM b WHERE b.k = a.k) AS t",
    ]);
}

/// What can't be right, or isn't possible yet, has an error that says so.
#[test]
fn errors() {
    let mut engine = engine();
    engine.add("t", crate::memory::table(&columns(10, 1)));
    let error = |sql: &str| match engine.query(sql) {
        Err(runtime::Error::Compiler(error)) => error,
        other => panic!("{sql}: {:?}", other.map(|result| result.names)),
    };
    for sql in [
        "SELECT count(*) FROM t WHERE count(*) OVER () > 1",
        "SELECT count(*) FROM t GROUP BY count(*) OVER ()",
        "SELECT count(*) FROM t HAVING count(*) OVER () > 1",
        "SELECT sum(count(*) OVER ()) FROM t",
        "SELECT sum(count(*) OVER ()) OVER () FROM t",
        "SELECT 1 FROM t AS a JOIN t AS b ON count(*) OVER () = 1",
        "SELECT 1 AS n FROM t QUALIFY n = 1",
        "SELECT count(*) OVER (w PARTITION BY 1) FROM t WINDOW w AS (ORDER BY 1)",
        "SELECT count(*) OVER (w ORDER BY 1) FROM t WINDOW w AS (ORDER BY 1)",
        "SELECT count(*) OVER (w) FROM t WINDOW w AS (ROWS 1 PRECEDING)",
        "SELECT count(*) OVER () FROM t WINDOW w AS (), W AS ()",
        "SELECT nothing(1) OVER () FROM t",
    ] {
        assert!(matches!(error(sql), Error::Unsupported(_)), "{sql}: {:?}", error(sql));
    }
    assert!(matches!(error("SELECT count(*) OVER w FROM t"), Error::UnknownWindow(name) if name == "w"));
    assert!(matches!(error("SELECT count(*) OVER v FROM t WINDOW w AS (v), v AS ()"), Error::UnknownWindow(name) if name == "v"));
}
