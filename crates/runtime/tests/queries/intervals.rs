//! Intervals of all kinds: as they come out of a calculation, and stored with all of their parts. Compared with DuckDB, apart from sums, which it doesn't have.

use crate::common::*;
use runtime::{Engine, MemoryColumn, MemoryTable, Options, Type, Value, Zone};

const DAY: i64 = compiler::DAY;
const HOUR: i64 = DAY / 24;

/// Parts of two intervals, two timestamps, and small numbers. Many of the parts are 0, and many intervals have the same length, but look different.
fn columns(rows: usize, seed: u64) -> Vec<TestColumn> {
    let mut random = Random(seed);
    let some = |random: &mut Random, from: &[i64]| (random.below(15) > 0).then(|| *random.pick(from));
    let mut all: Vec<Vec<Option<i64>>> = vec![vec![]; 9];
    for _ in 0..rows {
        for start in [0, 3] {
            // With a zero at the end, no tenth of it is in the middle of two microseconds. Where that's rounded to depends on the compiler of the other engine.
            let any = random.below(3 * DAY as usize / 10) as i64 * 10 - DAY;
            let micros = [0, 0, HOUR, 24 * HOUR, 26 * HOUR, 48 * HOUR, -24 * HOUR, -HOUR, 1, any];
            let parts = [some(&mut random, &[0, 0, 0, 1, 2, 12, 14, -1, -13]), some(&mut random, &[0, 0, 1, 2, 30, 31, -1, -30, 400]), some(&mut random, &micros)];
            parts.into_iter().enumerate().for_each(|(number, part)| all[start + number].push(part));
        }
        let moment = 1_700_000_000_000_000 + random.below(100) as i64 * DAY / 4;
        let later = moment + [0, DAY, -DAY, 26 * HOUR, -HOUR, 100 * DAY + 1][random.below(6)];
        all[6].push(some(&mut random, &[moment]));
        all[7].push(some(&mut random, &[later]));
        all[8].push(some(&mut random, &[-2, -1, 0, 1, 2, 3, 7]));
    }
    let names = ["m1", "d1", "u1", "m2", "d2", "u2", "t", "u", "n"];
    let ty = |name: &str| match name {
        "t" | "u" => Type::Timestamp,
        "u1" | "u2" => Type::Int64,
        _ => Type::Int32,
    };
    names.iter().zip(all).map(|(name, values)| TestColumn::new(*name, ty(name), values, true)).collect()
}

/// `i` and `j` have all of their parts, `days` is a difference, and `time` is only time.
const INTERVALS: &str = "SELECT *, to_months(m1) + to_days(d1) + to_microseconds(u1) AS i, to_months(m2) + to_days(d2) + to_microseconds(u2) AS j, t - u AS days, n * INTERVAL '13 hours' AS time FROM t";

/// Each query runs twice, and the second time with intervals that are stored, because two sides of a join use them.
fn check_queries(queries: &[String], ours_instead: &[(&str, &str)], seed: u64, zone: &str) {
    for rows in [2000, 9] {
        let columns = columns(rows, seed);
        let directory = Directory::new(&format!("intervals-{seed}-{rows}"));
        let setup = format!("SET TimeZone = '{zone}';\n{}", create_table(&columns, &directory.0));
        let stored = format!("SELECT s.* FROM (SELECT *, row_number() OVER (ORDER BY t, u, n, m1, d1, u1, m2, d2, u2) AS row FROM ({INTERVALS}) AS x) AS s");
        let all: Vec<String> = [INTERVALS, &stored].iter().flat_map(|of| queries.iter().map(move |query| query.replace("{}", &format!("({of}) AS s")))).collect();
        let mut engine = Engine::new(Options { time_zone: Zone::named(zone).unwrap(), ..options() });
        engine.add("t", crate::memory::table(&columns));
        for (query, expected) in all.iter().zip(expected(&setup, &all)) {
            let ours = ours_instead.iter().fold(query.clone(), |query, (theirs, ours)| query.replace(theirs, ours));
            check_any_order(&ours, &engine.query(&ours).unwrap_or_else(|error| panic!("{ours}: {error}")), &expected);
        }
    }
}

#[test]
fn calculations() {
    let mut exprs: Vec<String> = [
        "i", "days", "time", "-i", "-days", "-time", "i + j", "i - j", "i + days", "days - time", "days + days", "time + time", "i + INTERVAL '1 month'", "days + INTERVAL '1 day'", "time - INTERVAL '26 hours'", "INTERVAL '1 day' - time",
        "n * INTERVAL '1 day' - n * INTERVAL '1 hour'", "n * INTERVAL '1 day'", "n * INTERVAL '1 month 2 days'", "i * 2", "n * i", "days * n", "time * 3", "i * 1.5", "i / 2", "i / 7", "i * 0.1", "days / 2", "days * 1.5", "days / 0.5", "round_even(epoch_us(days) / nullif(n, 0), 0)::BIGINT", "time / 3", "days * 2 + INTERVAL '1 hour'", "t + (days - INTERVAL '2 days')", "t + 2 * days", "days + INTERVAL '1 hour' > INTERVAL '1 day'", "days * 2 - i", "epoch(days * 2 + time)", "epoch_us(i)", "epoch_us(i + days)", "epoch_ns(days - time)", "i / 2.5", "days / nullif(n, 0)::DOUBLE + time",
        "coalesce(i, days)", "coalesce(days, INTERVAL '0 days')", "coalesce(time, INTERVAL '1 day')", "CASE WHEN n > 0 THEN i WHEN n < 0 THEN time ELSE days END", "CASE WHEN n > 0 THEN days ELSE INTERVAL '26 hours' END", "nullif(i, j)", "nullif(time, INTERVAL '0 days')",
        "age(t, u)", "age(u, t) + time", "i || ' and ' || days", "i::VARCHAR", "days::VARCHAR", "time::VARCHAR", "[i, j]", "[days, time]", "[i, INTERVAL '1 day']::VARCHAR", "to_hours(n) + to_minutes(n)", "t + i", "t - i", "t::DATE + i", "t + days", "t + time", "t - time", "t::DATE + time",
        "t + (u - t)", "t::TIME + i", "t::TIME - time", "i < j", "i = j", "i <> days", "i >= time", "days > time", "i > INTERVAL '1 month'", "i <= INTERVAL '30 days'", "days = INTERVAL '24 hours'", "time < INTERVAL '1 day'", "i BETWEEN days AND j", "i IN (INTERVAL '24 hours', INTERVAL '1 month')",
        "i IS NOT DISTINCT FROM j", "days IN (time, j)", "INTERVAL '30 days' = INTERVAL '1 month'",
    ].map(String::from).into();
    for part in ["century", "decade", "year", "quarter", "month", "day", "hour", "minute", "second", "millisecond", "microsecond", "epoch"] {
        exprs.extend(["i", "days", "time", "(i - days)"].map(|of| format!("extract({part} FROM {of})")));
    }
    for part in ["year", "quarter", "month", "day", "hour", "minute", "second"] {
        exprs.extend(["i", "days", "time"].map(|of| format!("date_trunc('{part}', {of})")));
    }
    let queries: Vec<String> = exprs.iter().map(|expr| format!("SELECT m1, d1, u1, m2, d2, u2, t, u, n, {expr} FROM {{}}")).collect();
    // The others round twice, so theirs can be a microsecond away from that.
    check_queries(&queries, &[("round_even(epoch_us(days) / nullif(n, 0), 0)::BIGINT", "epoch_us(days / nullif(n, 0))")], 1, "UTC");
}

/// With a time zone, months and days are local ones, also if they come from a column. Next to negative months, DuckDB adds the time before the days, and PostgreSQL afterwards, as we do.
#[test]
fn next_to_moments() {
    let exprs = ["t::TIMESTAMPTZ + i", "t::TIMESTAMPTZ - days", "t::TIMESTAMPTZ + time", "t::TIMESTAMPTZ + n * INTERVAL '1 day'", "t::TIMESTAMPTZ + n * INTERVAL '1 month'", "t::TIMESTAMPTZ + (u::TIMESTAMPTZ - t::TIMESTAMPTZ) = u::TIMESTAMPTZ"];
    let queries: Vec<String> = exprs.iter().map(|expr| format!("SELECT m1, d1, u1, t, u, n, {expr} FROM {{}} WHERE (least(m1, d1, u1) >= 0 OR (m1 = 0 AND (d1 = 0 OR u1 = 0))) IS NOT FALSE")).collect();
    check_queries(&queries, &[], 2, "Asia/Kolkata");
}

/// What goes by the length. Where any of several equal intervals can come out, only the length is compared.
#[test]
fn keys() {
    let length = |of: &str| format!("({of} = INTERVAL '0 days')::INTEGER + (DATE '2000-01-01' + {of} IS NULL)::INTEGER");
    let queries: Vec<String> = [
        "SELECT count(*), count(DISTINCT i), count(DISTINCT days), count(DISTINCT time), count(DISTINCT i + days) FROM {}".to_string(),
        "SELECT count(*), min(m1 IS NULL) FROM {} GROUP BY i".into(), "SELECT count(*), sum(n) FROM {} GROUP BY i, days".into(), "SELECT time, count(*), max(n) FROM {} GROUP BY time".into(), "SELECT days, count(*) FROM {} GROUP BY days ORDER BY days".into(),
        "SELECT i > INTERVAL '1 day', count(*) FROM {} GROUP BY ALL".into(), "SELECT count(*) FROM (SELECT DISTINCT i FROM {}) AS d".into(), "SELECT count(*), count(i) FROM (SELECT DISTINCT i, time FROM {}) AS d".into(), "SELECT DISTINCT days, time FROM {}".into(),
        "SELECT max(i) = min(i), max(days), min(days), max(time), min(time), max(i) > INTERVAL '1 year', min(i) < INTERVAL '0 days' FROM {}".into(), format!("SELECT n, {}, count(*) FROM {{}} GROUP BY n", length("max(i)")),
        "SELECT n, avg(time), count(i) FROM {} GROUP BY n".into(), "SELECT median(days), quantile_disc(time, 0.3) FROM {}".into(),
        "SELECT arg_max(t, i + to_microseconds(d1)) FROM {} WHERE m1 = 14 AND u1 = 1".into(),
        "SELECT i, row_number() OVER (ORDER BY i, m1, d1, u1, t, u, n, m2, d2, u2) FROM {}".into(), "SELECT count(*) OVER (PARTITION BY i), sum(n) OVER (PARTITION BY days ORDER BY i, m2, d2, u2, t, u, n, m1, d1, u1 ROWS 3 PRECEDING), i FROM {}".into(),
        "SELECT i, lag(i) OVER (PARTITION BY n ORDER BY t, u, m1, d1, u1, m2, d2, u2), rank() OVER (ORDER BY i DESC), first_value(j) OVER (PARTITION BY n ORDER BY t, u, m1, d1, u1, m2, d2, u2) FROM {}".into(),
        "SELECT count(*), sum(a.n) FROM {} JOIN (SELECT DISTINCT to_days(d1) AS k, n FROM t) AS a ON s.i = a.k".into(), "SELECT count(*) FROM {} WHERE i IN (SELECT to_hours(24 * d1) FROM t)".into(), "SELECT count(*) FROM {} WHERE i NOT IN (SELECT INTERVAL '1 month' WHERE true)".into(),
        "SELECT count(*) FROM {} WHERE EXISTS (SELECT * FROM t AS b WHERE to_months(b.m2) = s.days + s.time)".into(), "SELECT count(*), count(a.k) FROM {} LEFT JOIN (SELECT DISTINCT to_months(m1) + to_microseconds(u1) AS k FROM t) AS a ON s.i > a.k AND s.n = 7".into(),
        "SELECT count(*) FROM (SELECT i FROM {} UNION SELECT to_days(d1) FROM t) AS x".into(), "SELECT count(*), count(i) FROM (SELECT i FROM {} UNION ALL SELECT time FROM (SELECT n * INTERVAL '1 hour' AS time FROM t) AS y) AS x WHERE i > INTERVAL '2 days'".into(),
        "SELECT count(*) FROM (SELECT i FROM {} INTERSECT SELECT to_days(d1) FROM t) AS x".into(), "SELECT count(*) FROM (SELECT i FROM {} EXCEPT SELECT to_hours(24 * d1) FROM t) AS x".into(), "SELECT count(*) FROM (SELECT i FROM {} EXCEPT ALL SELECT to_hours(24 * d1) FROM t) AS x".into(),
        "SELECT n, list(i ORDER BY t, u, m1, d1, u1, m2, d2, u2) FROM {} GROUP BY n".into(), "SELECT n, string_agg(i::VARCHAR, ', ' ORDER BY t, u, m1, d1, u1, m2, d2, u2) FROM {} GROUP BY n".into(), "SELECT x, count(*) FROM (SELECT unnest([days, INTERVAL '1 day']) AS x FROM {}) AS y GROUP BY x".into(),
        "SELECT *  EXCLUDE (row) FROM (SELECT *, 1 AS row FROM {}) AS x ORDER BY i DESC, m1, d1, u1, t, u, n, m2, d2, u2 LIMIT 50".replace("SELECT *, 1 AS row", "SELECT m1, d1, u1, m2, d2, u2, t, u, n, i, 1 AS row"),
        "SELECT m1, (SELECT max(to_months(b.m1) + to_days(b.d1)) FROM t AS b WHERE b.n = s.n AND b.m1 = 1) FROM {}".into(),
        "SELECT n, i FROM {} WHERE i = (SELECT to_months(1))".into(),
        "SELECT DISTINCT ON (i) i = i, t, u, n, m2, d2, u2 FROM {} ORDER BY i, t, u, n, m2, d2, u2".into(), "SELECT n, t, i, count(*) OVER (ORDER BY i RANGE BETWEEN INTERVAL '1 day 2 hours' PRECEDING AND INTERVAL '3 hours' FOLLOWING), count(*) OVER (ORDER BY days DESC RANGE INTERVAL '1 month' PRECEDING) FROM {}".into(),
        "SELECT count(*) FROM {} WHERE list_contains([days, u - t], INTERVAL '24 hours')".into(), "SELECT count(*) FROM {} WHERE i = ANY([INTERVAL '24 hours', INTERVAL '30 days'])".into(), "SELECT count(*) FROM {} WHERE '1 day' = i OR days > '1 day' OR time IN ('13:00:00', INTERVAL '26 hours')".into(),
    ].into();
    check_queries(&queries, &[], 3, "UTC");
}

/// `DESCRIBE` doesn't say what kind they are, and `EXPLAIN` shows them as they're printed.
#[test]
fn described() {
    let engine = engine();
    let rows = |sql: &str| engine.query(sql).unwrap().rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect::<Vec<_>>().join(": ")).collect::<Vec<_>>();
    assert_eq!(rows("DESCRIBE SELECT INTERVAL '1 month' AS a, INTERVAL '26 hours' AS b, [INTERVAL '1 day'] AS c"), ["a: INTERVAL", "b: INTERVAL", "c: INTERVAL[]"]);
    let plan = rows("EXPLAIN SELECT max(x), count(*) FILTER (WHERE x > INTERVAL '2 days') FROM (SELECT CASE WHEN n > 1 THEN INTERVAL '1 month 2 days' ELSE n * INTERVAL '1 day' END AS x FROM generate_series(1, 5) AS t(n)) AS t").join("\n");
    assert!(plan.contains("THEN '1 month 2 days' ELSE"), "{plan}");
}

/// By their length. DuckDB 2.0.1 goes by the months first, then by the days and then by the time, so its `greatest` of 26 hours and 1 day is 1 day.
#[test]
fn greatest_and_least() {
    let result = engine().query("SELECT greatest(x, INTERVAL '1 day'), least(x, INTERVAL '1 day'), greatest(x, x * 2, INTERVAL '5 hours') FROM (VALUES (INTERVAL '26 hours'), (INTERVAL '1 month'), (INTERVAL '2 hours')) AS t(x)").unwrap();
    let rows: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect()).collect();
    assert_eq!(rows, [["26:00:00", "1 day", "52:00:00"], ["1 month", "1 day", "2 months"], ["1 day", "02:00:00", "05:00:00"]]);
}

/// Each part has its own sum, unless they are only one number.
#[test]
fn sums() {
    let columns = columns(2000, 4);
    let mut engine = engine();
    engine.add("t", crate::memory::table(&columns));
    let value = |sql: &str| {
        let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join("|")).collect::<Vec<_>>()
    };
    let of_parts = "SELECT to_months(sum(m1)::INTEGER) + to_days(sum(d1)::INTEGER) + to_microseconds(sum(u1)) FROM t WHERE m1 IS NOT NULL AND d1 IS NOT NULL AND u1 IS NOT NULL";
    for (by, group) in [("", ""), ("n, ", " GROUP BY n ORDER BY n")] {
        let expected = value(&(of_parts.replace("SELECT ", &format!("SELECT {by}")) + group));
        assert_eq!(value(&format!("SELECT {by}sum(i) FROM ({INTERVALS}) AS s WHERE i IS NOT NULL{group}")), expected);
        // Without months and days, it's only time, and a difference is only one number.
        assert_eq!(value(&format!("SELECT {by}sum(n * INTERVAL '13 hours') FROM t{group}")), value(&format!("SELECT {by}sum(n) * INTERVAL '13 hours' FROM t{group}")));
        assert_eq!(value(&format!("SELECT {by}sum(t - u) = to_microseconds(sum(epoch_us(t) - epoch_us(u))) FROM t{group}")).iter().filter(|row| row.contains("false")).count(), 0);
    }
    // What's left of the months becomes days, and what's left of the days becomes time.
    let simple = |parts: [i128; 3], count: i128| {
        let [months, days, micros] = parts;
        let of_months = months % count * 30;
        let left = of_months % count + days % count;
        let exact = (left % count * DAY as i128 + micros) as f64 / count as f64;
        Value::Interval([months / count, of_months / count + days / count + left / count, exact.round_ties_even() as i128].map(|part| part as i64)).to_string()
    };
    let [months, days, micros, n] = ["m1", "d1", "u1", "n"].map(|name| &columns.iter().find(|column| column.name == name).unwrap().values);
    for number in [None, Some(-2), Some(0), Some(7)] {
        let rows = (0..n.len()).filter(|row| n[*row] == number).filter_map(|row| Some([months[row]?, days[row]?, micros[row]?]));
        let (sums, count) = rows.fold(([0; 3], 0), |(sums, count), row| (std::array::from_fn(|part| sums[part] + row[part] as i128), count + 1));
        let filter = number.map_or("n IS NULL".into(), |number| format!("n = {number}"));
        assert_eq!(value(&format!("SELECT avg(i) FROM ({INTERVALS}) AS s WHERE {filter}")), [simple(sums, count)]);
    }
    // As in DuckDB, apart from the last microsecond.
    for (values, expected) in [
        (["1 month", "-10 days"], "3 days -03:25:42.857143"), (["1 month", "1 microsecond"], "4 days 06:51:25.714286"), (["6 days", "40 hours"], "26:17:08.571429"), (["15 months", "0 days"], "2 months 4 days 06:51:25.714286"),
    ] {
        let values: Vec<String> = values.iter().chain(&["0 days"; 5]).map(|value| format!("(INTERVAL '{value}')")).collect();
        assert_eq!(value(&format!("SELECT avg(x) FROM (VALUES {}) AS t(x)", values.join(", "))), [expected]);
    }
    assert_eq!(value("SELECT sum(x) FROM (VALUES (INTERVAL '20 hours'), (INTERVAL '10 hours'), (INTERVAL '1 day')) AS t(x)"), ["1 day 30:00:00"]);
    assert_eq!(value("SELECT sum(x), avg(x) FROM (VALUES (INTERVAL '20 hours'), (INTERVAL '10 hours')) AS t(x)"), ["30:00:00|15:00:00"]);
    assert_eq!(value("SELECT sum(x), avg(x) FROM (SELECT INTERVAL '1 month' AS x WHERE false) AS t"), ["NULL|NULL"]);
    // What PostgreSQL returns.
    let rows = "(VALUES (1, INTERVAL '20 hours'), (2, INTERVAL '1 day'), (3, INTERVAL '1 month'), (4, NULL)) AS t(n, x)";
    assert_eq!(
        value(&format!("SELECT sum(x) OVER (ORDER BY n ROWS 1 PRECEDING), avg(x) OVER (ORDER BY n), sum(x) OVER (ORDER BY n ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING), avg(x) OVER () FROM {rows} ORDER BY n")),
        ["20:00:00|20:00:00|1 month 1 day|10 days 14:40:00", "1 day 20:00:00|22:00:00|1 month|10 days 14:40:00", "1 month 1 day|10 days 14:40:00|NULL|10 days 14:40:00", "1 month|10 days 14:40:00|NULL|10 days 14:40:00"]
    );
}

/// In a recursion, a column of intervals can become any other one.
#[test]
fn in_a_recursion() {
    let queries = [
        "WITH RECURSIVE r AS (SELECT INTERVAL '1 hour' AS i, 1 AS n UNION ALL SELECT i + INTERVAL '10 hours', n + 1 FROM r WHERE n < 5) SELECT * FROM r",
        "WITH RECURSIVE r AS (SELECT INTERVAL '1 day' AS i, 1 AS n UNION ALL SELECT i + INTERVAL '10 hours', n + 1 FROM r WHERE i < INTERVAL '3 days') SELECT i, n FROM r",
        "WITH RECURSIVE r AS (SELECT TIMESTAMP '2024-01-01' - TIMESTAMP '2023-01-01' AS i, 1 AS n UNION ALL SELECT i + INTERVAL '1 month', n + 1 FROM r WHERE n < 5) SELECT i, n FROM r",
        "WITH RECURSIVE r AS (SELECT INTERVAL '1 month' AS i UNION ALL SELECT i * 2 FROM r WHERE i < INTERVAL '5 years') SELECT i FROM r",
        "WITH RECURSIVE r AS (SELECT INTERVAL '13 hours' AS i UNION SELECT i + INTERVAL '1 hour' FROM r WHERE i < INTERVAL '1 day') SELECT i FROM r",
    ].map(String::from);
    let engine = engine();
    for (query, expected) in queries.iter().zip(expected("", &queries)) {
        check_any_order(query, &engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}")), &expected);
    }
    // Those of the same length would have to be the same row.
    let error = engine.query("WITH RECURSIVE r AS (SELECT INTERVAL '1 month' AS i UNION SELECT i * 2 FROM r WHERE i < INTERVAL '5 years') SELECT i FROM r").unwrap_err();
    assert!(error.to_string().contains("`UNION ALL` works"), "{error}");
}

/// Whatever is printed can be read again, and so can other ways to write it. Texts that nothing needs can't fail.
#[test]
fn from_texts() {
    let exprs = [
        "i::VARCHAR::INTERVAL", "(j::VARCHAR)::INTERVAL + t", "days::VARCHAR::INTERVAL", "CAST(time::VARCHAR AS INTERVAL) * 2", "extract(day FROM i::VARCHAR::INTERVAL)",
        "i::VARCHAR::INTERVAL = i", "CASE WHEN n > 2 THEN n || ' days' ELSE n || ' hours' END::INTERVAL", "TRY_CAST(n || CASE WHEN n > 0 THEN ' month' ELSE ' things' END AS INTERVAL)",
        "CASE WHEN n > 0 THEN (n || CASE WHEN n > 0 THEN ' month' ELSE ' things' END)::INTERVAL END", "coalesce(TRY_CAST(n::VARCHAR || ' x' AS INTERVAL), i)",
    ];
    let mut queries: Vec<String> = exprs.iter().map(|expr| format!("SELECT {expr} FROM {{}}")).collect();
    queries.extend(["SELECT max(i::VARCHAR::INTERVAL), min((n || ' days')::INTERVAL) FROM {}", "SELECT n, count(*) FROM {} WHERE (n || ' days')::INTERVAL > INTERVAL '25 hours' GROUP BY n"].map(Into::into));
    check_queries(&queries, &[], 7, "UTC");

    let mut engine = engine();
    let texts = ["1 day", "", "1h30m", "2 weeks", "P1DT12H", "3 10:20:30", "1 day, 2:03:04", "1.5 months", "26:00:00", "-1 year 2 mons ago", "300000000 years", "1 month - 1 day", "- 2:30 + 1 day", "1 day -", "1 thing"];
    engine.add("t", MemoryTable::new(vec![("s".into(), MemoryColumn::text(&texts.map(|text| Some(text).filter(|text| !text.is_empty()))))]));
    let read = |sql: &str| engine.query(sql).map(|result| result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>());
    let expected = ["1 day", "NULL", "01:30:00", "14 days", "1 day 12:00:00", "3 days 10:20:30", "1 day 02:03:04", "1 month 15 days", "26:00:00", "10 months", "NULL", "1 month -1 day", "1 day -02:30:00", "NULL", "NULL"];
    assert_eq!(read("SELECT TRY_CAST(s AS INTERVAL) FROM t").unwrap(), expected);
    assert_eq!(read("SELECT count(*) FROM t WHERE s LIKE '% day' AND s::INTERVAL = INTERVAL '24 hours'").unwrap(), ["1"]);
    let error = read("SELECT s::INTERVAL FROM t WHERE s LIKE '1 t%'").unwrap_err().to_string();
    assert!(error.contains("cannot convert '1 thing' to INTERVAL"), "{error}");
    let error = read("SELECT count(*) FROM t WHERE coalesce(s, '')::INTERVAL > INTERVAL '1 day' AND s IS NULL").unwrap_err().to_string();
    assert!(error.contains("cannot convert an empty string"), "{error}");
}
