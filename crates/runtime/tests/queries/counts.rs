//! Aggregates about how often values come, and other rare ones, mostly compared with DuckDB.

use crate::common::make_engine;
use crate::{conveniences::{check_errors_of, rows}, subqueries::compare_fixed};
use runtime::Options;

fn run(sql: &str) -> String {
    let engine = make_engine(Options { threads: 2, ..Default::default() });
    rows(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")).1.join("|")
}

#[test]
fn histograms() {
    compare_fixed("histograms", &[
        "SELECT histogram(x), histogram(s), histogram(day), count(*) FROM a",
        "SELECT k, histogram(x), histogram(x % 3) FILTER (WHERE x > 5), sum(x), count(DISTINCT x) FROM a GROUP BY k",
        "SELECT k, histogram(s || ' is a longer text'), histogram(money), max(s) FROM a GROUP BY k",
        "SELECT id, histogram(x % 4) OVER (PARTITION BY k) FROM a",
        "SELECT k, m, histogram(x > 5), count(*) FROM a GROUP BY ROLLUP (k, m)",
        "SELECT k, map_keys(histogram(x)), map_values(histogram(x)), histogram(x)[5] FROM a GROUP BY k",
        "SELECT k, len(map_keys(histogram(b.x))) FROM a JOIN b USING (k) GROUP BY k",
        "SELECT histogram(n) FROM (SELECT k, count(*) AS n FROM a GROUP BY k)",
        "SELECT id, (SELECT histogram(b.m) FROM b WHERE b.k = a.k) FROM a",
        "SELECT histogram(x) FROM a WHERE x > 1000",
        "SELECT histogram(x) FILTER (WHERE x > 1000), count(*) FROM a",
    ]);
}

/// The ones that come most often. Which one is first with the same count is up to each engine, so these have to be different.
#[test]
fn values_that_come_most_often() {
    compare_fixed("top-values", &[
        "SELECT k, list_sort(approx_top_k(x, 1000)) FROM a GROUP BY k",
        "SELECT list_sort(approx_top_k(s, 1000)), len(approx_top_k(s, 1)) FROM a",
        "SELECT approx_top_k(x, 3) FROM a WHERE x > 1000",
    ]);
    let values = "(VALUES (3), (1), (3), (2), (2), (3), (NULL), (NULL), (NULL), (NULL), (7)) AS t (x)";
    assert_eq!(run(&format!("SELECT approx_top_k(x, 1), approx_top_k(x, 2), approx_top_k(x, 3), approx_top_k(x::VARCHAR || '!', 9), approx_top_k(x, 2) FILTER (WHERE x < 3) FROM {values}")), "[3] [3, 2] [3, 2, 1] [3!, 2!, 1!, 7!] [2, 1]");
}

/// The moments are differences of larger numbers, so their last digits depend on how they are calculated.
#[test]
fn moments_and_entropy() {
    compare_fixed("moments", &[
        "SELECT skewness(x) AS about1, kurtosis(x) AS about2, kurtosis_pop(x) AS about3, entropy(x) FROM a",
        "SELECT k, skewness(x) AS about1, kurtosis(x) AS about2, kurtosis_pop(x) AS about3, entropy(x), count(*) FROM a GROUP BY k",
        "SELECT k, skewness(y) AS about1, kurtosis(money) AS about2, entropy(s), entropy(y) FROM a GROUP BY k",
        "SELECT k, skewness(x) FILTER (WHERE x > 3) AS about1, kurtosis(x) FILTER (WHERE m > 1) AS about2, entropy(x) FILTER (WHERE x > 3) FROM a GROUP BY k",
        "SELECT id, skewness(x) OVER (PARTITION BY k) AS about1, entropy(x) OVER (PARTITION BY k), kurtosis(x) OVER (PARTITION BY k) AS about2 FROM a",
        "SELECT id, skewness(x) OVER (ORDER BY id) AS about1, kurtosis(x) OVER (ORDER BY id ROWS 5 PRECEDING) AS about2 FROM a",
        "SELECT skewness(n) AS about1, entropy(n) FROM (SELECT count(*) AS n FROM a GROUP BY k)",
        "SELECT skewness(sum(x)) OVER () AS about1, entropy(sum(x)) OVER () FROM a GROUP BY k",
        "SELECT k, geomean(id + 1), geometric_mean(x + 100), fsum(x), favg(x) FROM a GROUP BY k",
        "SELECT entropy(x), skewness(x) AS about1, kurtosis(x) AS about2, geomean(x) FROM a WHERE x > 1000",
        "SELECT entropy(1), entropy(NULL::INTEGER), skewness(1) AS about1, kurtosis(2) AS about2 FROM a",
        "SELECT id, (SELECT entropy(b.m) FROM b WHERE b.k = a.k), (SELECT skewness(b.x) FROM b WHERE b.k = a.k) AS about1 FROM a",
        "SELECT entropy([x, m]), entropy({'a': x}) FROM a WHERE x IS NOT NULL",
        "SELECT skewness(DISTINCT x) AS about1, kurtosis(DISTINCT m) AS about2 FROM a",
        "SELECT k, skewness(DISTINCT x) AS about1, kurtosis_pop(DISTINCT y) AS about2, count(DISTINCT x) FROM a GROUP BY k",
        // Values that are close to each other, but not to 0. That makes them less exact, but not by much.
        "SELECT o, k, abs(skewness(o + y) - skewness(y)) < 0.01, abs(kurtosis(o + y) - kurtosis(y)) < 0.01, abs(kurtosis_pop(o + x) FILTER (WHERE m > 1) - kurtosis_pop(x) FILTER (WHERE m > 1)) < 0.01 FROM a, (VALUES (0::DOUBLE), (1e6), (1e9), (-1e12)) AS v (o) GROUP BY ALL",
        "SELECT abs(skewness(1e9 + y) - skewness(y)) < 0.01, abs(kurtosis(1e12 - y) - kurtosis(y)) < 0.01, abs(kurtosis_pop(x - 1e12) - kurtosis_pop(x)) < 0.01 FROM a",
        "SELECT id, abs(skewness(1e9 + y) OVER w - skewness(y) OVER w) < 0.01, abs(kurtosis(1e9 + y) OVER w - kurtosis(y) OVER w) < 0.01 FROM a WINDOW w AS (ORDER BY id ROWS BETWEEN 40 PRECEDING AND 10 FOLLOWING)",
        "SELECT id, abs(skewness(1e9 + y) OVER w - skewness(y) OVER w) < 0.01, abs(kurtosis(1e9 + y) OVER w - kurtosis(y) OVER w) < 0.01 FROM a WINDOW w AS (PARTITION BY k ORDER BY id)",
        // All the same.
        "SELECT skewness(0.1::DOUBLE), kurtosis(0.1::DOUBLE), kurtosis_pop(1e15 + 0.3::DOUBLE), count(*) FROM a",
    ]);
    // Exactly 0 for a single value, however many there are.
    assert_eq!(run("SELECT entropy(5), entropy('a'), entropy(i // 100) FROM generate_series(1, 77) AS t (i)"), "0.0 0.0 0.0");
    assert_eq!(run("SELECT round(geomean(x) FILTER (WHERE x > 1), 9), round(geomean(x) OVER (), 9) FROM (VALUES (2), (8), (1)) AS t (x) GROUP BY x HAVING x = 8"), "8.0 8.0");
    check_errors_of(&make_engine(Options { threads: 1, ..Default::default() }), &[
        ("SELECT approx_top_k(x, 0) FROM (VALUES (1)) AS t (x)", "a constant from 1 to 999,999"),
        ("SELECT histogram([x]) FROM (VALUES (1)) AS t (x)", "it's of INTEGER[]"),
        ("SELECT entropy(x) OVER (ORDER BY x) FROM (VALUES (1)) AS t (x)", "only possible for whole partitions"),
    ]);
}
