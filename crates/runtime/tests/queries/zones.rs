//! Timestamps with a time zone, compared with DuckDB. Most of them are close to where clocks change, because local times aren't in order there.

use crate::{
    common::*,
    memory::table,
    parquet_writer::{Contents, write},
    random_files::InMemory,
};
use compiler::Comparison;
use runtime::{Engine, Error, LineFormat, MemoryColumn, MemoryTable, Options, Type, Zone};
use std::{collections::BTreeSet, sync::Arc};

const DAY: i64 = compiler::DAY;
const HOUR: i64 = DAY / 24;
const MINUTE: i64 = HOUR / 60;

/// Some change by half an hour, skip a whole day, have no summer time anymore, or have it twice a year. One never changes, and one has minutes.
const ZONES: [&str; 9] = ["Europe/Warsaw", "America/New_York", "Australia/Lord_Howe", "Asia/Kathmandu", "America/Sao_Paulo", "Africa/Casablanca", "Pacific/Apia", "America/Havana", "UTC"];

fn zone(name: &str) -> Zone {
    Zone::named(name).unwrap()
}

fn engine_in(zone: Zone) -> Engine {
    make_engine(Options { time_zone: zone, ..options() })
}

/// When the clocks changed in these years.
fn changes(zone: Zone, years: std::ops::Range<i64>) -> Vec<i64> {
    let days = compiler::days(years.start, 1, 1)..compiler::days(years.end, 1, 1);
    let offset = |time: i64| zone.offset(time, false);
    let changed = days.map(|day| day * DAY).filter(|start| offset(*start) != offset(start + DAY));
    changed.map(|start| {
        let (mut before, mut after) = (start, start + DAY);
        while after - before > 1 {
            let middle = (before + after) / 2;
            *if offset(middle) == offset(start) { &mut before } else { &mut after } = middle;
        }
        after
    }).collect()
}

fn local(time: i64, zone: Zone) -> i64 {
    time + zone.offset(time, false)
}

fn moment(local: i64, zone: Zone) -> i64 {
    local - zone.offset(local, true)
}

/// Where the moments of a table are, which decides about the code for them.
#[derive(Clone, Copy, Debug)]
enum Around {
    /// Any year up to 9999.
    All,
    /// Several changes.
    Years,
    /// A single one.
    Change,
}

/// Moments, local times that are close to them, dates and small numbers.
fn columns(zone: Zone, around: Around, rows: usize, seed: u64) -> Vec<TestColumn> {
    let mut random = Random(seed);
    let mut all = match around {
        Around::Change => changes(zone, 2006..2014),
        _ => changes(zone, 1990..2025),
    };
    all.push(compiler::days(2010, 6, 15) * DAY);
    let only = *random.pick(&all);
    let (mut t, mut u, mut l, mut d, mut n) = (vec![], vec![], vec![], vec![], vec![]);
    for _ in 0..rows {
        let time = |random: &mut Random| {
            let change = match around {
                Around::All if random.below(3) == 0 => return (random.below(3_651_000) as i64 - 719_000) * DAY + random.below(DAY as usize) as i64,
                Around::Change => only,
                _ => *random.pick(&all),
            };
            let time = change + (random.below(33) as i64 - 16) * 15 * MINUTE;
            match random.below(6) {
                0 => time + random.below(3) as i64 - 1,
                1 => time + random.below(5 * DAY as usize) as i64 - 2 * DAY,
                2 => time + (random.below(60) as i64 - 30) * DAY,
                _ => time,
            }
        };
        let (first, second) = (time(&mut random), time(&mut random));
        // Often the same moment, or the same day.
        let near = [first, first, second][random.below(3)];
        let of = |value: i64, random: &mut Random| (random.below(20) > 0).then_some(value);
        t.push(of(first, &mut random));
        u.push(of(second, &mut random));
        l.push(of(local(near, zone) + random.below(3) as i64 * 30 * MINUTE, &mut random));
        d.push(of(local(near, zone).div_euclid(DAY), &mut random));
        n.push(of(random.below(49) as i64 - 24, &mut random));
    }
    let column = |name: &str, ty: Type, values: Vec<Option<i64>>| TestColumn::new(name, ty, values, true);
    let ty = Type::TimestampTz(zone);
    vec![column("t", ty, t), column("u", ty, u), column("l", Type::Timestamp, l), column("d", Type::Date, d), column("n", Type::Int32, n)]
}

/// Compares expressions over all rows, in several ways: as a column, as a group, and as a filter.
fn compare(expressions: &[(String, String)], seed: u64) {
    std::thread::scope(|scope| {
        for (number, name) in ZONES.into_iter().enumerate() {
            scope.spawn(move || {
                for (around, rows) in [(Around::All, 2000), (Around::Years, 1500), (Around::Change, 1000), (Around::Change, 7)] {
                    compare_in(name, around, rows, expressions, seed + number as u64);
                }
            });
        }
    });
}

fn compare_in(name: &str, around: Around, rows: usize, expressions: &[(String, String)], seed: u64) {
    let zone = zone(name);
    let columns = columns(zone, around, rows, seed);
    let directory = Directory::new(&format!("zones-{seed}-{around:?}-{rows}-{}", expressions.len()));
    let setup = format!("SET TimeZone = '{name}';\n{}", create_table(&columns, &directory.0));
    let queries: Vec<(String, String)> = expressions.iter().flat_map(|(ours, theirs)| {
        [
            "SELECT t, u, l, d, n, {} FROM t",
            "SELECT {} AS k, count(*), min(t), max({}) FROM t GROUP BY k",
            "SELECT count(*), min(l), max(u) FROM t WHERE ({}) IS NOT NULL AND ({}) >= (SELECT min({}) FROM t WHERE n = 3)",
        ].map(|query| (query.replace("{}", ours), query.replace("{}", theirs)))
    }).collect();
    let (ours, theirs): (Vec<String>, Vec<String>) = queries.into_iter().unzip();
    let mut engine = engine_in(zone);
    engine.add("t", table(&columns));
    for (query, expected) in ours.iter().zip(expected(&setup, &theirs)) {
        let result = engine.query(query).unwrap_or_else(|error| panic!("{query} in {name}, {around:?}: {error}"));
        check_any_order(&format!("{query} -- in {name}, {around:?}"), &result, &expected);
    }
}

fn same(expressions: impl IntoIterator<Item = impl Into<String>>) -> Vec<(String, String)> {
    expressions.into_iter().map(Into::into).map(|expr| (expr.clone(), expr)).collect()
}

/// The start of a unit within a day. In DuckDB, it's an hour too late if the clock was just set back.
fn start_in_duckdb(value: &str, unit: i64) -> String {
    format!("make_timestamptz(epoch_us({value}) - ((epoch_us({value}) + extract(timezone FROM {value}) * 1000000) % {unit} + {unit}) % {unit})")
}

#[test]
fn casts_and_comparisons() {
    compare(&same([
        "t::TIMESTAMP", "t::DATE", "t::VARCHAR", "t || ' and ' || u", "l::TIMESTAMPTZ", "d::TIMESTAMPTZ", "l::VARCHAR::TIMESTAMPTZ", "t::VARCHAR::TIMESTAMPTZ", "l::TIMESTAMPTZ::TIMESTAMP", "t::TIMESTAMP::TIMESTAMPTZ", "TRY_CAST(l || 'x' AS TIMESTAMPTZ)",
        "t < l", "l <= t", "t = l", "t <> d", "d < t", "t BETWEEN l AND u", "t = u", "t IS DISTINCT FROM l", "least(t, l)", "greatest(d, t, l)", "coalesce(t, l)", "coalesce(l, u)", "CASE WHEN n > 0 THEN t ELSE l END", "CASE WHEN n > 0 THEN d ELSE t END", "nullif(t, u)",
        "t AT TIME ZONE 'America/New_York'", "l AT TIME ZONE 'Asia/Kathmandu'", "l AT TIME ZONE 'UTC' AT TIME ZONE 'Europe/Warsaw'", "timezone('Europe/Warsaw', t)", "(t AT TIME ZONE 'Australia/Lord_Howe')::DATE",
    ]), 1);
}

/// The time that has passed between two moments. In DuckDB, their difference counts days in local time, so one with 25 hours is a single day.
fn passed_in_duckdb(end: &str, start: &str) -> String {
    format!("({end}::TIMESTAMPTZ AT TIME ZONE 'UTC') - ({start}::TIMESTAMPTZ AT TIME ZONE 'UTC')")
}

#[test]
fn calculations() {
    let mut all = same(["t + INTERVAL '1 hour'", "t - INTERVAL '90 minutes'", "t + n * INTERVAL '1 hour'", "t + INTERVAL '0 days'", "t + INTERVAL '26 hours' > u"]);
    // If there are two such times, DuckDB takes the first one if it's later in that sense, and PostgreSQL always the second one.
    let later = |interval: &str| format!("(t::TIMESTAMP + {interval})::TIMESTAMPTZ");
    for (ours, theirs) in [
        ("INTERVAL '1 day' + t", later("INTERVAL '1 day'")), ("t - INTERVAL '1 day'", later("INTERVAL '-1 day'")), ("t + INTERVAL '1 month'", later("INTERVAL '1 month'")), ("date_add(t, INTERVAL '2 days')", later("INTERVAL '2 days'")),
        ("t + INTERVAL '1 month 2 days 3 hours'", format!("(({})::TIMESTAMP + INTERVAL '2 days')::TIMESTAMPTZ + INTERVAL '3 hours'", later("INTERVAL '1 month'"))), ("t - INTERVAL '1 year 1 hour'", later("INTERVAL '-1 year'") + " - INTERVAL '1 hour'"),
        ("t + INTERVAL (n) DAY", format!("CASE WHEN n = 0 THEN t ELSE {} END", later("INTERVAL (n) DAY"))), ("t + INTERVAL (n) MONTH", format!("CASE WHEN n = 0 THEN t ELSE {} END", later("INTERVAL (n) MONTH"))),
        ("t + INTERVAL '1 day' > u", later("INTERVAL '1 day'") + " > u"), ("t - INTERVAL '1 day' < l", later("INTERVAL '-1 day'") + " < l"),
    ] {
        all.push((ours.into(), theirs));
    }
    all.extend([("t", "u"), ("t", "l"), ("l", "t"), ("t", "d"), ("d", "t")].map(|(end, start)| (format!("{end} - {start}"), passed_in_duckdb(end, start))));
    all.push(("t - u > INTERVAL '1 day'".into(), format!("{} > INTERVAL '1 day'", passed_in_duckdb("t", "u"))));
    all.push(("t + (u - t)".into(), "CASE WHEN t IS NOT NULL THEN u END".into()));
    compare(&all, 2);
}

#[test]
fn parts() {
    let mut all: Vec<String> = vec![];
    for part in ["century", "decade", "year", "isoyear", "quarter", "month", "week", "day", "dow", "isodow", "doy", "hour", "minute", "second", "millisecond", "microsecond", "epoch", "timezone", "timezone_hour", "timezone_minute"] {
        all.push(format!("extract({part} FROM t)"));
    }
    all.extend(["year(t)", "epoch(t)", "epoch_us(t)", "dayname(t)", "monthname(t)", "last_day(t)", "hour(t) * 60 + minute(t)"].map(String::from));
    all.extend(["%Y-%m-%d", "%Y-%m-%d %H:%M:%S.%f", "%-I %p", "%a, %d %b %Y", "%G-W%V-%u", "%H:%M %z", "%Z"].map(|format| format!("strftime(t, '{format}')")));
    let mut all = same(all);
    // The start of a quarter is an hour too late in DuckDB if the clock skips midnight on the day itself.
    all.extend(["decade", "year", "quarter", "month", "week", "day"].map(|part| (format!("date_trunc('{part}', t)"), format!("date_trunc('{part}', t::TIMESTAMP)::TIMESTAMPTZ"))));
    for (part, unit) in [("hour", HOUR), ("minute", MINUTE), ("second", MINUTE / 60), ("millisecond", 1000), ("microsecond", 1)] {
        all.push((format!("date_trunc('{part}', t)"), start_in_duckdb("t", unit)));
    }
    compare(&all, 3);
}

#[test]
fn differences_and_buckets() {
    let mut all: Vec<(String, String)> = vec![];
    // With a time zone, DuckDB leaves out one of them if the first and the last one start with different offsets, and `date_sub` ignores microseconds.
    for part in ["year", "quarter", "month", "week", "day"] {
        all.push((format!("date_diff('{part}', t, u)"), format!("date_diff('{part}', t::TIMESTAMP, u::TIMESTAMP)")));
        all.push((format!("date_diff('{part}', l, t)"), format!("date_diff('{part}', l::TIMESTAMPTZ::TIMESTAMP, t::TIMESTAMP)")));
        all.push((format!("date_sub('{part}', t, u)"), format!("date_sub('{part}', t::TIMESTAMP, u::TIMESTAMP)")));
    }
    for part in ["hour", "minute", "second", "microsecond"] {
        all.push((format!("date_sub('{part}', t, u)"), format!("date_sub('{part}', t AT TIME ZONE 'UTC', u AT TIME ZONE 'UTC')")));
    }
    all.extend(["year", "month", "day", "hour"].map(|part| (format!("extract({part} FROM age(t, u))"), format!("extract({part} FROM age(t::TIMESTAMP, u::TIMESTAMP))"))));
    for (part, unit) in [("hour", HOUR), ("minute", MINUTE)] {
        all.push((format!("date_diff('{part}', t, u)"), format!("(epoch_us({}) - epoch_us({})) // {unit}", start_in_duckdb("u", unit), start_in_duckdb("t", unit))));
    }
    // Without a zone, everything is in UTC, whatever the zone of the session is.
    let widths = ["1 day", "3 days", "2 weeks", "1 month", "1 quarter", "1 year", "15 minutes", "1 minute", "1 hour", "6 hours", "7 hours"];
    all.extend(widths.map(|width| format!("time_bucket(INTERVAL '{width}', t)")).map(|expr| (expr.clone(), expr)));
    for origin in ["TIMESTAMPTZ '2009-03-04 05:06:07'", "TIMESTAMPTZ '2012-07-01 00:00:00+00'"] {
        all.extend(["1 day", "1 week", "5 hours", "2 months"].map(|width| format!("time_bucket(INTERVAL '{width}', t, {origin})")).map(|expr| (expr.clone(), expr)));
    }
    all.push(("time_bucket(INTERVAL '1 day', t, INTERVAL '6 hours')".into(), "time_bucket(INTERVAL '1 day', t, INTERVAL '6 hours')".into()));
    all.push(("date_bin(INTERVAL '1 day', t)".into(), "time_bucket(INTERVAL '1 day', t, TIMESTAMPTZ '1970-01-01 00:00:00+00')".into()));
    // With a zone, by its local time.
    all.extend(["1 day", "2 weeks", "1 month"].map(|width| format!("time_bucket(INTERVAL '{width}', t, 'Asia/Kolkata')")).map(|expr| (expr.clone(), expr)));
    for width in ["1 day", "3 days", "2 weeks", "1 month", "1 quarter", "1 year"] {
        all.push((format!("time_bucket(INTERVAL '{width}', t, 'America/New_York')"), format!("time_bucket(INTERVAL '{width}', t AT TIME ZONE 'America/New_York') AT TIME ZONE 'America/New_York'")));
    }
    compare(&all, 4);
}

/// Constants next to moments, which are read in the zone of the session.
#[test]
fn constants() {
    let mut all = vec![];
    for op in ["=", "<", "<=", ">", ">=", "<>"] {
        for constant in ["'2010-06-15 12:00:00'", "'2010-03-28 02:30:00'", "'2010-10-31 02:30:00'", "'2010-06-15 12:00:00+02'", "DATE '2010-06-15'", "TIMESTAMP '2010-03-28 02:30:00'", "TIMESTAMPTZ '2010-10-31 00:30:00+00'"] {
            all.push(format!("t {op} {constant}"));
            all.push(format!("{constant} {op} t"));
        }
        all.push(format!("l {op} TIMESTAMPTZ '2010-10-31 00:30:00+00'"));
        all.push(format!("d {op} TIMESTAMPTZ '2010-06-14 22:00:00+00'"));
        all.push(format!("t::DATE {op} DATE '2010-10-31'"));
        all.push(format!("t::TIMESTAMP {op} TIMESTAMP '2010-10-31 02:15:00'"));
    }
    all.extend(["t IN ('2010-06-15 12:00:00', '2010-06-15')", "t IN (TIMESTAMP '2010-06-15 12:00:00', DATE '2010-06-15', TIMESTAMPTZ '2010-06-15 12:00:00+00')", "t NOT IN (u, '2010-06-15')", "t::DATE IN (DATE '2010-10-31', DATE '2010-06-15')"].map(String::from));
    compare(&same(all), 5);
}

/// Queries over a table whose moments and local times are often the same ones.
#[test]
fn with_and_without_a_zone() {
    let queries = [
        "SELECT count(*), min(x.t), max(y.l) FROM t AS x JOIN t AS y ON x.t = y.l",
        "SELECT count(*), min(x.t), max(y.l) FROM t AS x JOIN t AS y ON y.l = x.t AND x.n = y.n",
        "SELECT count(*) FROM t AS x JOIN t AS y ON x.t = y.u",
        "SELECT count(*), max(x.t) FROM t AS x JOIN t AS y ON x.t::DATE = y.d WHERE y.n = 1",
        "SELECT count(*), max(x.t) FROM t AS x LEFT JOIN t AS y ON x.t = y.d::TIMESTAMPTZ",
        "SELECT count(*) FROM t WHERE t IN (SELECT l FROM t WHERE n > 0)",
        "SELECT count(*) FROM t AS x WHERE NOT EXISTS (SELECT * FROM t AS y WHERE y.l = x.t)",
        "SELECT count(*) FROM t AS x JOIN t AS y ON x.t BETWEEN y.l AND y.l + INTERVAL '1 hour' WHERE x.n = 1 AND y.n = 2",
        // Several local times can be the same moment, so this only asks for that.
        "SELECT x.t, y.l::TIMESTAMPTZ FROM t AS x ASOF JOIN t AS y ON x.t >= y.l",
        "SELECT x.t, y.l::TIMESTAMPTZ FROM t AS x ASOF LEFT JOIN t AS y ON x.n = y.n AND x.t < y.l",
        "SELECT x.l, y.t FROM t AS x ASOF JOIN t AS y ON x.n = y.n AND x.l > y.t",
        "SELECT x.t, (SELECT max(y.l::TIMESTAMPTZ) FROM t AS y WHERE y.n = x.n AND y.l <= x.t) FROM t AS x",
        "SELECT t FROM t UNION SELECT l FROM t",
        "SELECT l FROM t UNION SELECT t FROM t",
        "SELECT t FROM t UNION ALL SELECT d FROM t",
        "SELECT t FROM t INTERSECT SELECT l FROM t",
        "SELECT l FROM t EXCEPT SELECT t FROM t",
        "SELECT DISTINCT t FROM t",
        "SELECT DISTINCT t::TIMESTAMP FROM t",
        "SELECT n, count(DISTINCT t), count(DISTINCT t::TIMESTAMP), count(DISTINCT t::DATE) FROM t GROUP BY n",
        "SELECT n, min(t), max(t), min(l), max(t)::VARCHAR, median(t) FROM t GROUP BY n",
        "SELECT n, quantile_disc(t, 0.3), quantile_disc(t::DATE, 0.5), max(t) FILTER (WHERE t < l), max(COLUMNS('^[tu]$')) FROM t GROUP BY n",
        "SELECT n, string_agg(t::VARCHAR, ', ' ORDER BY t), list(t ORDER BY t)::VARCHAR FROM t WHERE t IS NOT NULL GROUP BY n",
        "SELECT t, lag(t) OVER (ORDER BY t, u, l, d, n), t - lag(t) OVER (ORDER BY t, u, l, d, n) FROM t",
        "SELECT t, count(*) OVER (ORDER BY t RANGE BETWEEN INTERVAL '2 hours' PRECEDING AND CURRENT ROW) FROM t WHERE t IS NOT NULL",
        "SELECT t::DATE AS day, count(*), min(t), max(t) FROM t GROUP BY day HAVING max(t) > '2000-01-01'",
        "SELECT * FROM (SELECT t FROM t UNION ALL SELECT l FROM t) AS x WHERE t > '2010-01-01' AND t < TIMESTAMP '2012-01-01'",
    ];
    for (number, name) in ZONES.into_iter().enumerate() {
        for (around, rows) in [(Around::Years, 1000), (Around::Change, 300)] {
            let zone = zone(name);
            let columns = columns(zone, around, rows, 60 + number as u64);
            let directory = Directory::new(&format!("zones-both-{number}-{rows}"));
            let setup = format!("SET TimeZone = '{name}';\n{}", create_table(&columns, &directory.0));
            let mut engine = engine_in(zone);
            engine.add("t", table(&columns));
            // It takes the local times of a subquery for some in UTC.
            let theirs = queries.map(|query| query.replace("t - lag(t)", "(t AT TIME ZONE 'UTC') - lag(t AT TIME ZONE 'UTC')").replace("IN (SELECT l", "IN (SELECT l::TIMESTAMPTZ")
                // Ours is always rounded down.
                .replace("median(t)", "make_timestamptz(floor(median(epoch_us(t)::DECIMAL(38, 1)))::BIGINT)"));
            for (query, expected) in queries.iter().zip(expected(&setup, &theirs)) {
                let result = engine.query(query).unwrap_or_else(|error| panic!("{query} in {name}: {error}"));
                check_any_order(&format!("{query} -- in {name}, {around:?}"), &result, &expected);
            }
        }
    }
}

/// With a row for each half hour, there are 48 of them on most days, but not where the clocks change.
#[test]
fn days_of_other_lengths() {
    for name in ZONES {
        let zone = zone(name);
        let start = compiler::days(2010, 1, 1) * DAY;
        let times: Vec<i64> = (0..48 * 365 * 3).map(|i| start + i * 30 * MINUTE).collect();
        let mut engine = engine_in(zone);
        engine.add("t", MemoryTable::new(vec![("t".into(), MemoryColumn::typed(Type::TimestampTz(zone), &times))]));
        let setup = format!("SET TimeZone = '{name}';\nCREATE TABLE t AS SELECT to_timestamp(1262304000 + 1800 * range) AS t FROM range({});\n", times.len());
        let queries = [
            "SELECT t::DATE, count(*), min(t), max(t) FROM t GROUP BY 1", "SELECT date_trunc('day', t), count(*), min(t), max(t) FROM t GROUP BY 1", "SELECT date_trunc('month', t), count(*), max(t) - min(t) FROM t GROUP BY 1",
            "SELECT extract(hour FROM t), count(*) FROM t GROUP BY 1", "SELECT count(*), min(c), max(c) FROM (SELECT t::DATE, count(*) AS c FROM t GROUP BY 1)",
        ].map(String::from);
        let theirs = queries.clone().map(|query| query.replace("max(t) - min(t)", "max(t AT TIME ZONE 'UTC') - min(t AT TIME ZONE 'UTC')"));
        for (query, expected) in queries.iter().zip(expected(&setup, &theirs)) {
            check_any_order(&format!("{query} -- in {name}"), &engine.query(query).unwrap(), &expected);
        }
        if name == "Europe/Warsaw" {
            let counts = engine.query("SELECT DISTINCT count(*) FROM t GROUP BY t::DATE").unwrap();
            let counts: BTreeSet<String> = counts.rows.iter().map(|mut row| row.next().unwrap().unwrap().to_string()).collect();
            // The first and the last day are cut off.
            assert_eq!(counts, ["2", "46", "48", "50"].map(String::from).into());
        }
    }
}

const OPS: [(Comparison, &str); 6] = [(Comparison::Eq, "="), (Comparison::Ne, "<>"), (Comparison::Lt, "<"), (Comparison::Le, "<="), (Comparison::Gt, ">"), (Comparison::Ge, ">=")];

/// Filters whose constants are close to a change, over files where the statistics rule out row groups. What they should return is found out for each row, without any plan.
#[test]
fn filters_around_changes() {
    let mut random = Random(7);
    for (number, name) in ZONES.into_iter().enumerate() {
        let zone = zone(name);
        let mut all = changes(zone, 2004..2020);
        if all.is_empty() {
            all.push(compiler::days(2010, 6, 15) * DAY);
        }
        all.truncate(12);
        // Sorted, with some days around each change.
        let times: Vec<i64> = all.iter().flat_map(|change| (-200..200).map(move |i| change + i * 10 * MINUTE)).collect();
        let locals: Vec<i64> = all.iter().flat_map(|change| (-200..200).map(move |i| local(*change, zone) + i * 10 * MINUTE)).collect();
        let some = |values: &[i64]| values.iter().map(|value| Some(*value)).collect::<Vec<_>>();
        let columns = [
            TestColumn::new("t", Type::TimestampTz(zone), some(&times), false), TestColumn::new("l", Type::Timestamp, some(&locals), false), TestColumn::new("v", Type::Int64, (0..times.len() as i64).map(Some).collect(), false),
        ];
        let mut in_memory = engine_in(zone);
        in_memory.add("t", table(&columns));
        let mut engines = vec![in_memory];
        for part in 0..3 {
            // Files with a few row groups each.
            let files = (0..times.len()).step_by(150).map(|start| {
                let file = write(&columns, start..(start + 150).min(times.len()), Contents::Same, &mut random);
                Arc::new(InMemory(Arc::new(file.bytes))) as Arc<dyn runtime::Storage>
            }).collect();
            let mut engine = make_engine(Options { time_zone: zone, enough_known: if part == 0 { 0 } else { 500_000 }, ..options() });
            engine.add("t", engine.open_storage("parquet", files).unwrap());
            engines.push(engine);
        }
        let (times, locals) = (&times, &locals);
        let start_of = |time: i64, unit: i64| time - local(time, zone).rem_euclid(unit);
        let day = |time: i64| local(time, zone).div_euclid(DAY);
        for round in 0..500 {
            let (op, sign) = *random.pick(&OPS);
            // A constant that some rows have exactly, or one just next to it.
            let time = random.pick(&all) + (random.below(60) as i64 - 30) * 10 * MINUTE + *random.pick(&[0, 0, 0, 1, -1]);
            let is = |value: i64, constant: i64| op.holds(value, constant);
            let printed = |time: i64, ty: Type| constant(time, ty);
            let (moment_text, local_text) = (printed(time, Type::TimestampTz(zone)), printed(local(time, zone), Type::Timestamp));
            let (midnight, hour) = (moment(day(time) * DAY, zone), start_of(time, HOUR));
            type Check<'a> = Box<dyn Fn(usize) -> bool + 'a>;
            let (filter, check): (String, Check) = match round % 11 {
                0 => (format!("t::TIMESTAMP {sign} {local_text}"), Box::new(|row| is(local(times[row], zone), local(time, zone)))),
                1 => (format!("l {sign} {moment_text}"), Box::new(|row| is(moment(locals[row], zone), time))),
                2 => (format!("t {sign} {local_text}"), Box::new(|row| is(times[row], moment(local(time, zone), zone)))),
                3 => (format!("date_trunc('hour', t) {sign} {}", printed(hour, Type::TimestampTz(zone))), Box::new(|row| is(start_of(times[row], HOUR), hour))),
                4 => (format!("t::DATE {sign} {}", printed(day(time), Type::Date)), Box::new(|row| is(day(times[row]), day(time)))),
                5 => (format!("date_trunc('day', t) {sign} {}", printed(midnight, Type::TimestampTz(zone))), Box::new(|row| is(moment(day(times[row]) * DAY, zone), midnight))),
                6 => (format!("t + INTERVAL '1 day' {sign} {moment_text}"), Box::new(|row| is(moment(local(times[row], zone) + DAY, zone), time))),
                7 => (format!("time_bucket(INTERVAL '15 minutes', t) {sign} {}", printed(start_of(time, 15 * MINUTE), Type::TimestampTz(zone))), Box::new(|row| is(start_of(times[row], 15 * MINUTE), start_of(time, 15 * MINUTE)))),
                8 => {
                    let new_york = Zone::named("America/New_York").unwrap();
                    (format!("t AT TIME ZONE 'America/New_York' {sign} {}", printed(local(time, new_york), Type::Timestamp)), Box::new(move |row| is(local(times[row], new_york), local(time, new_york))))
                }
                9 => (format!("date_diff('day', t, {moment_text}) {sign} 1"), Box::new(|row| is(day(time) - day(times[row]), 1))),
                _ => (format!("{moment_text} - t {sign} INTERVAL '90 minutes'"), Box::new(|row| is(time - times[row], 90 * MINUTE))),
            };
            let rows: Vec<usize> = (0..times.len()).filter(|row| check(*row)).collect();
            let sum: usize = rows.iter().sum();
            let expected = vec![vec![Some(Cell::Number(rows.len() as i128)), (!rows.is_empty()).then_some(Cell::Number(sum as i128))]];
            let engine = &engines[(round + number) % engines.len()];
            for sql in [format!("SELECT count(*), sum(v) FROM t WHERE {filter}"), format!("SELECT count(*), sum(v) FROM (SELECT v, {filter} AS x FROM t) WHERE x")] {
                check_any_order(&format!("{sql} -- in {name}"), &engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}")), &expected);
            }
            // How many there are can also be known without reading any.
            let sql = format!("SELECT count(*) FROM t WHERE NOT ({filter})");
            check_any_order(&format!("{sql} -- in {name}"), &engine.query(&sql).unwrap(), &[vec![Some(Cell::Number((times.len() - rows.len()) as i128))]]);
        }
    }
}

fn values(engine: &Engine, sql: &str) -> Result<String, Error> {
    let result = engine.query(sql)?;
    let rows: Vec<String> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join("|")).collect();
    Ok(rows.join("; "))
}

/// Values that DuckDB has in another way, or that are easier to check like this. PostgreSQL returns the same for those that it has.
/// `generate_series` around the days on which clocks change. At midnight in Brazil, and at 2:00 or 3:00 in Poland. Each value comes from the one before.
#[test]
fn series() {
    for (name, starts) in [
        ("America/Sao_Paulo", ["2017-10-10 00:00", "2017-10-14 00:30", "2018-02-10 12:00", "2017-07-15 00:00", "2017-10-15 01:00"]),
        ("Europe/Warsaw", ["2024-03-28 02:30", "2024-03-30 12:00", "2024-10-25 00:00", "2023-12-31 02:15", "2024-01-31 02:30"]),
        ("Asia/Kathmandu", ["1985-12-31 00:00", "1985-12-31 00:10", "1985-11-30 00:05", "2024-01-31 00:00", "1985-12-30 23:59"]),
    ] {
        let mut queries = vec![];
        for start in starts {
            for step in ["1 day", "2 days", "1 week", "1 month", "1 month 1 day", "1 day 5 hours", "3 months", "36 hours", "-1 day", "-1 month"] {
                for function in ["generate_series", "range"] {
                    let (first, last) = (format!("TIMESTAMPTZ '{start}'"), format!("(TIMESTAMPTZ '{start}' + 9 * INTERVAL '{step}')"));
                    queries.push(format!("SELECT x FROM {function}({first}, {last}, INTERVAL '{step}') AS t(x)"));
                    queries.push(format!("SELECT unnest({function}(s, s + 9 * INTERVAL '{step}', INTERVAL '{step}')) AS x FROM (SELECT {first} + n * INTERVAL '1 day' AS s FROM (VALUES (0), (1)) AS t(n)) AS t"));
                }
            }
        }
        let engine = engine_in(zone(name));
        for (query, expected) in queries.iter().zip(expected(&format!("SET TimeZone = '{name}';\n"), &queries)) {
            check_any_order(&format!("{query} -- in {name}"), &engine.query(query).unwrap_or_else(|error| panic!("{query} in {name}: {error}")), &expected);
        }
    }
}

/// A session whose zone is an offset, which never changes.
#[test]
fn offsets() {
    for (name, offset) in [("UTC+2", "+02"), ("-05:30", "-05:30"), ("+0545", "+05:45")] {
        let engine = engine_in(zone(name));
        let query = "SELECT TIMESTAMPTZ '2024-07-01 12:00:00', strftime(TIMESTAMPTZ '2024-07-01 12:00', '%H:%M %z'), extract(timezone FROM TIMESTAMPTZ '2024-07-01 12:00') = extract(epoch FROM TIMESTAMP '2024-07-01 12:00') - extract(epoch FROM TIMESTAMPTZ '2024-07-01 12:00')";
        assert_eq!(values(&engine, query).unwrap(), format!("2024-07-01 12:00:00{offset}|12:00 {offset}|true"), "{name}");
    }
}

#[test]
fn single_values() {
    let engine = engine_in(zone("Europe/Warsaw"));
    for (sql, expected) in [
        ("TIMESTAMPTZ '2024-07-01 12:00', TIMESTAMPTZ '2024-01-01 12:00', TIMESTAMP WITH TIME ZONE '2024-07-01 12:00+00', '2024-07-01 12:00 America/New_York'::TIMESTAMPTZ", "2024-07-01 12:00:00+02|2024-01-01 12:00:00+01|2024-07-01 14:00:00+02|2024-07-01 18:00:00+02"),
        // Once there's no such time, and once it's there twice.
        ("TIMESTAMPTZ '2024-03-31 02:30', TIMESTAMPTZ '2024-10-27 02:30', TIMESTAMPTZ '2024-10-27 02:30+02'", "2024-03-31 03:30:00+02|2024-10-27 02:30:00+01|2024-10-27 02:30:00+02"),
        ("TIMESTAMPTZ '2024-10-26 02:30' + INTERVAL '1 day', TIMESTAMPTZ '2024-10-27 02:30+02' + INTERVAL '0 days', TIMESTAMPTZ '2024-10-27 02:30+02' + 0 * INTERVAL '1 day', TIMESTAMPTZ '2024-10-27 02:30+02' + INTERVAL '1 month'", "2024-10-27 02:30:00+01|2024-10-27 02:30:00+02|2024-10-27 02:30:00+02|2024-11-27 02:30:00+01"),
        // After the months, there's no such time, so the days go on from 03:30, as in PostgreSQL and DuckDB.
        ("TIMESTAMPTZ '2023-12-31 02:30' + INTERVAL '3 months 2 days', TIMESTAMPTZ '2024-05-01 02:30' - INTERVAL '1 month 1 day', TIMESTAMPTZ '2024-04-30 02:30' + INTERVAL '-1 month 1 day'", "2024-04-02 03:30:00+02|2024-03-31 03:30:00+02|2024-03-31 03:30:00+02"),
        ("date_trunc('hour', TIMESTAMPTZ '2024-10-27 00:30+00'), date_trunc('hour', TIMESTAMPTZ '2024-10-27 01:30+00'), date_trunc('day', TIMESTAMPTZ '2024-10-27 12:00')", "2024-10-27 02:00:00+02|2024-10-27 02:00:00+01|2024-10-27 00:00:00+02"),
        ("date_trunc('day', TIMESTAMPTZ '2024-07-01 23:30+00', 'America/New_York')", "2024-07-01 06:00:00+02"),
        ("TIMESTAMPTZ '1850-01-01 00:00+00', TIMESTAMPTZ '1900-01-01 00:00+00', TIMESTAMPTZ '2500-07-01 12:00', TIMESTAMPTZ '9999-07-01 12:00', TIMESTAMPTZ '9999-01-01 12:00'", "1850-01-01 01:24:00+01:24|1900-01-01 01:24:00+01:24|2500-07-01 12:00:00+02|9999-07-01 12:00:00+02|9999-01-01 12:00:00+01"),
        ("DATE '2024-07-01' AT TIME ZONE 'America/New_York', TIMESTAMP '2024-07-01 12:00' AT TIME ZONE 'america/new_york', TIMESTAMPTZ '2024-07-01 12:00' AT TIME ZONE 'UTC'", "2024-07-01 06:00:00+02|2024-07-01 18:00:00+02|2024-07-01 10:00:00"),
        // A plus is ahead of UTC, but it's the other way around in these names.
        ("TIMESTAMPTZ '2024-07-01 12:00+00' AT TIME ZONE '+02:00', TIMESTAMPTZ '2024-07-01 12:00+00' AT TIME ZONE 'UTC-5', TIMESTAMP '2024-07-01 12:00' AT TIME ZONE 'GMT+05:30', TIMESTAMPTZ '2024-07-01 12:00+00' AT TIME ZONE 'Etc/GMT-2'", "2024-07-01 14:00:00|2024-07-01 07:00:00|2024-07-01 08:30:00+02|2024-07-01 14:00:00"),
        ("'2024-07-01 12:00 UTC+3'::TIMESTAMPTZ, date_trunc('day', TIMESTAMPTZ '2024-07-01 23:00+00', '+02:00'), strptime('2024-07-01 12:00 UTC+03:00', '%Y-%m-%d %H:%M %Z'), strptime('2024-07-01 12:00 +03:00', '%Y-%m-%d %H:%M %Z')", "2024-07-01 11:00:00+02|2024-07-02 00:00:00+02|2024-07-01 11:00:00+02|2024-07-01 11:00:00+02"),
        ("to_timestamp(1719835200), to_timestamp(1719835200.5), to_timestamp(-0.0000014), to_timestamp(NULL)", "2024-07-01 14:00:00+02|2024-07-01 14:00:00.5+02|1970-01-01 00:59:59.999999+01|NULL"),
        ("make_timestamptz(2024, 7, 1, 12, 30, 1.5), make_timestamptz(2024, 7, 1, 12, 30, 0, 'Asia/Kathmandu')", "2024-07-01 12:30:01.5+02|2024-07-01 08:45:00+02"),
        ("TIMESTAMPTZ_NS '2024-07-01 12:00:00.123456789', TIMESTAMPTZ '2024-07-01 12:00:00.123456789+00', TIMESTAMPTZ_NS '2024-07-01 12:00:00.5'::TIMESTAMP", "2024-07-01 12:00:00.123456789+02|2024-07-01 14:00:00.123456789+02|2024-07-01 12:00:00.5"),
        ("TIMESTAMPTZ '2024-07-01 23:30+00'::TIME, TIMESTAMPTZ_NS '2024-01-01 23:30:00.123456789+00'::TIME, TIMESTAMPTZ '2024-10-27 12:00' + TIME '01:00', TIMESTAMPTZ '2024-07-01 12:00' - TIME '13:00'", "01:30:00|00:30:00.123456|2024-10-27 13:00:00+01|2024-06-30 23:00:00+02"),
        ("ARRAY[TIMESTAMPTZ '2024-07-01 12:00+00'], TIMESTAMPTZ '2024-07-01 12:00' || '!'", "['2024-07-01 14:00:00+02']|2024-07-01 12:00:00+02!"),
        ("now()::DATE = current_date, now() - current_timestamp, now() > TIMESTAMP '2024-01-01', localtimestamp = now()::TIMESTAMP, now() AT TIME ZONE 'UTC' < localtimestamp", "true|00:00:00|true|true|true"),
        ("date_diff('hour', TIMESTAMPTZ '2024-10-27 00:00', TIMESTAMPTZ '2024-10-28 00:00'), date_sub('day', TIMESTAMPTZ '2024-10-26 12:00', TIMESTAMPTZ '2024-10-27 11:59'), TIMESTAMPTZ '2024-10-28' - TIMESTAMPTZ '2024-10-27'", "25|0|1 day 01:00:00"),
        ("strftime(TIMESTAMPTZ '2024-07-01 12:00', '%H:%M %z %Z'), strftime(TIMESTAMP '2024-07-01 12:00', '%H:%M %z%Z')", "12:00 +02 Europe/Warsaw|12:00 +00"),
        ("NULL::TIMESTAMPTZ, NULL::TIMESTAMPTZ AT TIME ZONE 'UTC', NULL AT TIME ZONE 'UTC', extract(timezone FROM NULL::TIMESTAMPTZ), TIMESTAMPTZ '2024-07-01' > NULL", "NULL|NULL|NULL|NULL|NULL"),
        ("('{\"t\": \"2024-07-01T12:00:00Z\"}'::JSON->>'t')::TIMESTAMPTZ, ('{\"t\": \"2024-07-01 12:00\"}'::JSON->'t')::TIMESTAMPTZ, '{\"t\": \"2024-07-01 12:00\"}'::JSON->'t' = TIMESTAMPTZ '2024-07-01 10:00+00'", "2024-07-01 14:00:00+02|2024-07-01 12:00:00+02|true"),
        ("t FROM (SELECT TIMESTAMPTZ '2024-07-01 12:00' AS t UNION ALL SELECT DATE '2024-07-02') AS x ORDER BY t", "2024-07-01 12:00:00+02; 2024-07-02 00:00:00+02"),
        ("time_bucket(INTERVAL '1 day', TIMESTAMPTZ '2024-07-01 01:00'), time_bucket(INTERVAL '4 hours', TIMESTAMPTZ '2024-10-27 02:30+02'), date_bin(INTERVAL '1 day', TIMESTAMPTZ '2024-07-01 01:00')", "2024-06-30 02:00:00+02|2024-10-27 02:00:00+02|2024-06-30 02:00:00+02"),
        ("time_bucket(INTERVAL '1 day', TIMESTAMPTZ '2024-07-01 12:00', 'America/New_York'), time_bucket(INTERVAL '1 day', TIMESTAMPTZ '2024-07-01 12:00', '2024-06-01 06:00')", "2024-07-01 06:00:00+02|2024-07-01 06:00:00+02"),
    ] {
        assert_eq!(values(&engine, &format!("SELECT {sql}")).unwrap_or_else(|error| panic!("{sql}: {error}")), expected, "{sql}");
    }
    let mut engine = engine;
    engine.add("flags", MemoryTable::new(vec![("b".into(), MemoryColumn::typed(Type::Boolean, &[0, 1])), ("x".into(), MemoryColumn::nullable(Type::Int32, &[None, Some(1)]))]));
    for days in ["(NOT b)::INTEGER", "CASE WHEN x IS NULL THEN 1 ELSE 0 END"] {
        let sql = format!("SELECT TIMESTAMPTZ '2024-07-01 12:00' + INTERVAL ({days}) DAY FROM flags");
        assert_eq!(values(&engine, &sql).unwrap(), "2024-07-02 12:00:00+02; 2024-07-01 12:00:00+02", "{sql}");
    }
    engine.add("t", MemoryTable::new(vec![("t".into(), MemoryColumn::typed(Type::TimestampTz(zone("Europe/Warsaw")), &[0, 1])), ("s".into(), MemoryColumn::text(&[Some("UTC"), None]))]));
    for sql in [
        "'2024-07-01 12:00' AT TIME ZONE 'UTC'", "t AT TIME ZONE 'Nowhere/City' FROM t", "t AT TIME ZONE '+25:00' FROM t", "t AT TIME ZONE 'UTC+2:3' FROM t", "t AT TIME ZONE '../zoneinfo/UTC' FROM t", "t AT TIME ZONE s FROM t", "t + 1 FROM t", "t + t FROM t",
        "count(*) OVER (ORDER BY t RANGE INTERVAL '1 day' PRECEDING) FROM t", "t = 5 FROM t", "sum(t) FROM t",
    ] {
        let result = values(&engine, &format!("SELECT {sql}"));
        assert!(matches!(result, Err(Error::Compiler(compiler::Error::Unsupported(_)))), "{sql}: {result:?}");
    }
    assert!(matches!(values(&engine, "SELECT TIMESTAMPTZ '2024-07-01 12:00 Nowhere/City'"), Err(Error::Compiler(compiler::Error::NotConverted(_)))));
}

/// CSV and JSON files in which some values say how far they are from UTC. All others in the same column are in local time.
#[test]
fn lines_with_zones() {
    let rows = [
        ["2024-07-01T12:00:00Z", "2024-07-01 12:00:00", "2024-07-01 12:00:00+02", "2024-07-01 12:00:00", "2024-07-01"],
        ["2024-01-01T12:00:00.5Z", "2024-01-01 12:00:00", "2024-01-01 12:00:00", "2024-10-27 02:30:00", "2024-07-01T10:00:00Z"],
        ["1969-12-31T23:59:59Z", "2024-10-27 02:30:00", "2024-10-27 02:30:00", "2024-03-31 02:30:00.123456", "2024-10-27"],
        ["2024-10-27T00:30:00-05:00", "2024-03-31 02:30:00", "2024-03-31 02:30:00", "2024-01-01 12:00:00", "2024-03-31"],
    ];
    let names = ["a", "b", "c", "d", "e"];
    let csv = format!("{}\n{}\n", names.join(","), rows.map(|row| row.join(",")).join("\n"));
    let json: String = rows.iter().map(|row| format!("{{{}}}\n", names.iter().zip(row).map(|(name, value)| format!("\"{name}\": \"{value}\"")).collect::<Vec<_>>().join(", "))).collect();
    let directory = Directory::new("lines-with-zones");
    let path = directory.0.join("t.csv");
    std::fs::write(&path, &csv).unwrap();
    for name in ["Europe/Warsaw", "Asia/Kathmandu", "UTC"] {
        let setup = format!("SET TimeZone = '{name}';\nCREATE VIEW t AS SELECT * FROM read_csv('{}');\n", path.display());
        let queries = ["SELECT a, b, c, d, e FROM t", "SELECT a::DATE, count(*), min(c), max(e) FROM t GROUP BY 1", "SELECT a, b FROM t WHERE a > '2024-01-01' AND b < '2024-10-01'", "SELECT count(*) FROM t WHERE c = b"].map(String::from);
        // Dates and moments in the same column are text there.
        let theirs = queries.clone().map(|query| query.replace(" e FROM", " e::TIMESTAMPTZ FROM").replace("max(e)", "max(e::TIMESTAMPTZ)"));
        let expected = expected(&setup, &theirs);
        for (format, text) in [(LineFormat::Csv { delimiter: None }, &csv), (LineFormat::Json, &json)] {
            let mut engine = engine_in(zone(name));
            let file = InMemory(Arc::new(text.as_bytes().to_vec()));
            engine.add("t", engine.open_lines(format, vec![Arc::new(file)]).unwrap());
            for (query, expected) in queries.iter().zip(&expected) {
                check_any_order(&format!("{query} -- in {name}, {format:?}"), &engine.query(query).unwrap(), expected);
            }
        }
    }
}

/// Files from DuckDB with both kinds, also with nanoseconds, in a session with another zone than the one that wrote them.
#[test]
fn files_with_zones() {
    let directory = Directory::new("files-with-zones");
    let path = directory.0.join("t.parquet");
    let rows = "SELECT TIMESTAMPTZ '2024-03-30 00:00+00' + to_minutes((7 * range)::INTEGER) AS t, t::TIMESTAMP AS l, t::TIMESTAMPTZ_NS AS n, range AS v FROM range(20 * 2048)";
    duckdb(&format!("SET TimeZone = 'America/New_York';\nCOPY ({rows}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 2048);\n", path.display()));
    for name in ZONES {
        let mut engine = engine_in(zone(name));
        engine.add("t", engine.open(&[&path]).unwrap());
        let queries = [
            "SELECT t, l, n, v FROM t WHERE v % 100 = 0", "SELECT t::DATE, count(*), min(t), max(n), min(l) FROM t GROUP BY 1", "SELECT count(*), sum(v) FROM t WHERE t >= '2024-04-01' AND t < '2024-05-01'", "SELECT count(*), sum(v) FROM t WHERE n >= DATE '2024-04-01' AND n < TIMESTAMP '2024-04-01 12:00:00'",
            "SELECT count(*), max(v) FROM t WHERE l < t", "SELECT count(*), max(v) FROM t WHERE n = t", "SELECT count(*), max(v) FROM t WHERE n > TIMESTAMPTZ '2024-05-01 12:00+00'", "SELECT extract(hour FROM n), count(*) FROM t GROUP BY 1", "SELECT max(v) FROM t WHERE date_trunc('month', t) = '2024-04-01'",
        ].map(String::from);
        let setup = format!("SET TimeZone = '{name}';\nCREATE VIEW t AS SELECT * FROM read_parquet('{}');\n", path.display());
        // Next to nanoseconds, it takes dates and local times for some in UTC.
        let theirs = queries.clone().map(|query| query.replace("n >= DATE", "n::TIMESTAMPTZ >= DATE").replace("n < TIMESTAMP", "n::TIMESTAMPTZ < TIMESTAMP"));
        for (query, expected) in queries.iter().zip(expected(&setup, &theirs)) {
            check_any_order(&format!("{query} -- in {name}"), &engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}")), &expected);
        }
    }
}
