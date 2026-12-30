//! Dates and timestamps that are infinite, as in `valid_to = 'infinity'`. PostgreSQL and DuckDB have them, and nearly always agree.

use crate::common::*;
use runtime::{Engine, MemoryColumn, MemoryTable, Options, Type, Zone};

/// About half of them are infinite, or null. `e` is always finite, and so is `u`.
const TABLE: &str = "SET TimeZone = 'UTC'; CREATE TABLE t AS SELECT
    CASE i % 6 WHEN 0 THEN 'infinity'::DATE WHEN 1 THEN '-infinity'::DATE WHEN 2 THEN NULL ELSE DATE '2020-01-30' + (i * 37 % 1500)::INTEGER END AS d,
    CASE i % 7 WHEN 0 THEN 'infinity'::TIMESTAMP WHEN 1 THEN '-infinity'::TIMESTAMP WHEN 2 THEN NULL ELSE TIMESTAMP '2020-01-30 23:10:00' + INTERVAL (i * 977 % 50000) HOUR END AS t,
    CASE i % 5 WHEN 0 THEN 'infinity'::TIMESTAMPTZ WHEN 1 THEN '-infinity'::TIMESTAMPTZ ELSE TIMESTAMPTZ '2020-03-29 00:30:00+00' + INTERVAL (i * 977 % 50000) HOUR END AS z,
    DATE '2020-01-31' + (i * 41 % 1500)::INTEGER AS e, TIMESTAMP '2021-01-01 05:06:07' + INTERVAL (i * 13) MINUTE AS u, (i % 5 - 2)::INTEGER AS n, i::INTEGER AS i FROM range(300) AS r(i);\n";

const COLUMNS: &str = "{'d': 'DATE', 't': 'TIMESTAMP', 'z': 'TIMESTAMPTZ', 'e': 'DATE', 'u': 'TIMESTAMP', 'n': 'INTEGER', 'i': 'INTEGER'}";

/// The same rows in files of all kinds. Only the ones in Parquet say what the largest and the smallest values are.
fn sources(directory: &Directory) -> Vec<(&'static str, String)> {
    let path = |name: &str| directory.0.join(name).display().to_string();
    let copy = |name: &str, options: &str| format!("COPY t TO '{}' ({options});\n", path(name));
    duckdb(&(TABLE.to_string() + &copy("t.parquet", "FORMAT parquet") + &copy("t.csv", "FORMAT csv, HEADER") + &copy("t.json", "FORMAT json")));
    vec![("Parquet", format!("'{}'", path("t.parquet"))), ("CSV", format!("read_csv('{}', columns = {COLUMNS})", path("t.csv"))), ("JSON", format!("read_json('{}', columns = {COLUMNS})", path("t.json")))]
}

#[test]
fn like_duckdb() {
    let mut exprs: Vec<String> = [
        // As text, and next to other values
        "d", "t", "z", "d::VARCHAR", "t::VARCHAR", "z::VARCHAR", "'to ' || d || ', ' || t || '.'", "'at ' || z", "to_json(d)", "to_json(t)", "[d, e]", "[t, u]::VARCHAR", "{'a': d, 'b': n}", "coalesce(d, 'infinity')", "coalesce(t, u)", "CASE WHEN n > 0 THEN d ELSE e END", "nullif(d, 'infinity')", "d::VARCHAR::DATE", "t::VARCHAR::TIMESTAMP", "z::VARCHAR::TIMESTAMPTZ", "TRY_CAST(d::VARCHAR AS TIMESTAMP)",
        // Other types
        "d::TIMESTAMP", "t::DATE", "z::TIMESTAMP", "z::DATE", "t::TIMESTAMPTZ", "d::TIMESTAMPTZ", "t::TIMESTAMP_NS", "d::TIMESTAMP_NS", "t::TIMESTAMP_NS::VARCHAR", "t::TIMESTAMP_NS::TIMESTAMP", "t::TIMESTAMP_NS::DATE", "(d + n)::TIMESTAMP::DATE",
        // Calculating with them
        "d + n", "d - n", "d + 1", "d + nullif(n, 1)", "t + nullif(n, 1) * INTERVAL '1 month'", "z - nullif(n, 1) * INTERVAL '1 hour'", "(d + 1 IS NULL)::INTEGER + (extract(year FROM t) IS NULL)::INTEGER", "(d + INTERVAL '1 day')::DATE", "(d - INTERVAL '1 month')::DATE", "(d + n * INTERVAL '1 month')::DATE", "d + INTERVAL '5 hours'", "t + INTERVAL '1 month 2 hours'", "t - INTERVAL '90 minutes'", "t + n * INTERVAL '1 day'", "z + INTERVAL '1 month'", "z - INTERVAL '3 hours'", "z + n * INTERVAL '1 day'", "date_add(d, INTERVAL '1 year')::DATE",
        "date_trunc('month', d)::TIMESTAMP", "date_trunc('month', t)", "date_trunc('week', t)", "date_trunc('hour', t)", "date_trunc('day', z)", "date_trunc('hour', z)", "time_bucket(INTERVAL '1 day', t)", "time_bucket(INTERVAL '15 minutes', t)", "time_bucket(INTERVAL '3 months', t)", "date_trunc('month', d + INTERVAL '1 month')::DATE - 1", "date_trunc('year', t + n * INTERVAL '1 day') + INTERVAL '1 month'",
        "t AT TIME ZONE 'Europe/Warsaw'", "z AT TIME ZONE 'Europe/Warsaw'", "d - e IS NULL OR isinf(d)", "greatest(d, e)", "least(d, e)", "greatest(t, u)", "least(z, u::TIMESTAMPTZ)",
        // Parts
        "extract(year FROM d)", "extract(month FROM t)", "extract(day FROM z)", "extract(dow FROM d)", "extract(week FROM t)", "extract(hour FROM t)", "extract(second FROM z)", "extract(quarter FROM d + n)", "extract(year FROM d) + n", "extract(isoyear FROM d)", "extract(epoch FROM t)", "extract(epoch FROM z)", "extract(epoch FROM d)", "extract(epoch FROM t) / 60", "dayname(d)", "monthname(t)", "extract(year FROM d) IS NULL", "coalesce(extract(year FROM d), 0)", "CASE extract(month FROM d) WHEN 1 THEN 'a' WHEN 2 THEN 'b' WHEN 3 THEN 'c' WHEN 4 THEN 'd' WHEN 5 THEN 'e' ELSE 'f' END",
        "date_diff('day', d, e)", "date_diff('month', e, d)", "date_diff('hour', t, u)", "date_sub('month', t, u)", "date_diff('day', z, u::TIMESTAMPTZ)", "isfinite(d)", "isfinite(t)", "isfinite(z)", "isinf(d)", "isinf(t + INTERVAL '1 day')", "isfinite(d::TIMESTAMP)",
        // Comparing
        "d < e", "d > e", "d = t", "d < t", "t >= d", "t = u", "z > u::TIMESTAMPTZ", "t < z", "d = 'infinity'", "d <> 'infinity'", "d < 'infinity'", "'-infinity' < t", "t = DATE 'infinity'", "d = TIMESTAMP '-infinity'", "z = 'infinity'", "d <= DATE 'infinity'", "t BETWEEN '-infinity' AND '2021-01-01'", "e BETWEEN d AND 'infinity'", "d IN ('infinity', '2020-05-20')", "d NOT IN ('infinity', '-infinity')", "t IN ('infinity')", "d IS NOT DISTINCT FROM t::DATE",
        "d + 5 > DATE '2021-01-01'", "d + n = 'infinity'", "d + INTERVAL '1 year' < 'infinity'", "t - INTERVAL '1 day' > TIMESTAMP '2021-01-01'", "t::DATE = 'infinity'", "date_trunc('month', t) = 'infinity'", "date_trunc('month', t) > '2021-01-01'", "t::DATE > '2021-01-01'",
    ].map(String::from).into();
    exprs.extend(["ts", "tn"].iter().map(|of| of.replace("ts", "last_day(e)").replace("tn", "last_day(u)")));
    let mut queries: Vec<String> = exprs.iter().map(|expr| format!("SELECT i, {expr} FROM {{}}")).collect();
    queries.extend(exprs.iter().filter(|expr| ["<", ">", "=", " IN ", "isfinite", "isinf"].iter().any(|op| expr.contains(op)) && !expr.contains("CASE")).map(|expr| format!("SELECT count(*), sum(i) FROM {{}} WHERE {expr}")));
    queries.extend([
        "SELECT min(d), max(d), min(t), max(t), min(z), max(z), count(d), count(DISTINCT d), count(DISTINCT t::DATE) FROM {}", "SELECT n, min(d), max(t), max(d + 1), min(date_trunc('month', t)) FROM {} GROUP BY n", "SELECT max(d) FROM {} WHERE isfinite(d)", "SELECT max(d) FILTER (WHERE d < 'infinity') FROM {}",
        "SELECT d, count(*), sum(i) FROM {} GROUP BY d", "SELECT date_trunc('month', t) AS m, count(*) FROM {} GROUP BY m", "SELECT extract(year FROM d) AS y, count(*) FROM {} GROUP BY y", "SELECT t::DATE AS day, d, count(*) FROM {} GROUP BY ALL", "SELECT DISTINCT d + 1 FROM {}", "SELECT d + n AS x, count(*) FROM {} GROUP BY x HAVING x > '2021-01-01'",
        "SELECT count(extract(year FROM d)), sum(extract(year FROM d)), avg(extract(month FROM t)), count(d + 1), count(d + n), count(d - e) FROM {} WHERE isfinite(d) OR d IS NULL", "SELECT count(extract(year FROM d)), sum(extract(year FROM d)), avg(extract(month FROM t)), count(d + 1), count(d + n) FROM {}", "SELECT n, count(extract(year FROM d)), sum(extract(year FROM d)), max(extract(month FROM t)) FROM {} GROUP BY n",
        "SELECT i, row_number() OVER (ORDER BY d, i), rank() OVER (ORDER BY t DESC NULLS LAST), lag(d) OVER (ORDER BY t NULLS LAST, i) FROM {}", "SELECT i, max(d) OVER (PARTITION BY n), first_value(t) OVER (PARTITION BY n ORDER BY i) FROM {}",
        "SELECT i, count(*) OVER (ORDER BY d RANGE BETWEEN INTERVAL '10 days' PRECEDING AND CURRENT ROW) FROM {} WHERE d IS NOT NULL", "SELECT i, count(*) OVER (ORDER BY t RANGE BETWEEN INTERVAL '100 days' PRECEDING AND INTERVAL '2 hours' FOLLOWING) FROM {} WHERE t IS NOT NULL",
        "SELECT i, d FROM {} ORDER BY d DESC NULLS LAST, i LIMIT 60", "SELECT i, d FROM {} ORDER BY d + 1 NULLS LAST, i LIMIT 60", "SELECT i, t FROM {} ORDER BY t NULLS LAST, i LIMIT 60", "SELECT arg_max(i, d) = arg_max(i, d + 1), max_by(d, i) FROM {} WHERE i % 6 > 2",
        "SELECT count(*), sum(a.i * b.i) FROM {} AS a JOIN {} AS b ON a.d = b.t::DATE", "SELECT count(*), sum(a.i * b.i) FROM {} AS a JOIN {} AS b ON a.d = b.t", "SELECT count(*), sum(a.i) FROM {} AS a JOIN {} AS b ON a.d + 1 = b.d + 1", "SELECT count(*), sum(a.i + b.i) FROM {} AS a JOIN {} AS b ON a.d + 1 = b.d AND a.n = b.n",
        // The usual reason for them: something that's valid from one time to another, or until it changes.
        "SELECT count(*), sum(a.i), count(DISTINCT b.i) FROM {} AS a JOIN {} AS b ON a.u >= b.e AND a.u < b.d", "SELECT count(*), sum(a.i + b.i) FROM {} AS a JOIN {} AS b ON a.u BETWEEN b.d AND b.t AND a.n = b.n", "SELECT a.i, count(b.i) FROM {} AS a LEFT JOIN {} AS b ON a.u >= b.e AND a.u < coalesce(b.d, 'infinity') GROUP BY a.i",
        "SELECT count(*), sum(a.i + b.i) FROM {} AS a JOIN {} AS b ON a.e >= b.e AND a.e < b.d + 1 AND a.n = b.n", "SELECT count(*), sum(a.i + b.i) FROM {} AS a JOIN {} AS b ON a.u >= b.u AND a.u < b.d + INTERVAL '1 day'", "SELECT count(*), sum(a.i + b.i) FROM {} AS a JOIN {} AS b ON a.d + a.n = b.d", "SELECT count(*), sum(a.i + b.i) FROM {} AS a JOIN {} AS b ON a.d + a.n = b.t::DATE + b.n AND a.n = b.n",
        "SELECT sum(date_diff('day', DATE '2020-01-01', d)), avg(date_diff('day', d, e)), n FROM {} GROUP BY n", "SELECT a.i, b.d FROM {} AS a ASOF JOIN (SELECT DISTINCT d FROM {} WHERE d IS NOT NULL) AS b ON a.e >= b.d", "SELECT a.i, b.d FROM {} AS a ASOF JOIN (SELECT DISTINCT d FROM {} WHERE d IS NOT NULL) AS b ON a.d <= b.d WHERE a.d IS NOT NULL",
        "SELECT i, d FROM {} WHERE d = (SELECT max(d) FROM {})", "SELECT i, (SELECT max(b.d) FROM {} AS b WHERE b.n = a.n) + 1 FROM {} AS a", "SELECT i FROM {} WHERE d IN (SELECT t::DATE FROM {})", "SELECT d FROM {} UNION SELECT t::DATE FROM {}", "SELECT d FROM {} EXCEPT SELECT 'infinity'::DATE", "SELECT d::TIMESTAMP FROM {} UNION ALL SELECT t FROM {}",
        "SELECT unnest([d, e]) + 1 FROM {}", "SELECT i, list_transform([d, e], lambda x: x + 1), list_contains([d, e], 'infinity') FROM {}", "SELECT n, list(d ORDER BY i), string_agg(d::VARCHAR, ',' ORDER BY i) FROM {} GROUP BY n",
        "WITH a AS (SELECT i, d + 1 AS next, extract(year FROM d) AS y FROM {}) SELECT count(*), count(y), max(next), min(next) FROM a WHERE next > '2020-06-01' OR y IS NULL",
    ].map(String::from));

    let directory = Directory::new("infinite-dates");
    let sources = sources(&directory);
    let expected = expected(TABLE, &queries.iter().map(|query| query.replace("{}", "t")).collect::<Vec<_>>());
    let engine = engine();
    for (name, source) in &sources {
        for (query, expected) in queries.iter().zip(&expected) {
            let ours = query.replace("{} AS", &format!("(SELECT * FROM {source}) AS")).replace("{}", &format!("(SELECT * FROM {source}) AS t"));
            check_any_order(&format!("{name}: {query}"), &engine.query(&ours).unwrap_or_else(|error| panic!("{name}: {query}: {error}")), expected);
        }
    }
    // Everything is stored first, and then the largest and smallest values are known.
    for (query, expected) in queries.iter().zip(&expected) {
        let ours = format!("CREATE TEMP TABLE t AS SELECT * FROM {}; {}", sources[1].1, query.replace("{}", "t"));
        check_any_order(&format!("stored: {query}"), &engine.query(&ours).unwrap_or_else(|error| panic!("stored: {query}: {error}")), expected);
    }
}

fn values(engine: &Engine, sql: &str) -> Result<String, String> {
    let result = engine.query(sql).map_err(|error| error.to_string())?;
    Ok(result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join("\n"))
}

/// Constants are known while planning, and here, the engines don't all agree.
#[test]
fn constants() {
    let engine = Engine::new(Options { time_zone: Zone::named("Europe/Warsaw").unwrap(), ..options() });
    for (exprs, expected) in [
        ("'infinity'::DATE, '-infinity'::DATE, ' Infinity '::TIMESTAMP, '-INFINITY'::TIMESTAMPTZ, '+infinity'::DATE, 'infinity'::TIMESTAMP_NS, DATE 'infinity', TIMESTAMP '-infinity'", "infinity|-infinity|infinity|-infinity|infinity|infinity|infinity|-infinity"),
        ("DATE 'infinity' + 1, DATE '-infinity' - 5, DATE 'infinity' + INTERVAL '1 month', TIMESTAMP '-infinity' + INTERVAL '1 month 3 hours', TIMESTAMPTZ 'infinity' - INTERVAL '1 day', DATE 'infinity' + INTERVAL '300000 years'", "infinity|-infinity|infinity|-infinity|infinity|infinity"),
        ("DATE 'infinity'::TIMESTAMP, TIMESTAMP '-infinity'::DATE, TIMESTAMPTZ 'infinity'::DATE, DATE 'infinity'::TIMESTAMPTZ, TIMESTAMP 'infinity' AT TIME ZONE 'Asia/Tokyo', TIMESTAMPTZ 'infinity' AT TIME ZONE 'Asia/Tokyo'", "infinity|-infinity|infinity|infinity|infinity|infinity"),
        ("DATE 'infinity' = TIMESTAMP 'infinity', DATE '2024-01-01' < TIMESTAMP 'infinity', TIMESTAMPTZ '-infinity' < '2024-01-01', DATE 'infinity' > '-infinity', DATE 'infinity' IN ('infinity')", "true|true|true|true|true"),
        ("isfinite(DATE 'infinity'), isfinite(DATE '2024-01-01'), isinf(TIMESTAMP '-infinity'), isfinite(1.5::DOUBLE), isinf('-inf'::DOUBLE), isfinite(NULL::DATE)", "false|true|true|true|true|NULL"),
        // PostgreSQL returns `Infinity` for a few of these, which isn't a whole number.
        ("extract(year FROM DATE 'infinity'), extract(epoch FROM TIMESTAMP 'infinity'), extract(month FROM TIMESTAMPTZ '-infinity'), date_diff('day', DATE '2024-01-01', DATE 'infinity'), TIMESTAMP 'infinity'::TIME, dayname(DATE 'infinity')", "NULL|NULL|NULL|NULL|NULL|NULL"),
        // PostgreSQL has infinite intervals. In DuckDB, the first one is a number that means nothing, and the second one an error.
        ("DATE 'infinity' - DATE '2024-01-01', TIMESTAMP 'infinity' - TIMESTAMP '2024-01-01', age(TIMESTAMP 'infinity', TIMESTAMP '2024-01-01')", "NULL|NULL|NULL"),
        ("to_char(DATE 'infinity', 'YYYY-MM-DD'), strftime(TIMESTAMP 'infinity', '%Y'), last_day(DATE 'infinity')", "NULL|NULL|infinity"),
        ("median(d), max(d), min(d) FROM (VALUES (DATE 'infinity'), (DATE 'infinity'), (DATE '2024-01-01')) AS t(d)", "infinity|infinity|2024-01-01"),
        ("median(d) FROM (VALUES (DATE 'infinity'), (DATE '2024-01-01')) AS t(d)", "NULL"),
        ("d + 1, d::VARCHAR, d < 'infinity' FROM (VALUES (DATE 'infinity'), (DATE '2024-01-01')) AS t(d) ORDER BY d", "2024-01-02|2024-01-01|true\ninfinity|infinity|false"),
        ("(SELECT max(d) FROM (VALUES (DATE 'infinity'), (DATE '2024-01-01')) AS t(d)) + INTERVAL '1 month'", "infinity"),
        ("'epoch'::DATE, 'epoch'::TIMESTAMP, 'epoch'::TIMESTAMPTZ", "1970-01-01|1970-01-01 00:00:00|1970-01-01 01:00:00+01"),
        ("extract(year FROM DATE 'infinity') IS NULL, DATE 'infinity' + 1 IS NULL, DATE 'infinity' + NULL::INTEGER, TIMESTAMP 'infinity' - NULL::INTERVAL", "true|false|NULL|NULL"),
        ("'infinity'::DOUBLE, TRY_CAST('infinite' AS DATE), TRY_CAST('infinity' AS INTEGER)", "inf|NULL|NULL"),
    ] {
        assert_eq!(values(&engine, &format!("SELECT {exprs}")).as_deref(), Ok(expected), "{exprs}");
    }
    for (sql, error) in [
        ("SELECT * FROM generate_series(DATE '2024-01-01', DATE 'infinity', INTERVAL '1 day')", "infinity"), ("SELECT * FROM generate_series(TIMESTAMPTZ '-infinity', TIMESTAMPTZ '2024-01-01', INTERVAL '1 month') LIMIT 1", "infinity"),
        ("SELECT count(x) FROM (VALUES (DATE 'infinity'), (DATE '2024-01-03')) AS t(e), generate_series(DATE '2024-01-01', e, INTERVAL '1 day') AS s(x)", "infinity"), ("SELECT generate_series(e, DATE '2024-01-01', INTERVAL '1 day') FROM (VALUES (DATE '-infinity')) AS t(e)", ""),
        ("SELECT count(x) FROM (VALUES (DATE 'infinity'), (DATE '2024-01-03')) AS t(e), generate_series(DATE '2024-01-01', e, INTERVAL '1 month') AS s(x)", "infinity"), ("SELECT '5881580-07-11'::DATE", "cannot convert"), ("SELECT DATE '5881580-07-10' + 1", "out of range"), ("SELECT TIMESTAMP '294247-01-10 04:00:54.775806' + INTERVAL '1 microsecond'", "out of range"),
    ] {
        let result = values(&engine, sql).unwrap_err();
        assert!(result.contains(error), "{sql}: {result}");
    }
}

/// A column in a CSV or JSON file can have them next to usual dates. On their own, they could also be numbers.
#[test]
fn in_files() {
    let directory = Directory::new("infinite-dates-in-files");
    let write = |name: &str, content: &str| {
        let path = directory.0.join(name).display().to_string();
        std::fs::write(&path, content).unwrap();
        path
    };
    let engine = engine();
    let csv = write("a.csv", "a,b,c,d\n2024-01-01,infinity,2024-01-01 10:00:00,infinity\ninfinity,1.5,-infinity,x\n-Infinity,-infinity,2024-01-02 11:00:00,1\n");
    assert_eq!(values(&engine, &format!("SELECT typeof(a), typeof(b), typeof(c), typeof(d), a + 1, b, c, d FROM '{csv}'")).unwrap(), "DATE|DOUBLE|TIMESTAMP|VARCHAR|2024-01-02|inf|2024-01-01 10:00:00|infinity\nDATE|DOUBLE|TIMESTAMP|VARCHAR|infinity|1.5|-infinity|x\nDATE|DOUBLE|TIMESTAMP|VARCHAR|-infinity|-inf|2024-01-02 11:00:00|1");
    let json = write("a.json", "{\"a\":\"2024-01-01\",\"b\":\"infinity\",\"t\":\"2024-01-01 10:00:00\"}\n{\"a\":\"infinity\",\"b\":\"-infinity\",\"t\":\"infinity\"}\n");
    assert_eq!(values(&engine, &format!("SELECT typeof(a), typeof(b), typeof(t), a, b, t FROM '{json}'")).unwrap(), "DATE|VARCHAR|TIMESTAMP|2024-01-01|infinity|2024-01-01 10:00:00\nDATE|VARCHAR|TIMESTAMP|infinity|-infinity|infinity");
    // After the sample
    let late = write("late.csv", &format!("d\n{}infinity\n", "2024-01-01\n".repeat(3000)));
    assert_eq!(values(&engine, &format!("SELECT max(d + 1), count(extract(year FROM d)) FROM '{late}'")).unwrap(), "infinity|3000");

    // What we write can be read again, also by DuckDB.
    let rows = "(VALUES (1, DATE 'infinity', TIMESTAMP '-infinity', TIMESTAMPTZ 'infinity'), (2, DATE '2024-01-01', TIMESTAMP '2024-01-01 10:00:00', NULL), (3, NULL, 'infinity', '-infinity')) AS v(i, d, t, z)";
    for format in ["parquet", "csv", "json"] {
        let path = directory.0.join(format!("ours.{format}")).display().to_string();
        engine.query(&format!("COPY (SELECT * FROM {rows}) TO '{path}'")).unwrap();
        let query = "SELECT i, d, t, z, d + 1, isfinite(t) FROM ".to_string();
        // Next to only one usual date, all other columns could also be about numbers.
        let columns = "columns = {'i': 'INTEGER', 'd': 'DATE', 't': 'TIMESTAMP', 'z': 'TIMESTAMPTZ'}";
        let read = if format == "parquet" { format!("{query}'{path}'") } else { format!("{query}read_{format}('{path}', {columns})") };
        let expected = &expected("SET TimeZone = 'UTC';", &[read.clone()])[0];
        assert_eq!(expected.len(), 3);
        check_any_order(&format!("{format}: {query}"), &engine.query(&read).unwrap(), expected);
        check_any_order(&format!("{format}: {query}"), &engine.query(&format!("{query}{rows}")).unwrap(), expected);
    }
}

/// If a column has none of them, nothing looks for them. So that doesn't take any time.
#[test]
fn only_checked_where_possible() {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("d".into(), MemoryColumn::typed(Type::Date, &[19_000, 19_500, 20_000])), ("t".into(), MemoryColumn::typed(Type::Timestamp, &[1_700_000_000_000_000; 3]))]));
    assert_eq!(values(&engine, "SELECT max(d + 1), max(date_trunc('month', t) + INTERVAL '1 month'), max(extract(year FROM d)), max(d - t::DATE) FROM t").unwrap(), "2024-10-05|2023-12-01 00:00:00|2024|325");
    engine.add("u", MemoryTable::new(vec![("d".into(), MemoryColumn::typed(Type::Date, &[19_000, i32::MAX as i64, -(i32::MAX as i64)]))]));
    assert_eq!(values(&engine, "SELECT max(d + 1), min(d + 1), max(extract(year FROM d)), count(extract(year FROM d)) FROM u").unwrap(), "infinity|-infinity|2022|1");
}
