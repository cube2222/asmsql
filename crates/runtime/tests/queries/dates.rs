//! Functions of dates and timestamps, and intervals, compared with DuckDB.

use crate::{common::*, expressions::check_rows_and_batches, memory::table, random_files::InMemory};
use runtime::{BoxFuture, End, Engine, Error, MemoryColumn, MemoryTable, Storage, Type};
use std::{
    io,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

const DAY: i64 = compiler::DAY;
const HOUR: i64 = DAY / 24;
/// What a date is made of matters most around these.
const YEARS: [i64; 16] = [1, 4, 99, 100, 101, 400, 1000, 1582, 1899, 1900, 1969, 1970, 2000, 2023, 2024, 9998];

/// Any day from the year 1 to 9999, but mostly the first and last ones of months, and those around now.
fn date(random: &mut Random) -> i64 {
    let year = if random.below(2) == 0 { *random.pick(&YEARS) } else { 1990 + random.below(50) as i64 };
    let first = compiler::days(year, 1 + random.below(12) as i64, 1);
    match random.below(5) {
        0 => random.below(3_652_058) as i64 - 719_162,
        1 => first + random.below(31) as i64,
        _ => (first + random.below(4) as i64 - 2).max(-719_162),
    }
}

/// Half of them have a time that others have as well, or one next to it.
fn time(random: &mut Random) -> i64 {
    match random.below(4) {
        0 => 0,
        1 => random.below(24) as i64 * HOUR + random.below(3) as i64 - 1,
        2 => random.below(86_400) as i64 * 1_000_000,
        _ => random.below(DAY as usize) as i64,
    }
}

/// Two dates and two timestamps, which are often close to each other, and small numbers.
fn columns(rows: usize, seed: u64) -> Vec<TestColumn> {
    let mut random = Random(seed);
    let last = 2_932_896;
    let near = |date: i64, random: &mut Random| (date + *random.pick(&[0, 0, 1, -1, 28, 29, 30, 31, -31, 59, 60, 365, 366, -366, 1461, 40_000])).clamp(-719_162, last);
    let (mut a, mut b, mut t, mut u, mut n) = (vec![], vec![], vec![], vec![], vec![]);
    for _ in 0..rows {
        let (first, moment) = (date(&mut random), date(&mut random));
        let other = if random.below(3) == 0 { date(&mut random) } else { near(first, &mut random) };
        let (start, end) = (time(&mut random), if random.below(3) == 0 { None } else { Some(time(&mut random)) });
        // The same time on another day is where a month is over.
        let end = near(moment, &mut random) * DAY + end.unwrap_or(start);
        let of = |value: i64, random: &mut Random| (random.below(20) > 0).then_some(value);
        a.push(of(first, &mut random));
        b.push(of(other, &mut random));
        t.push(of((moment * DAY + start).max(-719_162 * DAY), &mut random));
        u.push(of(end.max(-719_162 * DAY), &mut random));
        n.push(of(random.below(49) as i64 - 24, &mut random));
    }
    let column = |name: &str, ty: Type, values: Vec<Option<i64>>| TestColumn::new(name, ty, values, true);
    vec![column("a", Type::Date, a), column("b", Type::Date, b), column("t", Type::Timestamp, t), column("u", Type::Timestamp, u), column("n", Type::Int32, n)]
}

/// Compares expressions over all rows, in several ways: as a column, as a group, and as a filter.
fn compare(expressions: &[(String, String)], seed: u64) {
    for rows in [3000, 7] {
        let columns = columns(rows, seed);
        let directory = Directory::new(&format!("dates-{seed}-{rows}-{}", expressions.len()));
        let setup = create_table(&columns, &directory.0);
        let queries: Vec<(String, String)> = expressions.iter().flat_map(|(ours, theirs)| {
            [
                format!("SELECT a, b, t, u, n, {} FROM t", "{}"),
                "SELECT {} AS k, count(*), min(t), max({}) FROM t GROUP BY k".into(),
                "SELECT count(*), min(a), max(u) FROM t WHERE ({}) IS NOT NULL AND ({}) >= (SELECT min({}) FROM t WHERE n = 3)".into(),
            ].map(|query: String| (query.replace("{}", ours), query.replace("{}", theirs)))
        }).collect();
        let (ours, theirs): (Vec<String>, Vec<String>) = queries.into_iter().unzip();
        let mut engine = engine();
        engine.add("t", table(&columns));
        for (query, expected) in ours.iter().zip(expected(&setup, &theirs)) {
            check_any_order(query, &engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}")), &expected);
        }
    }
}

fn same(expressions: impl IntoIterator<Item = String>) -> Vec<(String, String)> {
    expressions.into_iter().map(|expr| (expr.clone(), expr)).collect()
}

/// `date_diff` counts how often a part starts, and `date_sub` counts whole ones.
#[test]
fn differences() {
    let mut all = vec![];
    for (start, end) in [("a", "b"), ("t", "u"), ("a", "u"), ("t", "DATE '2024-02-29'"), ("TIMESTAMP '2000-01-31 12:00:00'", "t")] {
        for part in ["year", "quarter", "month", "week", "day", "decade", "isoyear", "hour", "minute", "second", "millisecond", "microsecond"] {
            all.push(format!("date_diff('{part}', {start}, {end})"));
        }
        for part in ["millennium", "century", "decade", "year", "quarter", "month", "week", "day", "hour", "minute", "second", "millisecond", "microsecond"] {
            all.push(format!("date_sub('{part}', {start}, {end})"));
        }
    }
    let mut all = same(all);
    // Its centuries start one year too early, unlike in `extract`.
    all.push(("date_diff('century', a, u)".into(), "extract(century FROM u) - extract(century FROM a)".into()));
    all.push(("date_diff('millennium', a, b)".into(), "extract(millennium FROM b) - extract(millennium FROM a)".into()));
    compare(&all, 1);
}

#[test]
fn parts_and_starts() {
    let mut all = vec![];
    for part in ["millennium", "century", "decade", "year", "isoyear", "quarter", "month", "week", "day", "dow", "isodow", "doy", "hour", "minute", "second", "millisecond", "microsecond", "epoch"] {
        all.extend(["a", "t"].map(|column| format!("extract({part} FROM {column})")));
    }
    for part in ["decade", "year", "quarter", "month", "week", "day", "hour", "minute", "second", "millisecond", "microsecond"] {
        all.extend(["a", "t"].map(|column| format!("date_trunc('{part}', {column})")));
    }
    all.extend(["last_day(a)", "last_day(t)", "dayname(a)", "monthname(t)", "epoch(t)", "epoch_us(a)", "epoch_ns(greatest(least(t, TIMESTAMP '2200-01-01'), TIMESTAMP '1700-01-01'))", "isoyear(a)", "century(t)", "millisecond(t)"].map(String::from));
    let mut all = same(all);
    // DuckDB takes the closest one.
    all.push(("epoch_ms(t)".into(), "(epoch_us(t) - (epoch_us(t) % 1000 + 1000) % 1000) // 1000".into()));
    // As in PostgreSQL, they start with 2001, which is also what `extract` says.
    for part in ["century", "millennium"] {
        let years = if part == "century" { 100 } else { 1000 };
        all.push((format!("date_trunc('{part}', t)"), format!("make_timestamp((extract({part} FROM t) - 1) * {years} + 1, 1, 1, 0, 0, 0)")));
    }
    compare(&all, 2);
}

#[test]
fn moving_dates() {
    let mut all = vec![];
    for interval in [
        "INTERVAL '1 month'", "INTERVAL '-13 months'", "INTERVAL (n) MONTH", "n * INTERVAL '1 month'", "INTERVAL '1 month' * n - INTERVAL '1 day'", "to_months(n)", "to_years(n)", "to_days(n)", "to_hours(n)", "INTERVAL '1 month 2 days 03:04:05' * n",
        "n * INTERVAL '1.5 hours'", "INTERVAL '1 year' / 5 + n * INTERVAL '1 day'", "INTERVAL '1 day' * 0.5", "INTERVAL (n) WEEK", "to_minutes(n) + to_seconds(n) + to_milliseconds(n) + to_microseconds(n)", "(t - u) / 10",
    ] {
        for start in ["a", "t"] {
            // Not beyond the years that DuckDB can read. A date stays one if nothing in the interval needs a time.
            let start = if start == "a" { "greatest(least(a, DATE '9900-01-01'), DATE '0100-01-01')" } else { "greatest(least(t, TIMESTAMP '9900-01-01'), TIMESTAMP '0100-01-01')" };
            all.extend(["+", "-"].map(|op| format!("({start} {op} {interval})::TIMESTAMP")));
        }
    }
    all.push("date_add(least(a, DATE '9900-01-01'), INTERVAL '2 months')::TIMESTAMP".into());
    compare(&same(all), 3);
}

#[test]
fn intervals() {
    let mut all: Vec<String> = [
        "t - u", "a - t", "u - b", "-(t - u)",
        "(t - u) + INTERVAL '1 hour'", "INTERVAL '1 hour' - (t - u)", "(t - u) * 2", "3 * (t - u)", "-(t - u) + (a - t)", "(t - u)::VARCHAR", "'it took ' || (t - u) || '!'",
        "t - u > INTERVAL '1 day'", "t - u BETWEEN INTERVAL '-1 month' AND INTERVAL '1 month'", "t - u = '1 day'", "INTERVAL '30 days' >= t - u", "t - u > n * INTERVAL '1 day'", "coalesce(t - u, INTERVAL '0 days')", "greatest(t - u, INTERVAL '1 day')",
        "CASE WHEN n > 0 THEN t - u END", "extract(epoch FROM t - u)", "epoch(t - u)", "date_trunc('hour', t - u)", "date_trunc('day', t - u)", "t - TIMESTAMP '2000-01-01' < INTERVAL '10 years'", "age(t, u) > INTERVAL '1 month'",
    ].map(String::from).to_vec();
    for part in ["day", "hour", "minute", "second", "millisecond", "microsecond"] {
        all.push(format!("extract({part} FROM t - u)"));
    }
    for part in ["century", "decade", "year", "month", "day", "hour", "minute", "second", "microsecond", "epoch"] {
        all.extend(["age(a, b)", "age(t, u)", "age(a, t)"].map(|age| format!("date_part('{part}', {age})")));
    }
    all.push("least(b, DATE '9000-01-01') + age(DATE '2024-03-15', DATE '2020-05-20')".into());
    all.push("extract(quarter FROM age(greatest(a, b), least(a, b)))".into());
    compare(&same(all), 4);
}

/// Aggregates, windows, joins and orders of intervals. DuckDB has no sum of them.
#[test]
fn intervals_like_numbers() {
    let columns = columns(5000, 5);
    let directory = Directory::new("intervals-like-numbers");
    let setup = create_table(&columns, &directory.0);
    // DuckDB would print these without days.
    let sum = |of: &str| format!("sum(epoch_us({of}))");
    let same = |sql: &str| (sql.to_string(), sql.to_string());
    let queries = [
        ("SELECT n, epoch_us(sum(t - u)), epoch_us(avg(t - u)), min(t - u), max(t - u), count(DISTINCT t - u), epoch_us(median(t - u)) FROM t WHERE abs(date_diff('day', t, u)) < 500 GROUP BY n".to_string(),
            format!("SELECT n, {}, round_even(avg(epoch_us(t - u)), 0)::BIGINT, min(t - u), max(t - u), count(DISTINCT t - u), floor(median(epoch_us(t - u)::DECIMAL(38, 1)))::BIGINT FROM t WHERE abs(date_diff('day', t, u)) < 500 GROUP BY n", sum("t - u"))),
        ("SELECT epoch_us(sum(t - u) FILTER (WHERE n > 20)) FROM t".into(), format!("SELECT {} FROM t WHERE n > 20", sum("t - u"))),
        same("SELECT t, u, t - lag(t) OVER (ORDER BY t, u, a, b, n) AS gap FROM t WHERE t IS NOT NULL"),
        same("SELECT n, max(gap) FROM (SELECT n, t - lag(t) OVER (PARTITION BY n ORDER BY t) AS gap FROM t WHERE t IS NOT NULL) GROUP BY n HAVING max(gap) > INTERVAL '1 day'"),
        same("SELECT DISTINCT t - u AS d FROM t WHERE t - u > INTERVAL '0 days' ORDER BY d DESC NULLS LAST LIMIT 20"),
        same("SELECT count(*) FROM (SELECT DISTINCT t - u AS d FROM t) AS x JOIN (SELECT a - b AS e FROM t WHERE n = 3) AS y ON x.d = to_days(e::INTEGER)"),
        same("SELECT count(*) FROM t AS x JOIN t AS y ON x.t BETWEEN y.u AND y.u + INTERVAL '3 days' WHERE x.n = 1 AND y.n = 2"),
        same("SELECT t - u FROM t WHERE n = 1 UNION SELECT INTERVAL '1 day'"),
    ];
    let (ours, theirs): (Vec<String>, Vec<String>) = queries.into_iter().unzip();
    let mut engine = engine();
    engine.add("t", table(&columns));
    for (query, expected) in ours.iter().zip(expected(&setup, &theirs)) {
        check_any_order(query, &engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}")), &expected);
    }
}

#[test]
fn formats() {
    let formats = [
        "%Y-%m-%d", "%Y-%m", "%d/%m/%y", "%Y-%m-%d %H:%M:%S.%f", "%-d. %B %Y, %-I:%M %p", "%a, %d %b %Y", "%A", "%G-W%V-%u", "%U %W %w %j %-j %-m %-H %-M %-S %-y", "%g %n", "%c", "%x %X", "%T", "%H%%", "%h", "%z%Z", "Q",
    ];
    let mut all: Vec<(String, String)> = same(formats.iter().flat_map(|format| ["a", "t"].map(|column| format!("strftime({column}, '{format}')"))));
    all.extend(same(["strftime('%m-%Y', t)", "strftime(a, '%Y') || '-' || n", "upper(strftime(t, '%b')) || strftime(t, '%d')", "strftime(t, '%Y') = '2024'", "strftime(date_trunc('week', t), '%m/%d')"].map(String::from)));
    all.extend([("%F", "%Y-%m-%d"), ("%D %R", "%m/%d/%y %H:%M")].map(|(ours, theirs)| (format!("strftime(t, '{ours}')"), format!("strftime(t, '{theirs}')"))));
    compare(&all, 6);
}

/// PostgreSQL's formats, next to the same ones in DuckDB.
#[test]
fn formats_as_in_postgres() {
    let formats = [
        ("YYYY-MM-DD", "%Y-%m-%d"), ("YYYY-MM-DD HH24:MI:SS", "%Y-%m-%d %H:%M:%S"), ("DD.MM.YY", "%d.%m.%y"), ("HH12:MI AM", "%I:%M %p"), ("FMDD. FMMonth YYYY", "%-d. %B %Y"), ("Dy, DD Mon YYYY", "%a, %d %b %Y"), ("yyyymmdd", "%Y%m%d"),
        ("IYYY-\"W\"IW-ID", "%G-W%V-%u"), ("DDD", "%j"), ("FMDDD FMHH24", "%-j %-H"), ("HH24:MI:SS.US", "%H:%M:%S.%f"), ("\"on\" FMDay", "on %A"), ("YYYY-MM-DD\"T\"HH24", "%Y-%m-%dT%H"), ("YYYY-MM-DDTHH24", "%Y-%m-%dT%H"), ("FF3 FF6", "%g %f"), ("[MM]", "[%m]"),
    ];
    let mut all: Vec<(String, String)> = formats.iter().flat_map(|(ours, theirs)| ["a", "t"].map(|column| (format!("to_char({column}, '{ours}')"), format!("strftime({column}, '{theirs}')")))).collect();
    all.extend([
        ("HH:MI:SS.MS pm", "lower(strftime(t, '%I:%M:%S.%g %p'))"), ("MONTH|month|Mon|MON", "rpad(upper(monthname(t)), 9, ' ') || '|' || rpad(lower(monthname(t)), 9, ' ') || strftime(t, '|%b|') || upper(strftime(t, '%b'))"), ("Day!", "rpad(dayname(t), 9, ' ') || '!'"),
        ("Q", "quarter(t)::VARCHAR"), ("CC", "printf('%02d', century(t))"), ("J", "(t::DATE - DATE '1970-01-01' + 2440588)::VARCHAR"), ("D", "(dayofweek(t) + 1)::VARCHAR"), ("WW W", "lpad(((dayofyear(t) + 6) // 7)::VARCHAR, 2, '0') || ' ' || (day(t) + 6) // 7"),
        ("YYY-Y-IY", "right(strftime(t, '%Y'), 3) || '-' || right(strftime(t, '%Y'), 1) || '-' || right(strftime(t, '%G'), 2)"), ("SSSSS", "(epoch_us(t - date_trunc('day', t)) // 1000000)::VARCHAR"), ("FF1 FF2", "left(strftime(t, '%f'), 1) || ' ' || left(strftime(t, '%f'), 2)"),
        ("FMDDth DDTH", "day(t) || CASE WHEN day(t) IN (1, 21, 31) THEN 'st' WHEN day(t) IN (2, 22) THEN 'nd' WHEN day(t) IN (3, 23) THEN 'rd' ELSE 'th' END || strftime(t, ' %d') || CASE WHEN day(t) IN (1, 21, 31) THEN 'ST' WHEN day(t) IN (2, 22) THEN 'ND' WHEN day(t) IN (3, 23) THEN 'RD' ELSE 'TH' END"),
        ("OF TZH:TZM", "CASE WHEN t IS NOT NULL THEN '+00 +00:00' END"), ("A.M.", "CASE WHEN hour(t) < 12 THEN 'A.M.' ELSE 'P.M.' END || right(t::VARCHAR, 0)"),
    ].map(|(ours, theirs)| (format!("to_char(t, '{ours}')"), theirs.to_string())));
    all.push(("to_char(t, '%d/%m')".into(), "strftime(t, '%d/%m')".into()));
    compare(&all, 8);
}

/// Texts in many formats, which are made from a column and read again. DuckDB reads the same texts.
#[test]
fn reading_formats() {
    let mut all = vec![];
    for format in [
        "%Y-%m-%d", "%Y-%m-%d %H:%M:%S", "%d.%m.%Y", "%-d.%-m.%Y", "%-m/%-d/%Y %-I:%M %p", "%d %b %Y", "%A, %d. %B %Y %H:%M", "%Y%m%d%H%M%S", "%Y%m%d", "%Y-%j", "%G-W%V-%u", "%Y-%m-%dT%H:%M:%S.%f", "%H:%M %d/%m/%Y", "%Y-%m", "%Y", "%x %X", "%c", "%Y-%m-%d %H:%M:%S.%g", "%b %-d %Y",
        "%Y %U %w", "%d of %B, %Y at %H o'clock",
    ] {
        let format = format.replace('\'', "''");
        all.extend(["a", "t"].map(|column| format!("strptime(strftime({column}, '{format}'), '{format}')")));
        // Some of them have another format, and some none at all.
        all.push(format!("try_strptime(CASE n % 3 WHEN 0 THEN strftime(t, '{format}') WHEN 1 THEN strftime(t, '%d-%m-%Y') ELSE strftime(t, '{format}') || n END, '{format}')"));
    }
    all.extend(["strptime(CASE WHEN n > 0 THEN strftime(t, '%Y-%m-%d') ELSE strftime(t, '%d.%m.%Y %H:%M') END, ['%Y-%m-%d', '%d.%m.%Y %H:%M'])", "try_strptime(strftime(t, '%d/%m/%Y'), ['%m/%d/%Y', '%Y'])", "strftime(strptime(strftime(a, '%Y%m%d'), '%Y%m%d'), '%d.%m.%Y')"].map(String::from));
    let mut all = same(all);
    let short = "greatest(least(t, TIMESTAMP '2068-01-01'), TIMESTAMP '1969-01-01')";
    all.push((format!("strptime(strftime({short}, '%y-%m-%d'), '%y-%m-%d')"), format!("strptime(strftime({short}, '%y-%m-%d'), '%y-%m-%d')")));
    for (ours, theirs) in [
        ("to_date(strftime(t, '%Y-%m-%d'), 'YYYY-MM-DD')", "t::DATE"), ("to_date(strftime(t, '%d/%m/%Y'), 'DD-MM-YYYY')", "t::DATE"), ("to_date(strftime(t, '%d %b %Y'), 'DD Mon YYYY')", "t::DATE"), ("to_date(strftime(a, '%Y%m%d'), 'YYYYMMDD')", "a"), ("to_date(strftime(a, '%Y-%m-%d'), '%Y-%m-%d')", "a"),
        ("to_timestamp(strftime(t, '%Y-%m-%d %H:%M:%S'), 'YYYY-MM-DD HH24:MI:SS')", "date_trunc('second', t)::TIMESTAMPTZ"), ("to_timestamp(strftime(t, '%Y-%m-%d %I:%M %p'), 'YYYY-MM-DD HH:MI AM')::TIMESTAMP", "date_trunc('minute', t)"),
        ("to_timestamp(strftime(t, '%Y-%m-%dT%H:%M:%S.%f'), 'YYYY-MM-DD\"T\"HH24:MI:SS.US')::TIMESTAMP", "t"),
    ] {
        all.push((ours.into(), theirs.into()));
    }
    compare(&all, 9);
}

#[test]
fn buckets() {
    let mut all = vec![];
    for width in ["15 minutes", "7 minutes", "1 hour", "1 day", "3 days", "2 weeks", "1 month", "5 months", "1 quarter", "1 year", "10 years"] {
        all.push(format!("time_bucket(INTERVAL '{width}', t)"));
        all.push(format!("time_bucket('{width}', t, TIMESTAMP '2001-02-03 04:05:06')"));
        if !width.contains("minute") && !width.contains("hour") {
            all.push(format!("time_bucket(INTERVAL '{width}', a)"));
            all.push(format!("time_bucket(INTERVAL '{width}', a, DATE '1999-12-31')"));
        }
    }
    all.extend(["time_bucket(INTERVAL '1 day', t, INTERVAL '6 hours')", "time_bucket(INTERVAL '3 days', a, INTERVAL '1 day')", "time_bucket(INTERVAL '1 hour', t, INTERVAL '-90 seconds')"].map(String::from));
    let mut all = same(all);
    // PostgreSQL has these.
    all.push(("date_bin('15 minutes', t, TIMESTAMP '2001-01-01 00:05:00')".into(), "time_bucket(INTERVAL '15 minutes', t, TIMESTAMP '2001-01-01 00:05:00')".into()));
    all.push(("date_bin(INTERVAL '3 days', t)".into(), "time_bucket(INTERVAL '3 days', t, TIMESTAMP '1970-01-01')".into()));
    // The start of the first ones would be in the year before 1, which DuckDB can't read.
    let not_first = |(ours, theirs): (String, String)| [ours, theirs].map(|expr| format!("CASE WHEN t > TIMESTAMP '0020-01-01' AND a > DATE '0020-01-01' THEN {expr} END"));
    compare(&all.into_iter().map(not_first).map(|[ours, theirs]| (ours, theirs)).collect::<Vec<_>>(), 7);
}

/// All dates that exist, and none of the others.
#[test]
fn from_parts() {
    let (mut year, mut month, mut day, mut exists) = (vec![], vec![], vec![], vec![]);
    for y in [-1, 0, 1, 1900, 2000, 2023, 2024, 9999] {
        for m in -1..14 {
            for d in -1..33 {
                year.push(y);
                month.push(m);
                day.push(d);
                exists.push((1..=12).contains(&m) && d >= 1 && d < 1 + compiler::days(y + (m == 12) as i64, m % 12 + 1, 1) - compiler::days(y, m, 1));
            }
        }
    }
    let column = |values: &[i64]| MemoryColumn::typed(Type::Int32, values);
    let columns = [("y", column(&year)), ("m", column(&month)), ("d", column(&day)), ("there", MemoryColumn::typed(Type::Boolean, &exists.iter().map(|exists| *exists as i64).collect::<Vec<_>>()))];
    check_rows_and_batches(&columns, "CASE WHEN there THEN extract(year FROM make_date(y, m, d)) = y AND extract(month FROM make_date(y, m, d)) = m AND extract(day FROM make_date(y, m, d)) = d ELSE true END");
    check_rows_and_batches(&columns, "CASE WHEN there THEN make_timestamp(y, m, d, 23, 59, 1.5) = make_date(y, m, d) + INTERVAL '23 hours 59 minutes 1.5 seconds' ELSE true END");
    let mut engine = engine();
    engine.add("t", MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
    for i in (0..year.len()).filter(|i| !exists[*i]).step_by(17) {
        let (y, m, d) = (year[i], month[i], day[i]);
        for sql in [format!("SELECT make_date({y}, {m}, {d})"), format!("SELECT max(make_date(y, m, d)) FROM t WHERE y = {y} AND m = {m} AND d = {d}")] {
            assert!(matches!(engine.query(&sql), Err(Error::Compiler(compiler::Error::NoResult(_)))), "{sql}: {:?}", engine.query(&sql).err());
        }
    }
}

fn value(engine: &Engine, sql: &str) -> Result<String, Error> {
    let result = engine.query(&format!("SELECT {sql}"))?;
    let row: Vec<String> = result.rows.iter().next().unwrap().map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect();
    Ok(row.join("|"))
}

/// What DuckDB does in another way, or can't print. These are the same as in PostgreSQL, if it has them.
/// The times of a day. They come from timestamps, and don't know the day anymore.
#[test]
fn times() {
    let mut all = same([
        "t::TIME", "t::TIME + INTERVAL '90 minutes'", "u::TIME - INTERVAL '25 hours'", "t::TIME + n * INTERVAL '1 hour'", "t::TIME + n * INTERVAL '1 day'", "u::TIME - n * INTERVAL '1 month 7 minutes'", "t::TIME + (u - t)", "a + u::TIME", "u::TIME + b", "t::TIME < u::TIME",
        "t::TIME BETWEEN '09:30' AND TIME '17:00'", "extract(hour FROM t::TIME)", "extract(minute FROM t::TIME)", "extract(epoch FROM u::TIME)", "extract(microsecond FROM u::TIME)", "make_time(abs(n)::BIGINT % 24, 59, 1.5)", "date_diff('minute', t::TIME, u::TIME)",
        "date_diff('second', TIME '12:00:00', u::TIME)", "date_sub('hour', t::TIME, u::TIME)", "t::TIME::VARCHAR", "'at ' || u::TIME", "coalesce(t::TIME, TIME '00:00')", "CASE WHEN n > 0 THEN t::TIME ELSE u::TIME END", "greatest(t::TIME, u::TIME)", "strftime(t, '%H:%M:%S.%f')::TIME",
        "time_bucket(INTERVAL '15 minutes', t::TIME)", "(t::VARCHAR)::TIME", "t::TIME = '12:00'", "t::TIME IN ('00:00', '12:00:00', '23:59:59.999999')", "nullif(t::TIME, '00:00')",
    ].map(String::from));
    all.extend([
        ("t::TIME - u::TIME", "to_microseconds(epoch_us(t::TIMESTAMP) % 86400000000 - epoch_us(u::TIMESTAMP) % 86400000000 + CASE WHEN epoch_us(t) % 86400000000 < 0 THEN 86400000000 ELSE 0 END - CASE WHEN epoch_us(u) % 86400000000 < 0 THEN 86400000000 ELSE 0 END)"),
        ("date_trunc('hour', t::TIME)", "date_trunc('hour', t)::TIME"), ("date_trunc('minute', t::TIME)", "date_trunc('minute', t)::TIME"),
        ("strftime(t::TIME, '%H:%M %p, %f')", "strftime(t, '%H:%M %p, %f')"), ("to_char(t::TIME, 'HH12:MI:SS.MS am')", "strftime(t, '%I:%M:%S.%g ') || lower(strftime(t, '%p'))"),
        ("t + u::TIME", "t + (u - date_trunc('day', u))"), ("t - u::TIME", "t - (u - date_trunc('day', u))"), ("t::TIME::INTERVAL", "t - date_trunc('day', t)"),
        ("(u - t)::TIME", "(TIMESTAMP '2000-01-01' + (u - t))::TIME"), ("extract(second FROM t::TIME)", "extract(second FROM t)"),
    ].map(|(ours, theirs)| (ours.to_string(), theirs.to_string())));
    compare(&all, 10);
}

/// The same in nanoseconds. DuckDB has hardly any functions for these, so its side goes through timestamps.
#[test]
fn times_with_nanoseconds() {
    // Within a few days, because others can be too far away for nanoseconds.
    let t = "make_timestamp_ns(epoch_us(t) % 200000000000 * 1000 + abs(n))";
    let u = "make_timestamp_ns(epoch_us(u) % 200000000000 * 1000 + abs(n) % 3)";
    let mut all = same([
        "$t::TIME_NS", "$t::TIME_NS::VARCHAR", "($t::VARCHAR)::TIME_NS", "$t::TIME_NS < $u::TIME_NS", "coalesce($t::TIME_NS, TIME_NS '00:00:00.000000001')", "CASE WHEN n > 0 THEN $t::TIME_NS ELSE $u::TIME_NS END", "greatest($t::TIME_NS, $u::TIME_NS)", "nullif($t::TIME_NS, $u::TIME_NS)",
        "extract(hour FROM $t::TIME_NS)", "extract(minute FROM $t::TIME_NS)", "extract(second FROM $t::TIME_NS)", "extract(microsecond FROM $t::TIME_NS)", "$t::TIME_NS BETWEEN TIME_NS '09:30:00' AND TIME_NS '17:00:00.000000005'", "[$t::TIME_NS]::VARCHAR", "t::TIME::TIME_NS",
    ].map(String::from));
    all.extend([
        ("epoch($t::TIME_NS)", "epoch_ns($t::TIME_NS) / 1000000000"), ("$t::TIME_NS + INTERVAL '90 minutes'", "($t + INTERVAL '90 minutes')::TIME_NS"), ("$t::TIME_NS - n * INTERVAL '25 hours'", "($t - n * INTERVAL '25 hours')::TIME_NS"), ("$t::TIME_NS::TIME", "date_trunc('microsecond', $t)::TIME"), ("$t::TIME_NS = $t::TIME", "epoch_ns($t) % 1000 = 0"),
        ("date_trunc('minute', $t::TIME_NS)", "date_trunc('minute', $t)::TIME"), ("strftime($t::TIME_NS, '%H:%M:%S.%n')", "strftime($t, '%H:%M:%S.%n')"), ("date_diff('minute', $t::TIME_NS, $u::TIME_NS)", "date_diff('minute', date_trunc('minute', $t)::TIME, date_trunc('minute', $u)::TIME)"),
        ("DATE '2024-02-29' + $t::TIME_NS", "(('2024-02-29 ' || $t::TIME_NS)::TIMESTAMP_NS)"), ("$t::TIME_NS::INTERVAL", "to_microseconds(epoch_us(date_trunc('microsecond', $t)::TIME))"), ("time_bucket(INTERVAL '15 minutes', $t::TIME_NS)", "time_bucket(INTERVAL '15 minutes', $t)::TIME"),
    ].map(|(ours, theirs)| (ours.to_string(), theirs.to_string())));
    let ours = |expr: String| expr.replace("$t", t).replace("$u", u);
    // DuckDB takes the times of the first and the last moment for the smallest and the largest time. It doesn't know them if they come from texts.
    let theirs = |expr: String| ours(expr.replace("$t", "$t::VARCHAR::TIMESTAMP_NS").replace("$u", "$u::VARCHAR::TIMESTAMP_NS"));
    compare(&all.into_iter().map(|(expr, other)| (ours(expr), theirs(other))).collect::<Vec<_>>(), 12);
}

/// Groups, sorting, joins and lists of them.
#[test]
fn queries_with_times() {
    let columns = columns(3000, 11);
    let directory = Directory::new("queries-with-times");
    let setup = create_table(&columns, &directory.0);
    let mut engine = engine();
    engine.add("t", table(&columns));
    let queries = [
        "SELECT min(t::TIME), max(u::TIME), count(DISTINCT t::TIME) FROM t",
        "SELECT t::TIME AS time, count(*), min(u::TIME) FROM t GROUP BY time HAVING count(*) > 1",
        "SELECT n, min(t::TIME), round_even(avg(epoch_us(t::TIME)), 0) / 1000000 FROM t WHERE t::TIME >= '06:00' GROUP BY n",
        "SELECT x.n, y.n, x.t::TIME FROM t x JOIN t y ON x.t::TIME = y.u::TIME WHERE x.t::TIME <> '00:00'",
        "SELECT count(*) FROM t WHERE t::TIME IN (SELECT u::TIME FROM t)",
        "SELECT t, u, n, a, b, max(t::TIME) OVER (ORDER BY t, u, n, a, b ROWS 3 PRECEDING), lag(u::TIME) OVER (PARTITION BY n ORDER BY u::TIME, t, a, b) FROM t",
        "SELECT n, array_agg(t::TIME ORDER BY t, u, a, b) FROM t WHERE n > 20 GROUP BY n",
    ].map(String::from);
    for (query, expected) in queries.iter().zip(expected(&setup, &queries)) {
        // If an average is in the middle of two microseconds, DuckDB takes the earlier one, and we take the even one.
        let query = &query.replace("round_even(avg(epoch_us(t::TIME)), 0) / 1000000", "epoch(avg(t::TIME))");
        check_any_order(query, &engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}")), &expected);
    }
}

#[test]
fn single_values() {
    let engine = engine();
    for (sql, expected) in [
        // Whole weeks between the two days, at any time.
        ("date_diff('week', DATE '2024-01-07', DATE '2024-01-08'), date_diff('week', DATE '2024-01-10', DATE '2024-01-01')", "0|-1"),
        ("date_diff('week', TIMESTAMP '2024-01-01 12:00', TIMESTAMP '2024-01-08 06:00'), date_diff('week', TIMESTAMP '2024-01-08 06:00', TIMESTAMP '2024-01-01 12:00')", "1|-1"),
        ("date_sub('month', TIMESTAMP '2024-02-29 11:00:00', TIMESTAMP '2024-01-31 10:00:00')", "-1"),
        ("date_diff('hour', TIMESTAMP '1969-12-31 23:59:59', TIMESTAMP '1970-01-01 00:00:00')", "1"),
        ("date_diff('day', '2024-01-05', '2024-01-07 10:00'), date_part('year', '2024-01-05')", "2|2024"),
        ("INTERVAL '26 hours', INTERVAL '1 day' - INTERVAL '2 hours', INTERVAL '1.5' DAY, INTERVAL '90' SECOND, '1 day 02:03:04.5'::INTERVAL", "26:00:00|1 day -02:00:00|1 day 12:00:00|00:01:30|1 day 02:03:04.5"),
        ("extract(year FROM age(DATE '2024-03-15', DATE '2020-05-20')), extract(month FROM INTERVAL '14 months'), extract(epoch FROM INTERVAL '14 months 1 day')", "3|2|36828000.0"),
        ("INTERVAL '1' MONTH = INTERVAL '30' DAY, INTERVAL '1 year' > INTERVAL '364 days'", "true|false"),
        ("DATE '2024-01-31' + INTERVAL '1 month', DATE '2024-01-31' + 13 * INTERVAL '1 month', DATE '2024-01-31' + INTERVAL '1 hour'", "2024-02-29|2025-02-28|2024-01-31 01:00:00"),
        ("DATE '2024-01-01' - INTERVAL '1 day' - INTERVAL '1 month', TIMESTAMP '2024-03-31' - (INTERVAL '1 month' + INTERVAL '1 day')", "2023-11-30|2024-02-28 00:00:00"),
        ("make_date(-43, 3, 15), make_timestamp(2024, 2, 29, 24, 0, 0), make_timestamp(2024, 2, 29, 10, 20, 60), make_timestamp(2024, 2, 29, 10, 20, 1.2345678)", "0044-03-15 (BC)|2024-03-01 00:00:00|2024-02-29 10:21:00|2024-02-29 10:20:01.234568"),
        ("strftime(make_date(-43, 3, 15), '%Y|%y|%-y'), strftime(make_date(12024, 3, 15), '%Y|%y|%Y-%m-%d'), strftime(make_date(0, 3, 15), '%Y')", "-43|43|43|12024|24|12024-03-15|0000"),
        ("extract(century FROM make_date(-43, 1, 1)), extract(century FROM make_date(0, 1, 1)), extract(decade FROM make_date(-43, 1, 1)), extract(isoyear FROM make_date(-43, 1, 1))", "-1|-1|-5|-43"),
        ("strftime(DATE '2024-01-05', ''), strftime(NULL::DATE, 'x')", "|NULL"),
        ("strftime('2024-01-05', '%d'), strftime(NULL, '%Y'), strftime(DATE '2024-01-05', NULL), dayname(NULL), last_day(NULL)", "05|NULL|NULL|NULL|NULL"),
        ("date_diff('month', NULL, DATE '2024-01-01'), date_sub('month', DATE '2024-01-01', NULL), age(NULL, DATE '2024-01-01') > INTERVAL '1 day', DATE '2024-01-01' + NULL * INTERVAL '1 day', NULL + INTERVAL '1 day'", "NULL|NULL|NULL|NULL|NULL"),
        ("time_bucket(INTERVAL '5 hours', DATE '2024-01-10'), date_bin(INTERVAL '1 day', DATE '2024-01-10', DATE '2024-01-01')", "2024-01-09 22:00:00|2024-01-10 00:00:00"),
        ("epoch_ms(1700000000123), epoch_ms(DATE '2024-01-01'), epoch_ns(TIMESTAMP_NS '2024-01-01 00:00:00.123456789'), epoch(TIMESTAMP_NS '2024-01-01 00:00:00.5')", "2023-11-14 22:13:20.123|1704067200000|1704067200123456789|1704067200.5"),
        ("strftime(TIMESTAMP_NS '2024-03-05 04:06:07.089123456', '%H:%M:%S.%n')", "04:06:07.089123456"),
        ("'2024-07-01 12:00:00+02'::TIMESTAMP, TIMESTAMP '2024-07-01 12:00:00-05:30', '2024-07-01 23:00:00-05'::DATE", "2024-07-01 12:00:00|2024-07-01 12:00:00|2024-07-01"),
        ("strptime('  5.3.2024 ', '%d.%m.%Y'), strptime('2024   3', '%Y %m'), strptime('16:06', '%H:%M'), strptime('12:30 am', '%I:%M %p'), strptime('2024-03-05 10 Z', '%Y-%m-%d %H %z')", "2024-03-05 00:00:00|2024-03-01 00:00:00|1900-01-01 16:06:00|1900-01-01 00:30:00|2024-03-05 10:00:00+00"),
        ("strptime('2024-03-05 10:00 America/New_York', '%Y-%m-%d %H:%M %Z'), strptime('0.123456789', '%S.%n'), strptime('2024 10 2', '%Y %W %u'), strptime('2020 53 5', '%G %V %u'), strptime('2024 366', '%Y %j')", "2024-03-05 15:00:00+00|1900-01-01 00:00:00.123456789|2024-03-05 00:00:00|2021-01-01 00:00:00|2024-12-31 00:00:00"),
        ("strptime(NULL, '%Y'), strptime('2024', NULL), try_strptime('x', '%Y'), try_strptime('', '%Y'), try_strptime('2024-02-30', '%Y-%m-%d'), try_strptime('2023 366', '%Y %j'), try_strptime('2024 53', '%G %V'), to_char(NULL::DATE, 'YYYY'), to_char(DATE '2024-01-01', NULL)", "NULL|NULL|NULL|NULL|NULL|NULL|NULL|NULL|NULL"),
        ("to_date('2024/03/05', 'YYYY-MM-DD'), to_date('5 march 2024', 'DD Month YYYY'), to_date('69-01-02', 'YY-MM-DD'), to_date('70-01-02', 'YY-MM-DD'), to_date('2024-065', 'YYYY-DDD'), to_date('2024-W10-2', 'IYYY-\"W\"IW-ID')", "2024-03-05|2024-03-05|2069-01-02|1970-01-02|2024-03-05|2024-03-05"),
        ("to_timestamp('2024-03-05 04:06 PM', 'YYYY-MM-DD HH:MI AM'), to_timestamp('2024-03-05 10 +0230', 'YYYY-MM-DD HH24 TZHTZM'), to_timestamp('2024-03-05 12.3', 'YYYY-MM-DD SS.MS'), to_timestamp('2024-03-05', '%Y-%m-%d')", "2024-03-05 16:06:00+00|2024-03-05 07:30:00+00|2024-03-05 00:00:12.3+00|2024-03-05 00:00:00+00"),
        // These are what PostgreSQL returns, apart from `DDTHH24`.
        ("to_char(TIMESTAMP '2024-03-05 16:06:07.089123', 'YYYY-MM-DD HH24:MI:SS.MS US YYY YY Y IYYY IY'), to_char(TIMESTAMP '2024-03-05 16:06:07', 'D ID DDD WW W IW Q CC J')", "2024-03-05 16:06:07.089 089123 024 24 4 2024 24|3 2 065 10 1 10 1 21 2460375"),
        ("to_char(TIMESTAMP '2024-03-05 16:06:07.089123', '\"T\"YYYY \"a\\\"b\" x'), to_char(DATE '2024-03-05', 'Quarter Q'), to_char(DATE '2024-03-05', 'YYYY-MM-DDTHH24:MI'), to_char(DATE '2024-03-05', '')", "T2024 a\"b x|1uarter 1|2024-03-05T00:00|"),
        ("TIME '10:20:30.5', '9:05'::TIME, TIME '24:00:00', TIME '23:59:59.9999999', '2024-03-05 10:20:30'::TIME, TRY_CAST('25:00' AS TIME), TRY_CAST('24:00:01' AS TIME), NULL::TIME", "10:20:30.5|09:05:00|24:00:00|23:59:59.9999999|10:20:30|NULL|NULL|NULL"),
        ("TIME '10:20:30.123456789', TIME_NS '10:20:30.5', '10:20:30.1234567899'::TIME_NS, TIME(9) '24:00:00', TIME '10:20:30.1234567' = '10:20:30.1234567', TRY_CAST('24:00:00.000000001' AS TIME_NS)", "10:20:30.123456789|10:20:30.5|10:20:30.123456789|24:00:00|true|NULL"),
        ("TIME_NS '10:20:30.123456789' > TIME '10:20:30.123456', TIME '10:20:30.000001' IN (TIME '10:20:30.000001001', TIME '10:20:30.000001'), TIME '10:20:30' IN (TIME_NS '10:20:30.000000001'), TIME_NS '10:20:30.000000001' IN ('10:20:30', '10:20:30.000000001')", "true|true|false|true"),
        ("TIME_NS '10:20:30.123456789' - TIME '10:20:30', TIME '10:20:30.123456789'::TIME, INTERVAL '26 hours'::TIME_NS, TIMESTAMP '3024-03-05 10:20:30.5'::TIME_NS, TIMESTAMP_NS '1969-12-31 23:00:00.000000001'::TIME_NS, TIMESTAMP_NS '2024-03-05 10:20:30.123456789'::TIME_NS, TIMESTAMP '2024-03-05 01:00' + TIME '10:20:30.123456789'", "00:00:00.123456|10:20:30.123456|02:00:00|10:20:30.5|23:00:00.000000001|10:20:30.123456789|2024-03-05 11:20:30.123456789"),
        ("[TIME '10:20', TIME '10:20:30.1234567'], max(x), avg(x), median(x) FROM (VALUES (TIME '10:20:30'), (TIME '10:20:30.000000004')) t(x)", "['10:20:00', '10:20:30.1234567']|10:20:30.000000004|10:20:30.000000002|10:20:30.000000002"),
        ("TIME '23:00' + INTERVAL '2 hours', TIME '01:00' - INTERVAL '2 hours', TIME '23:00' + INTERVAL '1 month 1 day', TIME '10:00' - TIME '08:30', TIME '08:30' - TIME '10:00', INTERVAL '1 hour' + TIME '10:00'", "01:00:00|23:00:00|23:00:00|01:30:00|-01:30:00|11:00:00"),
        ("DATE '2024-03-05' + TIME '10:00', TIMESTAMP '2024-03-05 01:00' + TIME '10:00', TIME '24:00' = TIME '00:00', extract(hour FROM TIME '24:00'), TIME '24:00' + INTERVAL '1 hour', INTERVAL '26 hours'::TIME", "2024-03-05 10:00:00|2024-03-05 11:00:00|false|24|01:00:00|02:00:00"),
        ("localtime = now()::TIMESTAMP::TIME, current_time <= TIME '24:00', ARRAY[TIME '10:20', NULL], TIME '10:20' = '10:20', '09:00' < TIME '10:20'", "true|true|['10:20:00', NULL]|true|true"),
        ("DATE '10000-02-29' - DATE '9999-12-31', TIMESTAMP '12024-03-05T10:00:00', '0044-03-15 (BC)'::DATE, DATE '0044-03-15 BC', '0044-03-15 (BC) 10:00:00'::TIMESTAMP, '0044-03-15 (BC) 10:00:00'::DATE", "60|12024-03-05 10:00:00|0044-03-15 (BC)|0044-03-15 (BC)|0044-03-15 (BC) 10:00:00|0044-03-15 (BC)"),
        ("DATE '5881580-07-10', TRY_CAST('5881580-07-11' AS DATE), TIMESTAMP '294247-01-10 04:00:54.7', TRY_CAST('294247-01-10 04:00:55' AS TIMESTAMP), TRY_CAST('10000-01-01' AS TIMESTAMP_NS), '12024-03-05 10:00:00+02'::TIMESTAMPTZ", "5881580-07-10|NULL|294247-01-10 04:00:54.7|NULL|NULL|12024-03-05 08:00:00+00"),
        ("ARRAY[INTERVAL '1 day', INTERVAL '1 day 02:03:04']", "[1 day, '1 day 02:03:04']"),
        ("sum(x), avg(x) FROM (VALUES (INTERVAL '1 day'), (INTERVAL '2 hours')) t(x)", "1 day 02:00:00|13:00:00"),
        ("current_date - INTERVAL '1 year' < now(), age(current_date) < INTERVAL '1 day', age(DATE '2000-01-01') > INTERVAL '20 years'", "true|true|true"),
        ("make_timestamp(290000, 1, 1, 0, 0, 0) - TIMESTAMP '0001-01-01 00:00:00'", "105919959 days"),
    ] {
        assert_eq!(value(&engine, sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
}

#[test]
fn what_is_an_error() {
    let mut engine = engine();
    // The last ones are those that are furthest away.
    let times = [0, Type::Timestamp.limits().max, Type::Timestamp.limits().min];
    engine.add("t", MemoryTable::new(vec![
        ("t".into(), MemoryColumn::typed(Type::Timestamp, &times)),
        ("d".into(), MemoryColumn::typed(Type::Date, &[0, Type::Date.limits().max, Type::Date.limits().min])),
        ("n".into(), MemoryColumn::int64(&[1, i64::MAX, i64::MIN])),
        ("i".into(), MemoryColumn::int64(&[1, 2, 3])),
    ]));
    let run = |sql: &str| value(&engine, sql);
    for sql in [
        "max(date_diff('microsecond', t, TIMESTAMP '2000-01-01')) FROM t", "max(t - TIMESTAMP '2000-01-01') FROM t WHERE i = 3", "max(t + INTERVAL '1 day') FROM t", "max(d + n * INTERVAL '1 month') FROM t", "max(d + i * INTERVAL '1 month') FROM t",
        "max(n * INTERVAL '1 second') FROM t", "sum(n * INTERVAL '1 microsecond') FROM (SELECT 9223372036854775807 AS n FROM t)", "max(last_day(d)) FROM t WHERE i = 2", "max(date_trunc('century', d)) FROM t WHERE i = 3",
        "max((t - TIMESTAMP '2023-01-01') / (i - 1)) FROM t",
    ] {
        let result = run(sql);
        assert!(matches!(result, Err(Error::Compiler(compiler::Error::OutOfRange | compiler::Error::SumOverflow))), "{sql}: {result:?}");
    }
    // What doesn't need the rows that would fail is fine, and so is everything in between.
    for (sql, expected) in [
        ("count(*) FROM t WHERE t - TIMESTAMP '2000-01-01' < INTERVAL '1 day'", "2"),
        ("count(*) FROM t WHERE date_diff('day', DATE '2000-01-01', t) > 5", "1"),
        ("count(*) FROM t WHERE time_bucket(INTERVAL '1 hour', t) = TIMESTAMP '1970-01-01'", "1"),
        ("max(date_diff('year', d, DATE '2000-01-01')) FROM t", "5879641"),
        ("count(CASE WHEN i = 1 THEN d + n * INTERVAL '1 month' END) FROM t", "1"),
    ] {
        assert_eq!(run(sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
    for sql in [
        "mode(INTERVAL '1 month') FROM t", "array_agg(DISTINCT i * INTERVAL '1 month 1 day') FROM t", "sum(DISTINCT i * INTERVAL '1 month 1 day') FROM t", "array_agg(i * INTERVAL '1 month 1 day') = [INTERVAL '1 day'] FROM t", "INTERVAL '1 day' * INTERVAL '1 day'", "INTERVAL '1 day' - DATE '2024-01-01'",
        "INTERVAL '1 day'::BIGINT", "date_diff('fortnight', d, d) FROM t", "date_diff('day', i, i) FROM t", "extract(dow FROM INTERVAL '1 day')", "strftime(d, '%Q') FROM t", "strftime(d, 'x%') FROM t", "strftime(d, i::VARCHAR) FROM t",
        "strftime(i, '%Y') FROM t", "time_bucket(INTERVAL '0 days', d) FROM t", "time_bucket(INTERVAL '1 month 1 day', d) FROM t", "time_bucket(i * INTERVAL '1 day', d) FROM t", "date_bin(INTERVAL '1 month', d, DATE '2024-01-01') FROM t", "make_date(1.5, 1, 1)",
        "INTERVAL 'x' DAY", "strptime(i::VARCHAR, i::VARCHAR) FROM t", "strptime('1', '%Q')", "strptime('1', '%s')", "strptime(i, '%Y') FROM t", "strptime('1', [])", "to_char(d, 'Y,YYY') FROM t", "to_char(t, 'TZ') FROM t", "to_char(i, '999PR') FROM t", "to_date('1', 'Q')",
        "TIME '10:20' + 5", "sum(TIME '10:20') FROM t", "TIME '10:20'::TIMESTAMP", "37230::TIME", "DATE '2024-01-01' = TIME '10:20'", "extract(day FROM TIME '10:20')", "date_diff('month', TIME '10:20', TIME '10:30')", "strftime(TIME '10:20', '%Y')", "date_trunc('day', TIME '10:20')", "TIMETZ '10:20+02'", "'10:20'::TIME WITH TIME ZONE", "TIME(3) '10:20'",
        "to_char(INTERVAL '1 day', 'HH24')", "to_char(d, i::VARCHAR) FROM t",
    ] {
        let result = run(sql);
        assert!(matches!(result, Err(Error::Compiler(compiler::Error::Unsupported(_) | compiler::Error::Syntax(_)))), "{sql}: {result:?}");
    }
    for sql in ["strptime('2024-02-30', '%Y-%m-%d')", "strptime('2024-03-05 extra', '%Y-%m-%d')", "strptime('', '%Y')", "max(strptime(i::VARCHAR || '.13.2024', '%d.%m.%Y')) FROM t", "to_date('2024-03', 'YYYY-MM-DD')", "to_timestamp('13:00 PM', 'HH:MI AM')", "strptime('x', ['%Y', '%m'])"] {
        let result = run(sql);
        assert!(matches!(&result, Err(Error::Compiler(compiler::Error::NoResult(error))) if error.contains("the format `")), "{sql}: {result:?}");
    }
    for sql in ["INTERVAL '1 day' / 0", "INTERVAL '3000000000 months'", "INTERVAL '3000000000 days'"] {
        assert!(matches!(run(sql), Err(Error::Compiler(compiler::Error::NoResult(_)))), "{sql}");
    }
    assert!(matches!(run("'1 dya'::INTERVAL"), Err(Error::Compiler(compiler::Error::NotConverted(_)))));
}

/// Counts what's read from a file.
struct Counting {
    file: InMemory,
    ranges: Arc<AtomicUsize>,
}

impl Storage for Counting {
    fn name(&self) -> String {
        self.file.name()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        self.file.read_end(len)
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        self.ranges.fetch_add(ranges.len(), Relaxed);
        self.file.read(ranges)
    }
}

/// A filter about a part of a date or a difference is one about the column itself, so the statistics of a file rule out row groups.
#[test]
fn filters_skip_row_groups() {
    let directory = Directory::new("filters-of-dates");
    let path = directory.0.join("t.parquet");
    // Each row group has about ten days, and the first one starts with 2023.
    let rows = "SELECT TIMESTAMP '2023-01-01' + to_minutes(7 * range::INTEGER) AS t, t::DATE AS d, range AS v FROM range(40 * 2048)";
    duckdb(&format!("COPY ({rows}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    let ranges = Arc::new(AtomicUsize::new(0));
    let file = InMemory(Arc::new(std::fs::read(&path).unwrap()));
    let mut engine = engine();
    engine.add("t", engine.open_storage("parquet", &[], vec![Arc::new(Counting { file, ranges: ranges.clone() })]).unwrap());
    // How many row groups of the 40 may be needed at most.
    for (filter, most) in [
        ("date_trunc('month', t) = '2024-01-01'", 5), ("date_trunc('week', d) = '2024-01-01'", 2), ("date_trunc('quarter', t) = '2023-04-01'", 11), ("date_trunc('decade', t) = '2010-01-01'", 0), ("t::DATE = '2023-05-06'", 2), ("extract(year FROM t) = 2024", 5),
        ("t + INTERVAL '1 day' < '2023-01-10'", 1), ("d - INTERVAL '1 month' >= '2023-12-25'", 1), ("TIMESTAMP '2024-01-30' - t < INTERVAL '5 days'", 2), ("t - TIMESTAMP '2023-01-01' < INTERVAL '1 week'", 1), ("t - TIMESTAMP '2023-01-01' + INTERVAL '1 day 2 hours' < INTERVAL '1 week'", 1), ("-(t - TIMESTAMP '2023-01-01') > INTERVAL '-1 week'", 1), ("date_diff('day', t, '2024-01-30') <= 7", 2),
        ("date_diff('month', DATE '2023-01-15', d) = 2", 5), ("date_sub('day', t, TIMESTAMP '2024-01-30') < 7", 2), ("date_diff('week', '2023-01-01', t) = 1", 2), ("time_bucket(INTERVAL '1 day', t) = '2023-02-03'", 2), ("time_bucket(INTERVAL '2 months', d) = '2023-02-01'", 0),
        ("last_day(t) = '2023-02-28'", 4), ("epoch_ms(t) < epoch_ms(TIMESTAMP '2023-01-05')", 1), ("extract(epoch FROM t) < 1672900000", 1), ("strftime(t, '%Y') = '1999'", 40), ("extract(isoyear FROM t) = 2022", 1),
        ("t::TIMESTAMPTZ::DATE = '2023-05-06'", 2), ("t AT TIME ZONE 'America/New_York' < TIMESTAMPTZ '2023-01-05 00:00:00+00'", 1), ("date_trunc('day', t AT TIME ZONE 'Europe/Warsaw') = TIMESTAMPTZ '2023-10-28 22:00:00+00'", 2),
        ("time_bucket(INTERVAL '15 minutes', t AT TIME ZONE 'UTC') = TIMESTAMPTZ '2023-10-28 22:00:00+00'", 1), ("t::TIMESTAMPTZ - TIMESTAMPTZ '2023-01-01 00:00:00+00' < INTERVAL '1 week'", 1),
    ] {
        let sql = format!("SELECT sum(v), count(*) FROM t WHERE {filter}");
        let before = ranges.load(Relaxed);
        let ours = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
        // One range for each of the two columns, unless they are next to each other.
        let read = (ranges.load(Relaxed) - before).div_ceil(2);
        println!("{filter}: {read}");
        assert!(read <= most, "{filter} read {read} row groups");
        let setup = format!("CREATE VIEW t AS SELECT * FROM read_parquet('{}');\n", path.display());
        let theirs = filter.replace("'2024-01-30')", "TIMESTAMP '2024-01-30')").replace("TIMESTAMP TIMESTAMP", "TIMESTAMP");
        check_any_order(&sql, &ours, &expected(&setup, &[sql.replace(filter, &theirs)])[0]);
    }
}
