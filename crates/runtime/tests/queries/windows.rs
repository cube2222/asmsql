//! Window functions, compared with DuckDB.

use crate::{common::*, conveniences, memory::table, subqueries::compare_fixed};
use compiler::Error;
use runtime::{Engine, Options, SortOptions, Type};

/// Each row has the first part of the text or the list of its partition, so there's only one of these.
#[test]
fn growing_texts() {
    compare_fixed("growing-texts", &[
        "SELECT id, string_agg(s, ',') OVER (PARTITION BY k ORDER BY id) FROM a",
        "SELECT id, string_agg(s, '') OVER (ORDER BY id DESC), string_agg(s, ' <é> ') OVER (PARTITION BY m ORDER BY id RANGE UNBOUNDED PRECEDING) FROM a",
        "SELECT id, string_agg(s || 'ł€', ', ') FILTER (WHERE x > 3) OVER (PARTITION BY k ORDER BY id) FROM a",
        "SELECT id, string_agg(x::VARCHAR, '-') OVER (ORDER BY id GROUPS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW), sum(x) OVER (ORDER BY id) FROM a",
        "SELECT id, array_agg(x) OVER (PARTITION BY k ORDER BY id), array_agg(s) OVER w, list(id) OVER w FROM a WINDOW w AS (ORDER BY id)",
        "SELECT id, array_agg(x) FILTER (WHERE x > 3) OVER (PARTITION BY k ORDER BY id) FROM a",
        // Rows with the same key are in each other's frame, in any order.
        "SELECT id, length(string_agg(s, ',') OVER (PARTITION BY m ORDER BY k)), array_length(array_agg(s) OVER (ORDER BY k, x)) FROM a",
        "SELECT id FROM a QUALIFY length(string_agg(s, ',') OVER (PARTITION BY k ORDER BY id)) > 3 ORDER BY string_agg(s, ',') OVER (PARTITION BY k ORDER BY id), id",
        // Frames of all kinds.
        "SELECT id, string_agg(s, ',') OVER (PARTITION BY k ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW), array_agg(s) OVER (PARTITION BY k ORDER BY id ROWS 2 PRECEDING) FROM a",
        "SELECT id, string_agg(s, '') OVER (ORDER BY id DESC ROWS BETWEEN 1 PRECEDING AND 3 FOLLOWING), string_agg(s, 'é') OVER (ORDER BY id ROWS BETWEEN 4 PRECEDING AND 2 PRECEDING) FROM a",
        "SELECT id, string_agg(s, ', ') OVER (PARTITION BY m ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING), list(x) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING) FROM a",
        "SELECT id, string_agg(s, ',') FILTER (WHERE x > 3) OVER (ORDER BY id ROWS 3 PRECEDING), array_agg(x) FILTER (WHERE x > 3) OVER (PARTITION BY k ORDER BY id ROWS 1 PRECEDING) FROM a",
        "SELECT id, string_agg(s, ',') OVER (ORDER BY id RANGE BETWEEN 5 PRECEDING AND 3 FOLLOWING), array_agg(id) OVER (ORDER BY id GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM a",
        "SELECT id, string_agg(s, ',') OVER (PARTITION BY k ORDER BY id DESC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING), array_agg(id) OVER (PARTITION BY k ORDER BY id DESC RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM a",
        "SELECT id, string_agg(s, ',') OVER w, count(*) OVER w, sum(x) OVER w FROM (SELECT * FROM a WHERE x > 1) WINDOW w AS (PARTITION BY m ORDER BY id ROWS UNBOUNDED PRECEDING)",
        "SELECT k, string_agg(max(s), ',') OVER (ORDER BY k ROWS 1 PRECEDING), array_agg(count(*)) OVER (ORDER BY k ROWS BETWEEN UNBOUNDED PRECEDING AND 1 FOLLOWING) FROM a WHERE k IS NOT NULL GROUP BY k",
        "SELECT id, json_group_array(s) OVER (PARTITION BY k ORDER BY id DESC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING), json_group_array(x) OVER (ORDER BY id ROWS 1 PRECEDING) FROM a",
        "SELECT id, json_group_object(id, s) OVER (PARTITION BY k ORDER BY id DESC ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) FROM a WHERE id < 50",
        // Rows with the same key can have any order, but it's the same for all of them.
        "SELECT sum(a), max(b) FROM (SELECT length(string_agg('x', ',') OVER (PARTITION BY m ORDER BY k ROWS 3 PRECEDING)) AS a, array_length(array_agg(s) OVER (ORDER BY k ROWS UNBOUNDED PRECEDING)) AS b FROM a)",
        "SELECT DISTINCT split_part(string_agg(id::VARCHAR, ',') OVER (ORDER BY k ROWS 1 PRECEDING), ',', -1) = id::VARCHAR FROM a",
        "SELECT count(*) FROM (SELECT a.id, array_agg(a.id * 1000 + b.id) OVER (PARTITION BY a.k ORDER BY b.x ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS l FROM a JOIN b ON a.k = b.k) WHERE l[-1] // 1000 = id",
    ]);
    // Each row only refers to its part of the text of the partition, also next to other functions. With a copy of all of it for each row, this would take 20 GB.
    let mut engine = make_engine(Options { query_memory: 1 << 30, ..options() });
    engine.add("t", table(&[TestColumn::new("i", Type::Int64, (0..50_000).map(Some).collect(), false)]));
    for (frame, expected) in [("ROWS 2 PRECEDING", "20 50000"), ("RANGE UNBOUNDED PRECEDING", "349999 50000")] {
        let sql = format!("SELECT max(length(l)), max(n) FROM (SELECT string_agg((i + 100000)::VARCHAR, ',') OVER (ORDER BY i {frame}) AS l, row_number() OVER (ORDER BY i DESC) AS n FROM t)");
        assert_eq!(conveniences::rows(&engine, &sql).unwrap().1, [expected]);
    }
    // The name of the column stays what was written.
    let engine = make_engine(options());
    let result = engine.query("SELECT string_agg(s, ',') OVER (ORDER BY i) FROM (VALUES (1, 'a')) t(i, s)").unwrap();
    assert_eq!(result.names, ["string_agg(s, ',') OVER (ORDER BY i)"]);
    let error = engine.query("SELECT string_agg(s, ',') OVER (ORDER BY i ROWS 1 PRECEDING EXCLUDE CURRENT ROW) FROM (VALUES (1, 'a')) t(i, s)").err().unwrap().to_string();
    assert!(error.contains("only possible for whole partitions"), "{error}");
}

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

#[test]
fn with_an_order() {
    compare_fixed("with-an-order", &[
        "SELECT id, row_number() OVER (PARTITION BY k ORDER BY id) FROM a",
        "SELECT id, rank() OVER w, dense_rank() OVER w, percent_rank() OVER w, cume_dist() OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY x)",
        "SELECT id, rank() OVER (ORDER BY x DESC NULLS FIRST, s), dense_rank() OVER (ORDER BY s, day DESC) FROM a",
        "SELECT id, ntile(4) OVER (PARTITION BY k ORDER BY id), ntile(1000) OVER (ORDER BY id), ntile(1) OVER (ORDER BY id) FROM a",
        "SELECT id, lag(x) OVER w, lead(x) OVER w, lag(s, 2) OVER w, lead(s, 3, 'none') OVER w, lag(money, 0) OVER w, lag(day, -1) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id)",
        "SELECT id, lag(x, 1, y) OVER (ORDER BY id), lag(x, k) OVER (ORDER BY id), lead(x + 1, m, 7) OVER (PARTITION BY s ORDER BY id), lag(x, NULL) OVER (ORDER BY id) FROM a",
        "SELECT id, lag(x IGNORE NULLS) OVER w, lead(s IGNORE NULLS) OVER w, lag(x, 2, 7 IGNORE NULLS) OVER w, lead(x, 3 IGNORE NULLS) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id)",
        "SELECT id, first_value(x) OVER w, last_value(x) OVER w, nth_value(s, 2) OVER w, nth_value(x, k) OVER w FROM a WINDOW w AS (PARTITION BY m ORDER BY id)",
        "SELECT id, first_value(x IGNORE NULLS) OVER w, last_value(x IGNORE NULLS) OVER w, nth_value(s, 2 IGNORE NULLS) OVER w FROM a WINDOW w AS (PARTITION BY m ORDER BY id ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)",
        // Up to the last row with the same place, or up to the current one.
        "SELECT id, sum(x) OVER w, count(*) OVER w, avg(money) OVER w, min(s) OVER w, max(day) OVER w, count(s) OVER w, stddev(x) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY x)",
        "SELECT id, sum(x) OVER w, count(*) OVER w, avg(money) OVER w, min(s) OVER w, max(day) OVER w, count(s) OVER w, stddev(x) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id ROWS UNBOUNDED PRECEDING)",
        "SELECT id, sum(x) FILTER (WHERE s <> 'x') OVER (ORDER BY id), max(x) FILTER (WHERE x < 20) OVER (ORDER BY id) FROM a",
        // Frames that end somewhere else, or are empty.
        "SELECT id, sum(x) OVER (ORDER BY id ROWS 3 PRECEDING), sum(x) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 3 FOLLOWING), count(*) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 5 PRECEDING) FROM a",
        "SELECT id, count(*) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING), avg(x) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING) FROM a",
        "SELECT id, sum(x) OVER (ORDER BY k GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING), count(*) OVER (PARTITION BY s ORDER BY k GROUPS BETWEEN 2 FOLLOWING AND 3 FOLLOWING), sum(x) OVER (ORDER BY k RANGE BETWEEN CURRENT ROW AND UNBOUNDED FOLLOWING) FROM a",
        "SELECT id, max(x) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND 2 PRECEDING), min(s) OVER (PARTITION BY k ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND 2 FOLLOWING) FROM a",
        "SELECT id, first_value(id) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 3 FOLLOWING), last_value(id) OVER (ORDER BY id ROWS BETWEEN 1 FOLLOWING AND 3 FOLLOWING) FROM a",
        // Without an order, all rows have the same place.
        "SELECT id, rank() OVER (PARTITION BY k), dense_rank() OVER (), percent_rank() OVER (), cume_dist() OVER (PARTITION BY k), sum(x) OVER (PARTITION BY k RANGE CURRENT ROW) FROM a",
        "SELECT id, rank() OVER (ORDER BY 1), rank() OVER (PARTITION BY k ORDER BY k) FROM a",
        // Several sorts, next to whole partitions, and what comes after that.
        "SELECT id, rank() OVER (ORDER BY x), rank() OVER (PARTITION BY k ORDER BY m), sum(x) OVER (PARTITION BY k), count(DISTINCT x) OVER (PARTITION BY k), rank() OVER (PARTITION BY k ORDER BY m, x DESC) FROM a",
        "SELECT upper(s) || '!', rank() OVER (ORDER BY upper(s)), upper(lag(s) OVER (ORDER BY id)) FROM a",
        "SELECT id, x, row_number() OVER (PARTITION BY k ORDER BY x, id) AS n FROM a QUALIFY n <= 2 ORDER BY id",
        "SELECT id FROM a QUALIFY row_number() OVER (PARTITION BY k ORDER BY x DESC, id) = 1",
        "SELECT id FROM a ORDER BY lag(x) OVER (ORDER BY id), id LIMIT 7",
        "SELECT DISTINCT dense_rank() OVER (ORDER BY k) FROM a WHERE x > 0",
        "SELECT k, sum(x), rank() OVER (ORDER BY sum(x)), sum(sum(x)) OVER (ORDER BY k) FROM a GROUP BY k HAVING count(*) > 1",
        "SELECT count(*), rank() OVER (ORDER BY count(*)), lag(count(*)) OVER () FROM a",
        "SELECT id, s, rank() OVER (PARTITION BY s ORDER BY x), sum(x) OVER (ORDER BY id, s, x ROWS 1 PRECEDING) FROM (SELECT id, s, x FROM a UNION ALL SELECT id + 1000, s, x + 1 FROM b) AS t",
        "SELECT a.id, b.id, rank() OVER (PARTITION BY a.k ORDER BY b.x) FROM a LEFT JOIN b ON a.k = b.k AND a.m = b.m",
        "SELECT n, count(*) FROM (SELECT rank() OVER (PARTITION BY k ORDER BY x) AS n FROM a) AS t GROUP BY n",
        // Any five rows are right here.
        "SELECT n IS NULL FROM (SELECT row_number() OVER (ORDER BY id) AS n FROM a LIMIT 5) AS t",
        "SELECT * FROM (SELECT id, k, sum(x) OVER (PARTITION BY k ORDER BY id) AS n FROM a) AS t WHERE k IN (2, 3) AND n > 5",
        "SELECT count(*) FROM (SELECT rank() OVER (PARTITION BY k ORDER BY x) AS n FROM a) AS t",
        "SELECT id, (SELECT max(n) FROM (SELECT rank() OVER (ORDER BY x) AS n FROM b WHERE b.k = a.k) AS t) FROM a",
        "SELECT id, (SELECT lag(id) OVER (ORDER BY id) FROM b WHERE b.k = a.k ORDER BY id DESC LIMIT 1) FROM a",
    ]);
}

/// Frames that move along, for functions where nothing can be taken away again.
#[test]
fn sliding_frames() {
    compare_fixed("sliding-frames", &[
        "SELECT id, max(x) OVER w, min(s) OVER w, stddev(x) OVER w, max(day) OVER w, sum(x) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id ROWS 3 PRECEDING)",
        "SELECT id, max(x) OVER w, min(s) OVER w, count(s) OVER w FROM a WINDOW w AS (ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 9 FOLLOWING)",
        "SELECT id, max(x) OVER w, min(money) OVER w FROM a WINDOW w AS (PARTITION BY s ORDER BY k GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING)",
        "SELECT id, max(x) OVER w, min(s) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY id ROWS BETWEEN 1 PRECEDING AND UNBOUNDED FOLLOWING)",
        "SELECT id, max(x) OVER (PARTITION BY k ORDER BY id ROWS 1 PRECEDING), max(x) OVER (PARTITION BY k ORDER BY id ROWS 2 PRECEDING), max(x) OVER (PARTITION BY k ORDER BY id) FROM a",
        "SELECT id, max(x) OVER (PARTITION BY k ORDER BY m GROUPS 1 PRECEDING), max(x) OVER (PARTITION BY k ORDER BY m, id GROUPS 1 PRECEDING) FROM a",
        "SELECT id, max(x) FILTER (WHERE m > 1) OVER (ORDER BY id ROWS BETWEEN 4 PRECEDING AND 2 PRECEDING) FROM a",
        // By the values of the key.
        "SELECT id, sum(x) OVER w, max(x) OVER w, count(*) OVER w, min(s) OVER w, first_value(x) OVER w, last_value(x) OVER w FROM a WINDOW w AS (ORDER BY x RANGE 5 PRECEDING)",
        "SELECT id, count(*) OVER w, max(m) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY x DESC RANGE BETWEEN 3 PRECEDING AND 2 FOLLOWING)",
        "SELECT id, count(*) OVER w, max(m) OVER w FROM a WINDOW w AS (PARTITION BY k ORDER BY x NULLS FIRST RANGE BETWEEN 2 FOLLOWING AND 10 FOLLOWING)",
        "SELECT id, count(*) OVER w, max(m) OVER w FROM a WINDOW w AS (ORDER BY x DESC NULLS LAST RANGE BETWEEN 10 PRECEDING AND 2 PRECEDING)",
        "SELECT id, count(*) OVER (ORDER BY x RANGE BETWEEN UNBOUNDED PRECEDING AND 3 FOLLOWING), count(*) OVER (ORDER BY x RANGE BETWEEN 3 PRECEDING AND UNBOUNDED FOLLOWING), count(*) OVER (ORDER BY x RANGE BETWEEN CURRENT ROW AND 3 FOLLOWING) FROM a",
        "SELECT id, rank() OVER (ORDER BY x), count(*) OVER (ORDER BY x RANGE 2 PRECEDING), count(*) OVER (ORDER BY x RANGE 7 PRECEDING), sum(x) OVER (ORDER BY x) FROM a",
        "SELECT id, count(*) OVER (ORDER BY money RANGE 2.5 PRECEDING), count(*) OVER (ORDER BY money DESC RANGE BETWEEN 1 PRECEDING AND 0.5 FOLLOWING) FROM a",
        "SELECT id, count(*) OVER (ORDER BY CAST(x AS DOUBLE) / 3 RANGE BETWEEN 1.5 PRECEDING AND 2 FOLLOWING), count(*) OVER (ORDER BY CAST(x AS DOUBLE) / 3 DESC RANGE 1 PRECEDING) FROM a",
        "SELECT id, count(*) OVER w, max(x) OVER w FROM a WINDOW w AS (ORDER BY day RANGE BETWEEN INTERVAL 3 DAY PRECEDING AND INTERVAL 1 DAY FOLLOWING)",
        "SELECT id, count(*) OVER (ORDER BY day RANGE INTERVAL 1 MONTH PRECEDING), count(*) OVER (ORDER BY day DESC RANGE INTERVAL 36 HOUR PRECEDING) FROM a",
        "SELECT id, count(*) OVER (PARTITION BY x ORDER BY x RANGE BETWEEN 1 FOLLOWING AND 2 FOLLOWING), count(*) OVER (PARTITION BY x ORDER BY x RANGE 1 PRECEDING) FROM a",
    ]);
}

/// Quantiles and different values, which don't come from what each row has.
#[test]
fn values_in_frames() {
    let mut queries = vec![];
    for frame in [
        "ORDER BY id ROWS 9 PRECEDING", "PARTITION BY k ORDER BY id", "ORDER BY id ROWS BETWEEN 2 FOLLOWING AND 5 FOLLOWING", "PARTITION BY m ORDER BY id DESC ROWS BETWEEN 1 PRECEDING AND UNBOUNDED FOLLOWING",
        "ORDER BY x RANGE BETWEEN 3 PRECEDING AND 2 FOLLOWING", "PARTITION BY k ORDER BY m GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING", "ORDER BY id ROWS BETWEEN 5 PRECEDING AND 7 PRECEDING",
        "ORDER BY id ROWS BETWEEN 6 PRECEDING AND 2 FOLLOWING EXCLUDE CURRENT ROW", "PARTITION BY s ORDER BY k ROWS UNBOUNDED PRECEDING EXCLUDE GROUP", "ORDER BY m GROUPS 1 PRECEDING EXCLUDE TIES",
        "PARTITION BY k ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING EXCLUDE GROUP",
    ] {
        let mut functions = vec!["count(DISTINCT x) OVER w, count(DISTINCT s) OVER w, count(DISTINCT day) OVER w, count(*) OVER w", "median(x) OVER w, quantile_cont(x, 0.25) OVER w, quantile_disc(x, [0.9, 0]) OVER w, max(x) OVER w, median(CAST(money AS DOUBLE)) OVER w, quantile_disc(money, 0.5) OVER w"];
        // Which of the rows with the same key come first is up to each engine.
        if !frame.contains("ORDER BY k ROWS") {
            functions.push("quantile_disc(day, 0.3) OVER w, quantile_disc(y, 0.75) OVER w, median(x) FILTER (WHERE m > 1) OVER w, count(DISTINCT x) FILTER (WHERE s <> 'x') OVER w, count(DISTINCT x % 3) OVER w, median(y) OVER w");
        }
        queries.extend(functions.into_iter().map(|functions| format!("SELECT id, {functions} FROM a WINDOW w AS ({frame})")));
    }
    queries.extend([
        "SELECT id, x - median(x) OVER (ORDER BY id ROWS BETWEEN 3 PRECEDING AND 3 FOLLOWING) AS d FROM a QUALIFY d > 2",
        "SELECT id, median(x) OVER (PARTITION BY k ORDER BY id ROWS 3 PRECEDING), median(x) OVER (PARTITION BY k), count(DISTINCT s) OVER (ORDER BY id), count(DISTINCT s) OVER () FROM a",
        "SELECT k, count(DISTINCT max(s)) OVER (ORDER BY k), median(sum(x)) OVER (ORDER BY k ROWS 2 PRECEDING) FROM a WHERE k IS NOT NULL GROUP BY k",
        "SELECT id, count(DISTINCT s || 'a longer text') OVER (PARTITION BY k ORDER BY id ROWS 4 PRECEDING), count(DISTINCT [x, m]) OVER (ORDER BY id ROWS 20 PRECEDING) FROM a",
        "SELECT a.id, b.id, count(DISTINCT b.x) OVER (PARTITION BY a.k ORDER BY a.id, b.id ROWS 5 PRECEDING) FROM a JOIN b ON a.k = b.k",
        "SELECT id, median(day) OVER w, median(CAST(day AS TIMESTAMP)) OVER w, count(DISTINCT CAST(x AS DECIMAL(38, 0)) * 100000000000000000000) OVER w FROM a WINDOW w AS (ORDER BY id ROWS 7 PRECEDING)",
    ].map(String::from));
    compare_fixed("values-in-frames", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
    // Whatever is approximate elsewhere is exact here.
    let engine = make_engine(options());
    let sql = "SELECT i, approx_count_distinct(i % 3) OVER w, approx_quantile(i, 0.5) OVER w, percentile_disc(0.5) WITHIN GROUP (ORDER BY i DESC) OVER w FROM generate_series(1, 5) AS t (i) WINDOW w AS (ORDER BY i ROWS 3 PRECEDING) ORDER BY i";
    assert_eq!(conveniences::rows(&engine, sql).unwrap().1, ["1 1 1 1", "2 2 1 2", "3 3 2 2", "4 3 2 3", "5 3 3 4"]);
}

#[test]
fn excluded_rows() {
    let mut queries = vec![];
    for excluded in ["CURRENT ROW", "GROUP", "TIES", "NO OTHERS"] {
        for frame in [
            "ORDER BY id ROWS BETWEEN 3 PRECEDING AND 2 FOLLOWING", "ORDER BY x RANGE BETWEEN 3 PRECEDING AND CURRENT ROW", "PARTITION BY k ORDER BY x GROUPS BETWEEN 1 PRECEDING AND 1 FOLLOWING",
            "PARTITION BY k ORDER BY m ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING", "PARTITION BY k RANGE BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING",
            "ORDER BY m, id ROWS BETWEEN 5 PRECEDING AND 2 PRECEDING", "ORDER BY id ROWS UNBOUNDED PRECEDING",
        ] {
            let functions = "sum(x) OVER w, count(s) OVER w, max(x) OVER w, min(s) OVER w, stddev(x) OVER w, count(*) OVER w";
            queries.push(format!("SELECT id, {functions} FROM a WINDOW w AS ({frame} EXCLUDE {excluded})"));
        }
        for place in ["first_value(x)", "last_value(x)", "nth_value(s, 2)", "nth_value(x, k)", "first_value(x IGNORE NULLS)", "last_value(s IGNORE NULLS)", "nth_value(x, 3 IGNORE NULLS)"] {
            queries.push(format!("SELECT id, {place} OVER (PARTITION BY k ORDER BY id ROWS BETWEEN 2 PRECEDING AND 2 FOLLOWING EXCLUDE {excluded}) FROM a"));
        }
    }
    queries.push("SELECT id, sum(x) OVER (ORDER BY id ROWS BETWEEN (1) PRECEDING AND 1 + 1 FOLLOWING EXCLUDE CURRENT ROW) FROM a".into());
    queries.push("SELECT id, sum(x) OVER (ORDER BY id ROWS 1 PRECEDING), sum(x) OVER (ORDER BY id ROWS 1 PRECEDING EXCLUDE CURRENT ROW) FROM a".into());
    compare_fixed("excluded-rows", &queries.iter().map(|query| &query[..]).collect::<Vec<_>>());
}

// ---- Random queries ----

/// A window function with a random window, about some of these columns. The table also has an `id`, which is different in all rows. Everything that
/// depends on the order of rows with the same place gets it as the last key.
fn random_window(columns: &[TestColumn], windows: &[String], random: &mut Random) -> String {
    let name = |random: &mut Random| random.pick(columns).name.clone();
    let window = random.pick(windows).clone();
    let with_id = format!("{window}{} id", if window.contains("ORDER BY") { "," } else { " ORDER BY" });
    let order = if random.below(2) == 0 { window.clone() } else { with_id.clone() };
    let count = |random: &mut Random| random.pick(&["0", "1", "2", "7", "100"]).to_string();
    let mut frame = |units: &str| {
        let end = |end: usize, random: &mut Random| match end {
            0 => "UNBOUNDED PRECEDING".to_string(),
            1 => format!("{} PRECEDING", count(random)),
            2 => "CURRENT ROW".into(),
            3 => format!("{} FOLLOWING", count(random)),
            _ => "UNBOUNDED FOLLOWING".into(),
        };
        let start = random.below(4);
        let last = start.max(1) + random.below(5 - start.max(1));
        let (start, last) = if units == "RANGE" { (start / 2 * 2, last.div_ceil(2) * 2) } else { (start, last) };
        format!(" {units} BETWEEN {} AND {}", end(start, random), end(last, random))
    };
    let (rows, groups, range) = (frame("ROWS"), frame("GROUPS"), frame("RANGE"));
    let has_order = order.contains("ORDER BY");
    // Around the value of a single number.
    let limits = {
        // DuckDB fails near the largest numbers.
        let numbers: Vec<&TestColumn> = columns.iter().filter(|column| matches!(column.ty, Type::Int32 | Type::Int64) && !column.name.starts_with("extreme")).collect();
        let key = if numbers.is_empty() { "id".to_string() } else { random.pick(&numbers).name.clone() };
        let partition = window.split("ORDER BY").next().unwrap();
        let offset = |random: &mut Random| random.pick(&["0", "1", "20", "1000", "3000000000"]).to_string();
        let ends = match random.below(4) {
            0 => format!("BETWEEN {} PRECEDING AND {} FOLLOWING", offset(random), offset(random)),
            1 => format!("BETWEEN {} FOLLOWING AND UNBOUNDED FOLLOWING", offset(random)),
            2 => format!("BETWEEN {} FOLLOWING AND {} FOLLOWING", offset(random), offset(random)),
            _ => format!("{} PRECEDING", offset(random)),
        };
        format!("({partition} ORDER BY {key}{}{} RANGE {ends})", random.pick(&["", " DESC"]), random.pick(&["", " NULLS FIRST"]))
    };
    let any_frame = match random.below(5) {
        0 => format!("({with_id}{rows})"),
        1 if has_order => format!("({order}{groups})"),
        2 => format!("({order}{range})"),
        3 => limits,
        _ => format!("({order})"),
    };
    let nulls = *random.pick(&["", " IGNORE NULLS"]);
    match random.below(14) {
        0 => format!("row_number() OVER ({with_id})"),
        1 => format!("{}() OVER ({order})", random.pick(&["rank", "dense_rank", "percent_rank", "cume_dist"])),
        2 => format!("ntile({}) OVER ({with_id})", 1 + random.below(40)),
        3 | 4 => {
            let (function, column) = (*random.pick(&["lag", "lead"]), name(random));
            let rows = count(random);
            let others = random.pick(&["".to_string(), format!(", {rows}"), format!(", {rows}, {column}")]).clone();
            // Without any rows in between, nulls count in DuckDB.
            let nulls = if others.starts_with(", 0") { "" } else { nulls };
            format!("{function}({column}{others}{nulls}) OVER ({with_id})")
        }
        5 | 6 => {
            let (function, column) = (*random.pick(&["first_value", "last_value", "nth_value"]), name(random));
            let number = if function == "nth_value" { format!(", {}", 1 + random.below(5)) } else { String::new() };
            format!("{function}({column}{number}{nulls}) OVER ({with_id}{rows})")
        }
        7 => format!("count(*) OVER {any_frame}"),
        8 => format!("count({}) OVER {any_frame}", name(random)),
        12 => format!("count(DISTINCT {}) OVER {any_frame}", name(random)),
        kind => {
            let can_add: Vec<&TestColumn> = columns.iter().filter(|column| matches!(column.ty, Type::Int32 | Type::Int64)).collect();
            let floats: Vec<&TestColumn> = columns.iter().filter(|column| column.ty.is_float() && !column.name.starts_with("extreme")).collect();
            match kind {
                13 if let Some(column) = columns.iter().find(|column| matches!(column.ty, Type::Int32 | Type::Int64) && !column.name.starts_with("extreme")) => {
                    let function = random.pick(&["median(X)", "quantile_cont(X, 0.75)", "quantile_disc(X, 0.25)", "quantile_disc(X, [0.5, 0, 1])"]).replace('X', &column.name);
                    format!("{function} OVER {any_frame}")
                }
                9 if !can_add.is_empty() => format!("{}({}) OVER {any_frame}", random.pick(&["sum", "avg"]), random.pick(&can_add).name),
                // The order of others changes the last digits.
                10 if !floats.is_empty() => format!("sum({}) OVER ({with_id}{rows})", random.pick(&floats).name),
                _ => format!("{}({}) OVER {any_frame}", random.pick(&["min", "max"]), name(random)),
            }
        }
    }
}

/// The same rows, but now and then, they're a stored result first, because something reads them twice.
fn sometimes_stored(sql: String, random: &mut Random) -> String {
    if random.below(3) > 0 { sql } else { format!("WITH w AS ({sql}) SELECT * FROM w WHERE (SELECT count(*) FROM w) >= 0") }
}

fn random_query(columns: &[TestColumn], random: &mut Random) -> String {
    let some: Vec<TestColumn> = (0..3 + random.below(4)).map(|_| random.pick(columns).clone()).collect();
    let keys = |count: usize, random: &mut Random| -> Vec<String> { (0..count).map(|_| random.pick(columns).name.clone()).collect() };
    let windows: Vec<String> = (0..1 + random.below(2)).map(|_| {
        let (partition, order) = (keys(random.below(3), random), random.below(3));
        let order: Vec<String> = keys(order, random).iter().map(|key| format!("{key}{}{}", random.pick(&["", " DESC"]), random.pick(&["", " NULLS FIRST", " NULLS LAST"]))).collect();
        let part = |words: &str, keys: Vec<String>| if keys.is_empty() { String::new() } else { format!("{words} {} ", keys.join(", ")) };
        format!("{}{}", part("PARTITION BY", partition), part("ORDER BY", order)).trim_end().to_string()
    }).collect();
    let mut functions: Vec<String> = (0..1 + random.below(4)).map(|i| format!("{} AS f{i}", random_window(&some, &windows, random))).collect();
    if random.below(3) == 0 {
        // Texts that are a part of the query.
        functions.push(format!("CASE WHEN row_number() OVER (PARTITION BY {} ORDER BY id) < 3 THEN 'one of the first two' ELSE 'it comes after others' END AS t", random.pick(columns).name));
    }
    let kept: Vec<String> = some.iter().take(random.below(4)).enumerate().map(|(i, column)| format!("{} AS c{i}", column.name)).collect();
    let mut sql = format!("SELECT {} FROM t", ["id".to_string()].into_iter().chain(kept).chain(functions.iter().cloned()).collect::<Vec<_>>().join(", "));
    if random.below(4) == 0 {
        sql += &format!(" WHERE {}", random.pick(&["id % 3 = 0", "id > 100", "small32_some > 20", "id < 0", "repeated64_none = 1001"]));
    }
    if random.below(4) == 0 {
        // A sum that doesn't fit is an error, also in a row that this removes.
        let filters = ["row_number() OVER (PARTITION BY repeated32_never ORDER BY id) = 1", "f0 IS NOT NULL", "f0 IS NULL OR id % 2 = 0"];
        sql += &format!(" QUALIFY {}", random.pick(&filters[..if functions.iter().any(|function| function.starts_with("sum")) { 1 } else { 3 }]));
    }
    sometimes_stored(sql, random)
}

/// Random windows over all kinds of columns. With tiny parts, most partitions go over many of these.
#[test]
fn random_windows() {
    let mut compared = 0;
    for seed in random::seeds("WINDOW_SEED", "WINDOW_TABLES", 6) {
        let mut random = Random(seed);
        let rows = *random.pick(&[0, 1, 2, 300, 3000, 9000]);
        let mut columns = columns(rows, seed);
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        let directory = Directory::new(&format!("windows-{seed}"));
        let setup = create_table(&columns, &directory.0);
        let queries: Vec<String> = (0..80).map(|_| random_query(&columns, &mut random)).collect();
        let expected = expected(&setup, &queries);
        for (name, mut engine) in sorting_engines() {
            engine.add("t", table(&columns));
            for (query, expected) in queries.iter().zip(&expected) {
                let ours = engine.query(query);
                // A sum can be too large in a row that `QUALIFY` leaves out afterwards.
                if query.contains("QUALIFY") && matches!(ours, Err(runtime::Error::Compiler(Error::SumOverflow))) {
                    continue;
                }
                check(&format!("{name}, seed {seed}: {query}"), ours, expected);
                compared += 1;
            }
        }
    }
    println!("compared {compared} results");
}

/// Only the best rows of each partition, which threads can look for early. Mostly next to functions that don't need any of the others.
fn random_best_rows(columns: &[TestColumn], random: &mut Random) -> String {
    let name = |random: &mut Random| random.pick(columns).name.clone();
    let list = |count: usize, random: &mut Random| (0..count).map(|_| name(random)).collect::<Vec<_>>().join(", ");
    let partition = match random.below(4) {
        0 => String::new(),
        count => format!("PARTITION BY {} ", list(count.min(2), random)),
    };
    let order = format!("{}{}{}", list(1 + random.below(2), random), random.pick(&["", " DESC"]), random.pick(&["", " NULLS FIRST"]));
    let (window, with_id) = (format!("{partition}ORDER BY {order}"), format!("{partition}ORDER BY {order}, id"));
    let best = match random.below(4) {
        0 | 1 => format!("row_number() OVER ({with_id})"),
        2 => format!("rank() OVER ({window})"),
        _ => format!("dense_rank() OVER ({window})"),
    };
    let others: Vec<String> = (0..random.below(3)).map(|i| {
        let function = match random.below(7) {
            0 => format!("rank() OVER ({window})"),
            1 => format!("dense_rank() OVER ({window})"),
            2 => format!("lag({}, {}) OVER ({with_id})", name(random), random.below(3)),
            3 => format!("count({}) OVER ({window})", name(random)),
            4 => format!("min({}) OVER ({with_id} ROWS UNBOUNDED PRECEDING)", name(random)),
            5 => format!("first_value({}) OVER ({with_id})", name(random)),
            // This one needs all rows.
            _ => format!("count(*) OVER ({partition})"),
        };
        format!(", {function} AS f{i}")
    }).collect();
    let most = *random.pick(&[1, 4, 50]);
    let rows = 1 + random.below(most);
    let filter = random.pick(&[format!("n <= {rows}"), format!("n < {}", rows + 1), format!("n = {rows}"), format!("n BETWEEN 2 AND {rows}"), format!("n <= {rows} AND id % 3 > 0")]).clone();
    let (kept, table) = (list(1 + random.below(4), random), random.pick(&["t", "t", "(SELECT * FROM t WHERE id % 5 <> 1) AS t"]));
    match random.below(3) {
        0 => format!("SELECT id, {kept}, {best} AS n{} FROM {table} QUALIFY {filter}", others.concat()),
        // `id` can be one of the others as well.
        1 => format!("SELECT * FROM (SELECT id AS own, {kept}, {best} AS n{} FROM {table}) AS w WHERE {}", others.concat(), filter.replace("id %", "own %")),
        _ => format!("SELECT w.*, u.id FROM (SELECT id, {best} AS n{} FROM {table}) AS w JOIN t AS u ON w.id = u.id + 1 WHERE {}", others.concat(), filter.replace("id %", "w.id %")),
    }
}

#[test]
fn best_rows() {
    for seed in random::seeds("WINDOW_SEED", "WINDOW_TABLES", 4) {
        let mut random = Random(seed ^ 77);
        let rows = *random.pick(&[1, 300, 3000, 9000]);
        let mut columns = columns(rows, seed);
        columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
        let directory = Directory::new(&format!("best-rows-{seed}"));
        let setup = create_table(&columns, &directory.0);
        let queries: Vec<String> = (0..80).map(|_| random_best_rows(&columns, &mut random)).collect();
        let expected = expected(&setup, &queries);
        for (name, mut engine) in sorting_engines() {
            engine.add("t", table(&columns));
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{name}, seed {seed}: {query}"), engine.query(query), expected);
            }
        }
    }
}

/// With so many rows, threads replace theirs again and again, also those with strings. Which ones of several with the same place are chosen only
/// depends on the table.
#[test]
fn best_of_many_rows() {
    let rows = 400_000;
    let mut random = Random(3);
    let mut column = |name: &str, ty: Type, value: &mut dyn FnMut(i64, &mut Random) -> i64| {
        let values: Vec<Option<i64>> = (0..rows).map(|row| Some(value(row, &mut random))).collect();
        TestColumn { texts: (0..5000).map(|i| format!("{} is a longer text", i * 7919 % 5000)).collect(), ..TestColumn::new(name, ty, values, false) }
    };
    let columns = [
        column("few", Type::Int32, &mut |_, random| random.below(10) as i64),
        column("many", Type::Int64, &mut |_, random| random.below(100_000) as i64 * 1_000_000_007),
        column("name", Type::Text, &mut |_, random| random.below(3000) as i64),
        column("up", Type::Int32, &mut |row, _| row / 5),
        column("down", Type::Int32, &mut |row, _| (rows - row) / 5),
        column("text", Type::Text, &mut |row, random| (row / 100 + random.below(50) as i64) % 5000),
        column("id", Type::Int64, &mut |row, _| row),
    ];
    let directory = Directory::new("best-of-many");
    let setup = create_table(&columns, &directory.0);
    let mut queries = vec![];
    for partition in ["", "PARTITION BY few ", "PARTITION BY many ", "PARTITION BY name "] {
        for order in ["up", "down", "text", "up DESC, text", "few"] {
            for (function, rows) in [("row_number()", 1), ("row_number()", 10), ("rank()", 1), ("dense_rank()", 3)] {
                // Without anything else to go by, that's the place in the table.
                queries.push(format!("SELECT id, text, {function} OVER ({partition}ORDER BY {order}{}) AS n FROM t QUALIFY n <= {rows}", if function == "row_number()" { ", id" } else { "" }));
            }
        }
    }
    // After another sort, which changes the order of the rows.
    for partition in ["PARTITION BY few ", "PARTITION BY name "] {
        for order in ["up", "text"] {
            queries.push(format!("SELECT id, lag(few, 0) OVER (ORDER BY down) AS same, row_number() OVER ({partition}ORDER BY {order}, id) AS n FROM t QUALIFY n <= 3"));
        }
    }
    // All of them would have the same place in the last ones.
    queries.retain(|query| !query.contains("rank() OVER (ORDER BY few)") && !query.contains("rank() OVER (PARTITION BY few ORDER BY few)"));
    let expected = expected(&setup, &queries);
    let engines = [1, 3].map(|threads| make_engine(Options { threads, ..Options::default() }));
    for mut engine in engines {
        engine.add("t", table(&columns));
        for (query, expected) in queries.iter().zip(&expected) {
            check(query, engine.query(query), expected);
            if query.contains(", id) AS n") && !query.contains("AS same") {
                let shorter = query.replace(", id) AS n", ") AS n");
                check(&shorter, engine.query(&shorter), expected);
            }
        }
    }
}

/// Ranks and running totals over the groups of several sets, as in TPC-DS.
#[test]
fn over_rollups() {
    for seed in random::seeds("WINDOW_SEED", "WINDOW_TABLES", 3) {
        let mut random = Random(seed ^ 1234);
        let rows = *random.pick(&[0, 300, 9000]);
        let columns = columns(rows, seed);
        let directory = Directory::new(&format!("over-rollups-{seed}"));
        let setup = create_table(&columns, &directory.0);
        let of_type = |types: &[Type]| columns.iter().filter(|column| types.contains(&column.ty) && (column.name.contains("repeated") || column.name.contains("small"))).map(|column| column.name.clone()).collect::<Vec<_>>();
        let (keys, numbers) = (of_type(&[Type::Int32, Type::Int64, Type::Text, Type::Date]), of_type(&[Type::Int32]));
        let queries: Vec<String> = (0..40).map(|_| {
            let (a, b, x) = (random.pick(&keys).clone(), random.pick(&keys).clone(), random.pick(&numbers).clone());
            let sets = random.pick(&["ROLLUP (a, b)", "CUBE (a, b)", "GROUPING SETS ((a, b), (b), ())", "GROUPING SETS ((a), (b))"]);
            let partition = random.pick(&["", "PARTITION BY grouping(a) + grouping(b)", "PARTITION BY grouping(a, b), CASE WHEN grouping(b) = 0 THEN a END", "PARTITION BY a"]);
            // That's different for all groups.
            let last = random.pick(&["a, b, grouping(a, b)", "b DESC, grouping(a, b), a NULLS FIRST"]);
            let functions: Vec<&str> = (0..1 + random.below(3)).map(|_| *random.pick(&[
                "rank() OVER (P ORDER BY sum(x) DESC)", "dense_rank() OVER (P ORDER BY count(*), grouping(b))", "row_number() OVER (P ORDER BY sum(x), L)", "sum(sum(x)) OVER (P ORDER BY L)",
                "sum(count(*)) OVER (P ORDER BY L ROWS BETWEEN 2 PRECEDING AND 1 FOLLOWING)", "max(sum(x)) OVER (P)", "lag(count(*)) OVER (P ORDER BY L)", "100.0 * sum(x) / sum(sum(x)) OVER (P)",
                "CASE WHEN rank() OVER (P ORDER BY sum(x) DESC) < 3 THEN 'one of the largest two' ELSE 'others are larger' END",
            ])).collect();
            let having = random.pick(&["", "", " HAVING count(*) > 2", " HAVING grouping(a) = 0"]);
            let filter = random.pick(&["", "", " QUALIFY rank() OVER (P ORDER BY sum(x) DESC) <= 3", " QUALIFY row_number() OVER (P ORDER BY L) = 1"]);
            let sql = format!("SELECT a, b, grouping(a, b), sum(x), {} FROM (SELECT {a} AS a, {b} AS b, {x} AS x FROM t) AS t GROUP BY {sets}{having}{filter}", functions.join(", "));
            let sql = sql.replace("(P ORDER", &format!("({partition} ORDER")).replace("(P)", &format!("({partition})")).replace("BY L", &format!("BY {last}")).replace(", L)", &format!(", {last})"));
            sometimes_stored(sql, &mut random)
        }).collect();
        let expected = expected(&setup, &queries);
        for (name, mut engine) in sorting_engines() {
            engine.add("t", table(&columns));
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{name}, seed {seed}: {query}"), engine.query(query), expected);
            }
        }
    }
}

/// Rows with the same place stay in the order of the table, whatever the threads do. That goes for all queries where an order that doesn't depend on
/// ties can come after the others. Nothing promises that, and rows that were on disk come in any order.
#[test]
fn ties_stay_in_order() {
    // A single batch is also a single part, which can already be in order, or the other way around.
    [1000, 3000, 200_000].into_iter().for_each(check_ties);
}

/// Columns with many ties. `id` is the place in the table.
fn with_ties(rows: usize) -> Vec<TestColumn> {
    let mut random = Random(1);
    let mut column = |name: &str, values: usize, ty: Type| TestColumn {
        texts: (0..values).map(|i| format!("a longer text {i}")).collect(),
        ..TestColumn::new(name, ty, (0..rows).map(|_| Some(random.below(values) as i64)).collect(), false)
    };
    let mut columns = vec![column("p", 3, Type::Int32), column("o", 50, Type::Int32), column("s", 20, Type::Text), column("wide", 5, Type::Int64)];
    columns.push(TestColumn::new("down", Type::Int32, (0..rows as i64).map(|i| Some((rows as i64 - i) / 100)).collect(), false));
    columns.push(TestColumn::new("up", Type::Int32, (0..rows as i64).map(|i| Some(i / 100)).collect(), false));
    let texts = (0..=rows / 100).map(|i| format!("a longer text {i:05}")).collect();
    columns.push(TestColumn { texts, ..TestColumn::new("down_text", Type::Text, columns[4].values.clone(), false) });
    columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
    columns
}

fn check_ties(rows: usize) {
    let columns = with_ties(rows);
    for (name, mut engine) in sorting_engines().into_iter().filter(|(name, _)| !name.starts_with("on disk")) {
        engine.add("t", table(&columns));
        for (window, all) in [
            ("ORDER BY o", "o"), ("PARTITION BY p ORDER BY o DESC", "p, o DESC"), ("PARTITION BY s", "s"), ("ORDER BY s DESC, o", "s DESC, o"), ("ORDER BY down", "down"), ("ORDER BY up", "up"), ("ORDER BY down_text", "down_text"),
            ("ORDER BY up DESC", "up DESC"), ("ORDER BY wide * 1000000000000, o", "wide, o"), ("", "1"),
        ] {
            for more in ["", ", s", ", s, p, o, wide * 1000000007"] {
                let count = |sql: &str| rows_of(&engine, sql);
                let by = if window.contains("ORDER") { "," } else { "ORDER BY" };
                let functions = format!("row_number() OVER ({window} {by} id) AS n, row_number() OVER ({window}) AS m");
                // Others can leave the rows in another order, or join them with their groups, also if there are as many of these.
                let others = [
                    "", ", row_number() OVER (WINDOW id DESC) AS r", ", rank() OVER (ORDER BY o + p, id DESC) AS r", ", count(*) OVER (PARTITION BY o) AS r",
                    ", count(*) OVER (PARTITION BY id) + sum(o) OVER (PARTITION BY o, id) AS r",
                ];
                for others in &others[..if more.is_empty() { others.len() } else { 1 }] {
                    let others = others.replace("WINDOW", &format!("{window} {by}"));
                    let wrong = count(&format!("SELECT count(*) FILTER (WHERE n <> m){} FROM (SELECT {functions}{others}{more} FROM t)", if others.is_empty() { "" } else { ", sum(r)" }));
                    assert_eq!(wrong, 0, "{name}, {rows} rows: {all}{others}{more}");
                }
            }
        }
    }
}

/// If a query has several orders that have nothing to do with each other, rows with the same place don't always stay in the order of the table. But
/// their order is still the same each time, whatever the threads do, and wherever the table is.
#[test]
fn ties_are_always_the_same() {
    // Several pieces for the threads, also in memory.
    let columns = with_ties(400_000);
    let directory = Directory::new("windows-ties");
    let file = directory.0.join("t.parquet");
    duckdb(&format!("{}COPY t TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 20480);\n", create_table(&columns, &directory.0), file.display()));
    let queries = [
        ("row_number() OVER (ORDER BY o) AS a, row_number() OVER (ORDER BY p) AS b", ""),
        ("row_number() OVER (PARTITION BY p ORDER BY o) AS a, row_number() OVER (PARTITION BY s ORDER BY wide DESC) AS b", ""),
        ("row_number() OVER (ORDER BY s) AS a, lag(id, 3, 0) OVER (ORDER BY down) AS b, sum(id) OVER (ORDER BY o ROWS 5 PRECEDING) AS c", ""),
        ("count(*) OVER (PARTITION BY o) AS a, first_value(id) OVER (ORDER BY p) AS b, row_number() OVER (ORDER BY wide) AS c", ""),
        // As many groups as rows.
        ("sum(o) OVER (PARTITION BY id) AS a, row_number() OVER (ORDER BY p) AS b, row_number() OVER (ORDER BY o) AS c", ""),
        ("max(id) OVER (PARTITION BY id, p) + sum(o) OVER (PARTITION BY id) AS a, row_number() OVER (PARTITION BY s ORDER BY o) AS b", "WHERE p > 0"),
        // Only the best rows.
        ("row_number() OVER (ORDER BY o) AS a, row_number() OVER (PARTITION BY s ORDER BY p) AS b", "QUALIFY b <= 3"),
        ("rank() OVER (ORDER BY o) AS a, row_number() OVER (PARTITION BY down ORDER BY p) AS b", "WHERE o > 10 QUALIFY b = 1"),
    ];
    let mut expected: Vec<Option<Vec<Vec<Option<i128>>>>> = vec![None; queries.len()];
    for (threads, part_size) in random::some_of(0, vec![(1, 1 << 16), (1, 100), (2, 1 << 16), (2, 100), (4, 1 << 16), (4, 100), (4, 1 << 12)]) {
        let mut engine = make_engine(Options { threads, sort: SortOptions { part_size, ..Default::default() }, ..Options::default() });
        engine.add("t", table(&columns));
        for from in ["t".into(), format!("'{}'", file.display())] {
            for ((functions, filter), expected) in queries.iter().zip(&mut expected) {
                let names: Vec<&str> = ["a", "b", "c"].into_iter().filter(|name| functions.contains(&format!("AS {name}"))).collect();
                let sums: Vec<String> = names.iter().map(|name| format!("sum({name} * (id % 1009)), sum({name} * (id // 1009))")).collect();
                let sql = format!("SELECT count(*), {} FROM (SELECT id, {functions} FROM {from} {filter})", sums.join(", "));
                for _ in 0..3 {
                    let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                    let found = rows(&result);
                    assert_eq!(expected.get_or_insert_with(|| found.clone()), &found, "{threads} threads, parts of {part_size}: {sql}");
                }
            }
        }
    }
}

/// The only number of a result.
fn rows_of(engine: &Engine, sql: &str) -> i128 {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    rows(&result)[0][0].unwrap()
}

/// A running sum that doesn't fit into 64 bits is an error, even if a later one would fit again.
#[test]
fn running_sums_that_do_not_fit() {
    let mut engine = make_engine(Options { threads: 2, ..Options::default() });
    let values = [i64::MAX, 1, -5].map(Some).to_vec();
    engine.add("t", table(&[TestColumn::new("x", Type::Int64, values, false), TestColumn::new("id", Type::Int64, (0..3).map(Some).collect(), false)]));
    let run = |window: &str| engine.query(&format!("SELECT sum(x) OVER ({window}) FROM t"));
    for window in ["ORDER BY id", "ORDER BY id ROWS 1 PRECEDING", "ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING"] {
        assert!(matches!(run(window), Err(runtime::Error::Compiler(Error::SumOverflow))), "{window}");
    }
    // The sum up to each row doesn't matter if the frame starts later.
    for window in ["", "ORDER BY id ROWS CURRENT ROW", "PARTITION BY id", "ORDER BY 1"] {
        assert_eq!(run(window).unwrap().rows.len(), 3, "{window}");
    }
}

/// A function that's only checked in some rows because of a `CASE` is checked again where all rows need it.
#[test]
fn functions_that_fail_in_some_rows() {
    let mut engine = make_engine(Options { threads: 2, ..Options::default() });
    let columns = [("a", [5, 7]), ("b", [0, 2]), ("large", [i64::MAX, 1])];
    engine.add("t", table(&columns.map(|(name, values)| TestColumn::new(name, Type::Int64, values.map(Some).to_vec(), false))));
    let run = |columns: &str| engine.query(&format!("SELECT {columns} FROM t"));
    for (function, error) in [("first_value(a % b) OVER (ORDER BY a)", "a number is divided by 0"), ("lag(large + 1) OVER (ORDER BY a)", "the result of a calculation or a cast is out of range for its type")] {
        // The condition is never true, but that isn't known before.
        let within = format!("CASE WHEN a % 3 = 0 THEN {function} END");
        assert_eq!(rows(&run(&within).unwrap()), [[None], [None]]);
        assert_eq!(rows(&run(&format!("{within}, CASE WHEN a % 3 = 0 AND b = 1 THEN {function} END")).unwrap()), [[None, None], [None, None]]);
        for columns in [format!("{within}, {function}"), format!("{function}, {within}"), format!("{within}, CASE WHEN a = 7 THEN {function} END")] {
            assert!(run(&columns).is_err_and(|found| found.to_string() == error), "{columns}");
        }
    }
}

/// Nothing is further away than the largest number. DuckDB fails there, but PostgreSQL returns the same.
#[test]
fn limits_of_the_largest_numbers() {
    let mut engine = make_engine(Options { threads: 2, ..Options::default() });
    let values = [i64::MIN, i64::MIN + 3, 0, i64::MAX - 3, i64::MAX].map(Some).to_vec();
    engine.add("t", table(&[TestColumn::new("x", Type::Int64, values, false)]));
    for (order, limits, expected) in [
        ("x", "BETWEEN 5 PRECEDING AND 5 FOLLOWING", [2, 2, 1, 2, 2]),
        ("x DESC", "BETWEEN 5 PRECEDING AND 5 FOLLOWING", [2, 2, 1, 2, 2]),
        ("x", "9223372036854775807 PRECEDING", [1, 2, 2, 2, 3]),
        ("x DESC", "BETWEEN 1 FOLLOWING AND 9223372036854775807 FOLLOWING", [0, 1, 1, 1, 2]),
    ] {
        let result = engine.query(&format!("SELECT x, count(*) OVER (ORDER BY {order} RANGE {limits}) FROM t")).unwrap();
        // These are sorted.
        let counts: Vec<i128> = rows(&result).iter().map(|row| row[1].unwrap()).collect();
        assert_eq!(counts, expected, "{order}, {limits}");
    }
}

/// What can't be right, or isn't possible yet, has an error that says so.
#[test]
fn errors() {
    let mut engine = engine();
    engine.add("t", table(&[columns(10, 1), vec![TestColumn::new("id", Type::Int64, (0..10).map(Some).collect(), false)]].concat()));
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
        "SELECT rank() FROM t",
        "SELECT rank(1) OVER () FROM t",
        "SELECT ntile(0) OVER (ORDER BY 1) FROM t",
        "SELECT ntile(id) OVER (ORDER BY 1) FROM t",
        "SELECT nth_value(id, 0) OVER () FROM t",
        "SELECT rank() FILTER (WHERE id > 1) OVER () FROM t",
        "SELECT rank() IGNORE NULLS OVER () FROM t",
        "SELECT sum(id) IGNORE NULLS OVER () FROM t",
        "SELECT lag(DISTINCT id) OVER () FROM t",
        "SELECT lag(id, id IGNORE NULLS) OVER () FROM t",
        "SELECT lag(id, 1, 'x' || 'y') OVER () FROM t",
        "SELECT mode(id) OVER (ORDER BY id) FROM t",
        "SELECT sum(DISTINCT id) OVER (ORDER BY id) FROM t",
        "SELECT count(*) OVER (GROUPS 1 PRECEDING) FROM t",
        "SELECT count(*) OVER (ORDER BY id ROWS -1 PRECEDING) FROM t",
        "SELECT count(*) OVER (ORDER BY id ROWS id PRECEDING) FROM t",
        "SELECT count(*) OVER (ORDER BY id ROWS 1.5 PRECEDING) FROM t",
        "SELECT count(*) OVER (ORDER BY id ROWS BETWEEN CURRENT ROW AND 1 PRECEDING) FROM t",
        "SELECT count(*) OVER (ORDER BY id ROWS 1 FOLLOWING) FROM t",
        "SELECT count(*) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED FOLLOWING AND UNBOUNDED FOLLOWING) FROM t",
    ] {
        assert!(matches!(error(sql), Error::Unsupported(_)), "{sql}: {:?}", error(sql));
    }
    assert!(matches!(error("SELECT count(*) OVER w FROM t"), Error::UnknownWindow(name) if name == "w"));
    assert!(matches!(error("SELECT count(*) OVER v FROM t WINDOW w AS (v), v AS ()"), Error::UnknownWindow(name) if name == "v"));
}
