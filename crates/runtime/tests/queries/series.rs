//! `generate_series` and `range`: as tables of their own, whose values are calculated, next to the rows of other tables, and as lists.

use crate::{common::{make_engine, query_in_time}, conveniences::{check_errors, rows}, subqueries::{compare_fixed, compare_rewritten}};
use compiler::Zone;
use runtime::{Engine, Options};

fn engine() -> Engine {
    make_engine(Options { threads: 2, ..Default::default() })
}

/// Checks all rows.
fn check(queries: &[(&str, &str)]) {
    check_in(&engine(), queries);
}

fn check_in(engine: &Engine, queries: &[(&str, &str)]) {
    for (sql, expected) in queries {
        match rows(engine, sql) {
            Ok((_, rows)) => assert_eq!(rows.join(", "), *expected, "{sql}"),
            Err(error) => panic!("{sql}: {error}"),
        }
    }
}

/// Ends, steps and names. DuckDB, PostgreSQL and DataFusion do the same if they have it at all.
#[test]
fn as_tables() {
    check(&[
        ("SELECT * FROM generate_series(1, 10, 3)", "1, 4, 7, 10"),
        ("SELECT * FROM generate_series(1, 9, 3)", "1, 4, 7"),
        ("SELECT * FROM range(1, 10, 3)", "1, 4, 7"),
        ("SELECT * FROM generate_series(3)", "0, 1, 2, 3"),
        ("SELECT * FROM range(3)", "0, 1, 2"),
        ("SELECT * FROM generate_series(10, 1, -4)", "10, 6, 2"),
        ("SELECT * FROM range(10, 2, -4)", "10, 6"),
        ("SELECT * FROM generate_series(-1, -1)", "-1"),
        // None.
        ("SELECT * FROM generate_series(10, 1)", ""),
        ("SELECT * FROM range(1, 1)", ""),
        ("SELECT * FROM generate_series(1, 10, NULL)", ""),
        ("SELECT * FROM generate_series(NULL, 10)", ""),
        ("SELECT count(*), sum(x) FROM range(5, NULL) t(x)", "0 NULL"),
        // At the ends of 64 bits.
        ("SELECT * FROM generate_series(9223372036854775805, 9223372036854775807)", "9223372036854775805, 9223372036854775806, 9223372036854775807"),
        ("SELECT * FROM generate_series(9223372036854775800, 9223372036854775807, 5)", "9223372036854775800, 9223372036854775805"),
        ("SELECT * FROM range(-9223372036854775807, -9223372036854775808, -1)", "-9223372036854775807"),
        ("SELECT * FROM generate_series(-9223372036854775808, 9223372036854775807, 9223372036854775807)", "-9223372036854775808, -1, 9223372036854775806"),
        ("SELECT * FROM generate_series(-9223372036854775808, 9223372036854775807) LIMIT 2", "-9223372036854775808, -9223372036854775807"),
        ("SELECT count(*) FROM (SELECT * FROM generate_series(-9223372036854775808, 9223372036854775807) LIMIT 3) t", "3"),
        // Names.
        ("SELECT generate_series FROM generate_series(1, 2)", "1, 2"),
        ("SELECT range + 1 FROM range(2)", "1, 2"),
        ("SELECT i FROM generate_series(1, 3) AS i WHERE i > 1", "2, 3"),
        ("SELECT t.generate_series FROM generate_series(1, 2) AS t", "1, 2"),
        ("SELECT * FROM generate_series(1, 2) AS t(x) WHERE t.x = 2", "2"),
        ("SELECT * FROM generate_series(5, 7) WITH ORDINALITY", "5 1, 6 2, 7 3"),
        ("SELECT x, n FROM range(9, 0, -4) WITH ORDINALITY AS t(x, n) WHERE n > 1", "5 2, 1 3"),
        ("SELECT * FROM unnest(generate_series(1, 2)) AS t(x)", "1, 2"),
        // Known once a subquery has run.
        ("SELECT * FROM generate_series(1, (SELECT max(n) FROM (VALUES (2), (3)) t(n)))", "1, 2, 3"),
        ("SELECT count(*), max(x) FROM range((SELECT 1000000)) t(x)", "1000000 999999"),
        ("SELECT * FROM generate_series(1, (SELECT n FROM (VALUES (2)) t(n) WHERE n > 5))", ""),
    ]);
    check_errors(&[
        ("SELECT * FROM generate_series(1, 10, 0)", "step is 0"),
        ("SELECT * FROM generate_series(1.5, 4)", "whole numbers, dates and timestamps"),
        ("SELECT * FROM generate_series(1, 4, 0.5)", "step must be a whole number"),
        ("SELECT * FROM generate_series(DATE '2024-01-30', DATE '2024-02-02')", "without an interval"),
        ("SELECT * FROM generate_series(DATE '2024-01-30', DATE '2024-02-02', 1)", "must be an interval"),
        ("SELECT * FROM generate_series(DATE '2024-01-30', DATE '2024-02-02', INTERVAL '0 days')", "step is 0"),
        ("SELECT * FROM generate_series(DATE '2024-01-31', DATE '2024-05-01', INTERVAL '1 month -31 days')", "both positive and negative parts"),
        ("SELECT count(*) FROM generate_series(-9223372036854775808, 9223372036854775807)", "280 trillion"),
        ("SELECT * FROM generate_series(1, n) t, (VALUES (2)) u(n)", "`n`"),
    ]);
}

#[test]
fn of_dates() {
    check(&[
        ("SELECT * FROM generate_series(DATE '2024-02-28', DATE '2024-03-02', INTERVAL '1' DAY)", "2024-02-28 00:00:00, 2024-02-29 00:00:00, 2024-03-01 00:00:00, 2024-03-02 00:00:00"),
        ("SELECT * FROM range(DATE '2024-02-28', DATE '2024-03-02', INTERVAL '2 days')", "2024-02-28 00:00:00, 2024-03-01 00:00:00"),
        ("SELECT * FROM generate_series(DATE '2024-03-15', DATE '2024-02-28', INTERVAL '-1 week')", "2024-03-15 00:00:00, 2024-03-08 00:00:00, 2024-03-01 00:00:00"),
        ("SELECT * FROM generate_series(DATE '2024-03-01', DATE '2024-03-02', INTERVAL '12 hours')", "2024-03-01 00:00:00, 2024-03-01 12:00:00, 2024-03-02 00:00:00"),
        ("SELECT * FROM generate_series(TIMESTAMP '2024-01-31 10:00:00', TIMESTAMP '2024-01-31 12:00:00', INTERVAL '45 minutes')", "2024-01-31 10:00:00, 2024-01-31 10:45:00, 2024-01-31 11:30:00"),
        ("SELECT * FROM generate_series('2024-01-31'::TIMESTAMP, '2024-02-02', '1 day')", "2024-01-31 00:00:00, 2024-02-01 00:00:00, 2024-02-02 00:00:00"),
        // Each one comes from the one before.
        ("SELECT * FROM generate_series(DATE '2024-01-31', DATE '2024-05-31', INTERVAL '1' MONTH)", "2024-01-31 00:00:00, 2024-02-29 00:00:00, 2024-03-29 00:00:00, 2024-04-29 00:00:00, 2024-05-29 00:00:00"),
        ("SELECT * FROM generate_series(TIMESTAMP '2024-05-31 08:30:00', TIMESTAMP '2024-01-31', INTERVAL '-1' MONTH)", "2024-05-31 08:30:00, 2024-04-30 08:30:00, 2024-03-30 08:30:00, 2024-02-29 08:30:00"),
        ("SELECT * FROM range(DATE '2024-01-01', DATE '2025-01-01', INTERVAL '6 months')", "2024-01-01 00:00:00, 2024-07-01 00:00:00"),
        ("SELECT * FROM generate_series(DATE '2024-01-31', DATE '2024-08-01', INTERVAL '1 month 2 days') AS d WHERE extract(month FROM d) > 3", "2024-04-04 00:00:00, 2024-05-06 00:00:00, 2024-06-08 00:00:00, 2024-07-10 00:00:00"),
        ("SELECT * FROM generate_series(DATE '2023-02-28', DATE '2025-03-01', INTERVAL '1 year') WITH ORDINALITY", "2023-02-28 00:00:00 1, 2024-02-28 00:00:00 2, 2025-02-28 00:00:00 3"),
        ("SELECT * FROM generate_series(DATE '2024-01-31', NULL, INTERVAL '1' MONTH)", ""),
        ("SELECT count(*), max(x) FROM generate_series(DATE '0001-01-31', DATE '2000-01-01' + 72318015, INTERVAL '1' MONTH) t(x)", "2399988 199999-12-28 00:00:00"),
        ("SELECT * FROM generate_series(DATE '2024-01-31', (SELECT DATE '2024-03-01'), INTERVAL '1' MONTH)", "2024-01-31 00:00:00, 2024-02-29 00:00:00"),
    ]);
}

/// Clocks are set forward on 2024-03-31 at 2:00, and back on 2024-10-27 at 3:00.
#[test]
fn in_a_time_zone() {
    let engine = make_engine(Options { threads: 2, time_zone: Zone::named("Europe/Warsaw").unwrap(), ..Default::default() });
    let of_each_row = "FROM (VALUES (1, TIMESTAMPTZ '2024-08-31'), (2, NULL), (3, TIMESTAMPTZ '2024-10-26 12:00:00')) t(id, m)";
    check_in(&engine, &[
        // By the local time, as in PostgreSQL and DuckDB.
        ("SELECT * FROM generate_series(TIMESTAMPTZ '2024-10-26 12:00:00', TIMESTAMPTZ '2024-10-28 12:00:00', INTERVAL '1 day')", "2024-10-26 12:00:00+02, 2024-10-27 12:00:00+01, 2024-10-28 12:00:00+01"),
        ("SELECT * FROM range(DATE '2024-08-31', TIMESTAMPTZ '2024-11-30', INTERVAL '1 month')", "2024-08-31 00:00:00+02, 2024-09-30 00:00:00+02, 2024-10-30 00:00:00+01"),
        ("SELECT range(TIMESTAMPTZ '2024-10-26', TIMESTAMPTZ '2024-10-29', INTERVAL '1 day')", "['2024-10-26 00:00:00+02', '2024-10-27 00:00:00+02', '2024-10-28 00:00:00+01']"),
        // By the time that passes.
        ("SELECT * FROM generate_series(TIMESTAMPTZ '2024-10-26 12:00:00', TIMESTAMPTZ '2024-10-28 12:00:00', INTERVAL '24 hours')", "2024-10-26 12:00:00+02, 2024-10-27 11:00:00+01, 2024-10-28 11:00:00+01"),
        ("SELECT * FROM generate_series(TIMESTAMPTZ '2024-10-27 02:00:00+02', TIMESTAMPTZ '2024-10-27 03:00:00', INTERVAL '30 minutes')", "2024-10-27 02:00:00+02, 2024-10-27 02:30:00+02, 2024-10-27 02:00:00+01, 2024-10-27 02:30:00+01, 2024-10-27 03:00:00+01"),
        // A time that isn't there on one day. It stays an hour later on all days after it, as in PostgreSQL and DuckDB, because each value comes from the one before.
        ("SELECT * FROM generate_series(TIMESTAMPTZ '2024-03-30 02:30:00', TIMESTAMPTZ '2024-04-01 12:00:00', INTERVAL '1 day')", "2024-03-30 02:30:00+01, 2024-03-31 03:30:00+02, 2024-04-01 03:30:00+02"),
        ("SELECT * FROM generate_series(TIMESTAMPTZ '2024-10-26', TIMESTAMPTZ '2024-10-28', INTERVAL '1 day 1 hour')", "2024-10-26 00:00:00+02, 2024-10-27 01:00:00+02"),
        // For each row.
        (&format!("SELECT id, x {of_each_row}, generate_series(m, TIMESTAMPTZ '2024-11-01', INTERVAL '1 month') s(x) ORDER BY id, x"), "1 2024-08-31 00:00:00+02, 1 2024-09-30 00:00:00+02, 1 2024-10-30 00:00:00+01, 3 2024-10-26 12:00:00+02"),
        (&format!("SELECT id, x, n {of_each_row} LEFT JOIN LATERAL generate_series(m, TIMESTAMPTZ '2024-10-27 23:00:00', INTERVAL '15 days') WITH ORDINALITY s(x, n) ON true ORDER BY id, n"),
            "1 2024-08-31 00:00:00+02 1, 1 2024-09-15 00:00:00+02 2, 1 2024-09-30 00:00:00+02 3, 1 2024-10-15 00:00:00+02 4, 2 NULL NULL, 3 2024-10-26 12:00:00+02 1"),
        (&format!("SELECT id, unnest(range(m, m + INTERVAL '3 hours', INTERVAL '1 hour')) {of_each_row} WHERE id > 1"), "3 2024-10-26 12:00:00+02, 3 2024-10-26 13:00:00+02, 3 2024-10-26 14:00:00+02"),
        (&format!("SELECT id, unnest(range(m, m + INTERVAL '2 days', INTERVAL '1 day')) {of_each_row} WHERE id > 1"), "3 2024-10-26 12:00:00+02, 3 2024-10-27 12:00:00+01"),
        ("SELECT count(*) FROM generate_series(now() - INTERVAL '7 days', now(), INTERVAL '1 day')", "8"),
        ("SELECT count(*) FROM generate_series(TIMESTAMPTZ '2024-01-01', TIMESTAMPTZ '2025-01-01', INTERVAL '1 hour') t(x) WHERE x < TIMESTAMPTZ '2024-01-03'", "48"),
    ]);
    // Going down, the day also comes before the hours, as in PostgreSQL. DuckDB subtracts the hours first, and returns 17:30 on the 13th.
    let engine_there = make_engine(Options { threads: 2, time_zone: Zone::named("America/Sao_Paulo").unwrap(), ..Default::default() });
    check_in(&engine_there, &[
        ("SELECT * FROM generate_series(TIMESTAMPTZ '2017-10-15 01:30:00-02', TIMESTAMPTZ '2017-10-12', INTERVAL '-1 day -7 hours')", "2017-10-15 01:30:00-02, 2017-10-13 18:30:00-03, 2017-10-12 11:30:00-03"),
    ]);
    for (query, expected) in [
        ("SELECT * FROM generate_series(TIMESTAMPTZ '2024-10-26', TIMESTAMPTZ '2024-10-28', INTERVAL '1 day -1 hour')".to_string(), "both positive and negative parts"),
        (format!("SELECT range(m, m + INTERVAL '2 days', INTERVAL '1 day') {of_each_row}"), "or of days with a time zone, that depends on the row"),
    ] {
        let error = engine.query(&query).unwrap_err().to_string();
        assert!(error.contains(expected), "{query}: {error}");
    }
}

/// Filters and joins only make the rows that they need, or these would take hours.
#[test]
fn only_needed_values() {
    let series = "generate_series(1, 1000000000000000, 7) AS s(i)";
    let queries = [
        (format!("SELECT count(*), sum(i) FROM {series} WHERE i BETWEEN 700 AND 720"), "3 2124"),
        (format!("SELECT i FROM {series} WHERE i = 8"), "8"),
        (format!("SELECT count(*) FROM {series} WHERE i = 9"), "0"),
        (format!("SELECT i FROM {series} WHERE i > 999999999999990"), "999999999999995"),
        (format!("SELECT i FROM {series} LIMIT 2 OFFSET 3"), "22, 29"),
        (format!("SELECT i FROM {series} WHERE i % 5 = 0 LIMIT 2"), "15, 50"),
        (format!("SELECT i, v FROM {series} JOIN (VALUES (8, 'a'), (9, 'b'), (70000000001, 'c')) t(k, v) ON k = i ORDER BY i"), "8 a, 70000000001 c"),
        (format!("SELECT v, i FROM (VALUES (8, 'a'), (9, 'b')) t(k, v) LEFT JOIN {series} ON k = i ORDER BY v"), "a 8, b NULL"),
        (format!("SELECT v FROM (VALUES (8, 'a'), (9, 'b')) t(k, v) WHERE k IN (SELECT i FROM {series}) ORDER BY v"), "a"),
        ("SELECT d FROM generate_series(TIMESTAMP '0001-01-01', TIMESTAMP '9999-01-01', INTERVAL '1 microsecond') t(d) WHERE d BETWEEN TIMESTAMP '2024-01-01' AND TIMESTAMP '2024-01-01 00:00:00.000001'".into(), "2024-01-01 00:00:00, 2024-01-01 00:00:00.000001"),
        ("SELECT min(i), max(i) FROM generate_series(5, 9000000000) s(i)".into(), "5 9000000000"),
        ("SELECT max(n) FROM (SELECT unnest(generate_series(1, 3000000000)) AS n LIMIT 5)".into(), "5"),
    ];
    let engine = engine();
    for (sql, expected) in queries {
        let result = query_in_time(&engine, &sql, 20).unwrap_or_else(|error| panic!("{sql}: {error}"));
        let text = |value: Option<runtime::Value>| value.map_or("NULL".to_string(), |value| value.to_string());
        let rows: Vec<String> = result.rows.iter().map(|row| row.map(text).collect::<Vec<_>>().join(" ")).collect();
        assert_eq!(rows.join(", "), expected, "{sql}");
    }
}

#[test]
fn next_to_other_tables() {
    compare_fixed("series", &[
        // Filling gaps.
        "SELECT i, count(a.id), sum(x) FROM generate_series(-2, 12) s(i) LEFT JOIN a ON a.k = i GROUP BY i",
        "SELECT i, n FROM range(-5, 20, 2) s(i) LEFT JOIN (SELECT k, count(*) AS n FROM a GROUP BY k) ON k = i WHERE i % 3 = 0",
        "SELECT a.id, i FROM a LEFT JOIN generate_series(2, 5) s(i) ON a.k = i",
        "SELECT a.id, i FROM a FULL JOIN generate_series(2, 5) s(i) ON a.k = i",
        "SELECT a.id, i FROM a JOIN generate_series(3, 100, 2) s(i) ON a.k = i AND a.x > i",
        "SELECT a.id, i FROM a, range(3) s(i)",
        "SELECT id FROM a WHERE k IN (SELECT * FROM generate_series(1, 9, 3))",
        "SELECT id FROM a WHERE k NOT IN (SELECT * FROM generate_series(1, 9, 3))",
        "SELECT i FROM range(12) s(i) WHERE NOT EXISTS (SELECT * FROM a WHERE a.k = i)",
        "SELECT i FROM range(12) s(i) WHERE i > (SELECT min(k) FROM a)",
        "SELECT i, (SELECT count(*) FROM a WHERE a.k = i), (SELECT max(id) FROM a WHERE a.k < i) FROM range(8) s(i)",
        // The last value before each one.
        "SELECT i, a.k FROM generate_series(-1, 12) s(i) ASOF LEFT JOIN a ON i >= a.k",
        "SELECT a.id, i FROM a ASOF JOIN range(1, 1000000, 3) s(i) ON a.k >= i",
        "SELECT i, sum(i) OVER (ORDER BY i ROWS 2 PRECEDING) FROM generate_series(1, 5000) s(i)",
        "SELECT i % 7 AS m, count(*), sum(i), min(i), max(i) FROM range(300000) s(i) GROUP BY m",
        "SELECT * FROM range(3) UNION ALL SELECT k FROM a",
        "SELECT * FROM range(10) EXCEPT SELECT k FROM a",
        // Ends that come from a subquery.
        "SELECT i, count(a.id) FROM generate_series((SELECT min(k) FROM a), (SELECT max(k) FROM a)) s(i) LEFT JOIN a ON a.k = i GROUP BY i",
        "SELECT i FROM range((SELECT max(id) FROM a WHERE k = 1000)) s(i)",
        // Of each row.
        "SELECT a.id, i FROM a, generate_series(1, k) s(i)",
        "SELECT a.id, i, i * x FROM a, range(k, k + 3) s(i) WHERE i % 2 = 0",
        "SELECT a.id, i FROM a CROSS JOIN LATERAL generate_series(k, 0, -2) s(i)",
        "SELECT a.id, i FROM a, generate_series(id, id + 100, k * k + 30) s(i)",
        "SELECT a.id, i FROM a, generate_series(0, 20, CASE WHEN k % 2 = 0 THEN 7 ELSE -7 END) s(i)",
        "SELECT a.id, i, n FROM a, generate_series(1, k) WITH ORDINALITY s(i, n)",
        "SELECT a.id, i FROM a LEFT JOIN LATERAL generate_series(3, k) s(i) ON true",
        "SELECT a.id, i, n FROM a LEFT JOIN LATERAL generate_series(3, k) WITH ORDINALITY s(i, n) ON true",
        "SELECT count(*), sum(i), count(DISTINCT a.id) FROM a, range(k * 1000) s(i)",
        "SELECT i, count(*) FROM a, generate_series(k, m) s(i) GROUP BY i",
        "SELECT a.id, i, j FROM a, range(k) s(i), range(i) t(j)",
        "SELECT i, j FROM range(6) s(i), generate_series(i, 7, 3) t(j)",
        "SELECT a.id, b.id, i FROM a JOIN b ON a.k = b.k, range(b.k) s(i) WHERE i > 1",
        "SELECT a.id, i FROM a, generate_series(1, k) s(i) JOIN b ON b.id = i",
        // Of subqueries around them.
        "SELECT id, (SELECT sum(i) FROM generate_series(1, k) s(i)), (SELECT count(*) FROM range(k) s(i) WHERE i % 2 = 0) FROM a",
        "SELECT id, (SELECT string_agg(i, ',' ORDER BY i) FROM range(a.k) s(i)) FROM a",
        "SELECT id FROM a WHERE EXISTS (SELECT * FROM generate_series(3, a.k) s(i) WHERE i * i > a.x)",
        "SELECT id FROM a WHERE 4 IN (SELECT * FROM generate_series(1, a.k))",
        // In SELECT.
        "SELECT id, unnest(generate_series(1, k)) AS i FROM a",
        "SELECT id, unnest(range(k)) AS i, unnest(range(m)) AS j FROM a",
    ]);
}

/// As in PostgreSQL, `generate_series` in `SELECT` makes rows. The others say how to write the same with `unnest`.
#[test]
fn rows_in_select() {
    let days = "generate_series(min(day), max(day), INTERVAL '1 day')";
    compare_rewritten("series-in-select", &[
        ("SELECT id, generate_series(1, k) FROM a", "SELECT id, unnest(generate_series(1, k)) FROM a"),
        ("SELECT id, generate_series(1, k) * 10 + x, 'n' || generate_series(1, k) FROM a", "SELECT id, unnest(generate_series(1, k)) * 10 + x, 'n' || unnest(generate_series(1, k)) FROM a"),
        ("SELECT id, day - generate_series(0, 2)::INTEGER, k + (generate_series(1, 2)) FROM a", "SELECT id, day - unnest(generate_series(0, 2))::INTEGER, k + unnest(generate_series(1, 2)) FROM a"),
        (&format!("SELECT k, {days}::DATE AS d FROM a GROUP BY k"), &format!("SELECT k, unnest({days})::DATE AS d FROM a GROUP BY k")),
        (&format!("WITH days AS (SELECT {days}::DATE AS d FROM a) SELECT d, count(b.id) FROM days LEFT JOIN b ON b.day = d GROUP BY d"),
            &format!("WITH days AS (SELECT unnest({days})::DATE AS d FROM a) SELECT d, count(b.id) FROM days LEFT JOIN b ON b.day = d GROUP BY d")),
        ("SELECT date_trunc('month', generate_series(day, day + 70, INTERVAL '1 month'))::DATE FROM a", "SELECT date_trunc('month', unnest(generate_series(day, day + 70, INTERVAL '1 month')))::DATE FROM a"),
        ("SELECT id, regexp_split_to_table(s, ' ') FROM a", "SELECT id, unnest(regexp_split_to_array(s, ' ')) FROM a"),
        ("SELECT id, w, n FROM a, regexp_split_to_table(s, '\\s') WITH ORDINALITY AS u(w, n)", "SELECT id, w, n FROM a, unnest(regexp_split_to_array(s, '\\s')) WITH ORDINALITY AS u(w, n)"),
        ("SELECT id, string_to_table FROM a, string_to_table(s, 'o')", "SELECT id, w FROM a, unnest(CASE WHEN s = '' THEN [] ELSE string_split(s, 'o') END) AS u(w)"),
    ]);
    let engine = engine();
    let (names, rows) = crate::conveniences::rows(&engine, "SELECT generate_series(1, 2), generate_series(1, 3) AS b ORDER BY generate_series(1, 3) DESC").unwrap();
    assert_eq!((&names[..], &rows[..]), ("generate_series(1, 2) b", &["NULL 3", "2 2", "1 1"].map(String::from)[..]));
}

#[test]
fn as_lists() {
    compare_fixed("series-lists", &[
        "SELECT id, range(k), list_reverse(generate_series(1, k)), list_reverse(generate_series(k, 0, -3)) FROM a",
        "SELECT id, len(range(k)), range(k)[2], array_contains(range(k), 3) FROM a WHERE range(k)[1] = 0",
        "SELECT len(generate_series(1, 3)), range(1, 3), 5, [generate_series(1, 3)], generate_series(1, 3)[2]",
        "SELECT range(3, 1), range(0), range(NULL, 3), range(3, NULL), range(-9223372036854775808, 9223372036854775807, 9223372036854775807)",
        "SELECT len(range(100000)), range(100000)[77777]",
        "SELECT id, range(k) AS l FROM a ORDER BY l, id",
    ]);
    check(&[
        ("SELECT list_concat(generate_series(DATE '2024-01-31', DATE '2024-03-31', INTERVAL '1' MONTH))", "['2024-01-31 00:00:00', '2024-02-29 00:00:00', '2024-03-29 00:00:00']"),
        ("SELECT range(DATE '2024-01-31', (SELECT DATE '2024-03-01'), INTERVAL '1' MONTH)", "['2024-01-31 00:00:00', '2024-02-29 00:00:00']"),
        ("SELECT range(d, d + 3, INTERVAL '1 day') FROM (VALUES (DATE '2024-02-28')) t(d)", "['2024-02-28 00:00:00', '2024-02-29 00:00:00', '2024-03-01 00:00:00']"),
    ]);
    check_errors(&[
        ("SELECT range(9000000000)", "list"),
        ("SELECT range(k * 5000000000) FROM (VALUES (1)) t(k)", "list"),
        ("SELECT generate_series(1, k, k) FROM (VALUES (1), (0)) t(k)", "zero"),
        ("SELECT range(1, k, k) FROM (VALUES (1), (0)) t(k)", "zero"),
        ("SELECT * FROM (VALUES (1), (0)) t(k), generate_series(1, k + 5, k)", "zero"),
        ("SELECT range(d, d + 90, INTERVAL '1 month') FROM (VALUES (DATE '2024-02-28')) t(d)", "`unnest`"),
        ("SELECT len(generate_series(d, d + 90, INTERVAL '1 month')) FROM (VALUES (DATE '2024-02-28')) t(d)", "`unnest`"),
        ("SELECT count(*) FROM (VALUES (1)) t(k), range(k * 5000000000) s(i)", "4 billion"),
    ]);
}

/// Timestamps that depend on the row, also with months in the step.
#[test]
fn dates_of_each_row() {
    let days = "(SELECT id, DATE '2024-01-31' + (k * 13) AS d, m, x FROM a) t";
    let queries: [String; 10] = [
        format!("SELECT id, e FROM {days}, generate_series(d, DATE '2024-06-30', INTERVAL '1 month') s(e)"),
        format!("SELECT id, e FROM {days}, range(d, d + 200, INTERVAL '2 months 1 day') s(e)"),
        format!("SELECT id, e FROM {days}, generate_series(d, DATE '2023-02-28', INTERVAL '-1 month') s(e)"),
        format!("SELECT id, e, n FROM {days} LEFT JOIN LATERAL generate_series(d, DATE '2024-03-31', INTERVAL '1 month') WITH ORDINALITY s(e, n) ON true"),
        format!("SELECT id, e FROM {days}, generate_series(d::TIMESTAMP + INTERVAL '100 minutes', TIMESTAMP '2025-06-30', INTERVAL '1 month 1 hour') s(e)"),
        format!("SELECT id, e FROM {days}, generate_series(d, d + 2, INTERVAL '7 hours') s(e)"),
        format!("SELECT id, e FROM {days}, generate_series(d, d + 20, INTERVAL '1 week') s(e)"),
        format!("SELECT count(*), min(e), max(e) FROM {days}, generate_series(d - 200000, d, INTERVAL '1 month') s(e)"),
        "SELECT day, count(id) FROM generate_series(DATE '2024-01-20', DATE '2024-05-01', INTERVAL '1 day') s(day) LEFT JOIN (SELECT id, DATE '2024-01-31' + (k * 13) AS d FROM a) ON d = day GROUP BY day".into(),
        "SELECT month, count(id) FROM generate_series(DATE '2023-12-01', DATE '2024-05-01', INTERVAL '1 month') s(month) LEFT JOIN (SELECT id, DATE '2024-01-31' + (k * 13) AS d FROM a) ON date_trunc('month', d) = month GROUP BY month".into(),
    ];
    compare_fixed("series-dates", &queries.each_ref().map(|query| &query[..]));
}
