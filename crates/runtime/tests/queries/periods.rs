//! Joins with several inequalities, such as periods that overlap, or the price that was valid at some time, compared with DuckDB.

use crate::{common::*, memory::table, orders::{random_rule, with_last}};
use compiler::DAY;
use runtime::{Engine, Filtering, GroupsFirst, JoinOptions, KeyFilters, MemoryColumn, MemoryTable, Options, Tables, Type, Value, Zone};
use std::collections::BTreeMap;

/// Engines that store different tables, and find matches in different ways.
fn engines(seed: u64) -> Vec<(String, Engine)> {
    let default = JoinOptions::default();
    let mut options = vec![
        ("default".to_string(), default.clone(), Filtering::Adaptive),
        ("always sorted".into(), JoinOptions { always_sorts: true, ..default.clone() }, Filtering::First),
        ("sorted by all threads".into(), JoinOptions { always_sorts: true, most_for_thread: 0, rule: random_rule(seed), ..default.clone() }, Filtering::AnyOrder),
        ("bad hashes".into(), JoinOptions { always_sorts: true, tables: Tables::Hashes, filters: KeyFilters::Always, hash_mask: 0xc000_0000_0000_001f, ..default.clone() }, Filtering::Together),
        ("groups first".into(), JoinOptions { always_sorts: true, tables: Tables::Bitmaps, groups_first: GroupsFirst::Always, sample_price: 0, ..default.clone() }, Filtering::First),
    ];
    options.extend((0..3).map(|last| (format!("table {last} comes last"), JoinOptions { rule: with_last(last), always_sorts: last < 2, ..default.clone() }, Filtering::Together)));
    options.extend((1..4).map(|i| (format!("random order {i}"), JoinOptions { rule: random_rule(seed + i), always_sorts: i < 3, ..default.clone() }, Filtering::First)));
    options.into_iter().map(|(name, joins, filtering)| (name, make_engine(Options { threads: 3, joins, filtering, time_zone: Zone::utc(), ..Default::default() }))).collect()
}

/// What can be compared with each other: when something starts, when it ends, and others.
const TIMES: [&[&str]; 6] = [&["text_from", "text_to"], &["t_from", "t_to", "u"], &["day_from", "time_from", "time_to"], &["f_from", "f_to", "small"], &["money_from", "money_to"], &["extreme", "t_from", "least"]];

/// A table with keys and periods. `id` is the number of the row.
fn random_table(rows: usize, keys: usize, random: &mut Random) -> Vec<TestColumn> {
    let has_nulls = random.below(3) == 0;
    let spread = *random.pick(&[3, 40, 1000, 50_000]);
    let key: Vec<i64> = (0..rows).map(|_| random.below(keys) as i64).collect();
    let mut from: Vec<i64> = (0..rows).map(|_| random.below(spread) as i64).collect();
    if random.below(2) == 0 {
        from.sort_unstable();
    }
    let mut to: Vec<i64> = match random.below(4) {
        // Each one ends when the next one with the same key starts.
        0 => {
            let mut starts: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
            key.iter().zip(&from).for_each(|(key, from)| starts.entry(*key).or_default().push(*from));
            starts.values_mut().for_each(|starts| starts.sort_unstable());
            key.iter().zip(&from).map(|(key, from)| starts[key].iter().copied().find(|start| start > from).unwrap_or(1 << 20)).collect()
        }
        // They can also end before they start.
        1 => from.iter().map(|_| random.below(spread) as i64).collect(),
        // Short ones, and long ones.
        2 => from.iter().map(|from| from + random.below(4) as i64).collect(),
        _ => from.iter().map(|from| from + random.below(spread) as i64).collect(),
    };
    if rows > 0 && random.below(3) == 0 {
        // A very long one.
        let row = random.below(rows);
        (from[row], to[row]) = (-5, 1 << 21);
    }
    let texts: Vec<String> = (0..keys).map(|key| if key % 2 == 0 { format!("k{key}") } else { format!("a key that doesn't fit into 16 bytes {key}") }).collect();
    // Dates that nobody has converted. Some have no end, and are written in several ways.
    let day = |day: i64| Value::new(day.clamp(-5, 1 << 21) + 10_000, Type::Date).to_string();
    let starts: Vec<String> = from.iter().map(|from| day(*from)).collect();
    let ends: Vec<String> = to.iter().map(|to| match random.below(20) { 0 => "9999-12-31".into(), 1 => "none".into(), 2 => String::new(), _ => day(*to) }).collect();
    let float = |number: i64| if number % 50 == 7 { [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0][number as usize % 4] } else { number as f64 / 2.0 };
    let mut column = |name: &str, ty: Type, texts: &[String], value: &mut dyn FnMut(usize, &mut Random) -> i64| {
        let values = (0..rows).map(|row| (!has_nulls || random.below(9) > 0).then(|| value(row, random))).collect();
        TestColumn { name: name.into(), ty, values, texts: texts.to_vec(), nullable: has_nulls }
    };
    let mut columns = vec![
        column("k", Type::Int32, &[], &mut |row, _| key[row]),
        // Mostly one of them, so that a single key has most of the rows.
        column("m", Type::Int64, &[], &mut |row, random| if random.below(4) > 0 { 7 } else { key[row] * 1_000_003 }),
        column("s", Type::Text, &texts, &mut |row, _| key[row]),
        column("u", Type::Int64, &[], &mut |_, random| random.below(spread) as i64),
        column("small", Type::Int32, &[], &mut |_, random| random.below(spread) as i64),
        column("t_from", Type::Int64, &[], &mut |row, _| from[row]),
        column("t_to", Type::Int64, &[], &mut |row, _| to[row]),
        column("day_from", Type::Date, &[], &mut |row, _| from[row] % 1000),
        column("text_from", Type::Text, &starts, &mut |row, _| row as i64),
        column("text_to", Type::Text, &ends, &mut |row, _| row as i64),
        column("time_from", Type::Timestamp, &[], &mut |row, _| from[row] * (DAY / 4)),
        column("time_to", Type::Timestamp, &[], &mut |row, _| to[row] * (DAY / 4)),
        column("f_from", Type::Float64, &[], &mut |row, _| float(from[row]).to_bits() as i64),
        column("f_to", Type::Float64, &[], &mut |row, _| float(to[row]).to_bits() as i64),
        column("money_from", Type::Decimal { digits: 15, scale: 2 }, &[], &mut |row, _| from[row] * 25),
        column("money_to", Type::Decimal { digits: 15, scale: 2 }, &[], &mut |row, _| to[row] * 25),
        column("extreme", Type::Int64, &[], &mut |_, random| *random.pick(&[i64::MIN, i64::MAX, i64::MIN + 1, i64::MAX - 1, 0, 5, 20])),
        column("least", Type::Int64, &[], &mut |_, random| *random.pick(&[i64::MIN, -3, 4, 11])),
    ];
    let ids = if random.below(2) == 0 { (0..rows as i64).collect::<Vec<_>>() } else { (0..rows as i64).map(|row| (row * 7919 + 3) % 100_003).collect() };
    columns.push(TestColumn::new("id", Type::Int64, ids.into_iter().map(Some).collect(), false));
    columns
}

/// A join of `a` and `b`, and now and then `c`. With large tables, those without a key only return totals, because nearly all pairs can match.
fn random_query(is_large: bool, random: &mut Random) -> String {
    let times = random.pick(&TIMES);
    let is_period = times.iter().any(|column| column.ends_with("to"));
    let has_offset = |column: &str| !matches!(column, "day_from" | "text_from" | "text_to" | "time_from" | "time_to" | "f_from" | "f_to" | "extreme" | "least");
    let value = |table: &str, column: &str, random: &mut Random| match random.below(8) {
        0 if has_offset(column) => format!("{table}.{column} + 1"),
        1 if has_offset(column) => format!("{table}.{column} - 2"),
        _ => format!("{table}.{column}"),
    };
    let ops = ["<", "<=", ">", ">="];
    let (from, to) = (times.iter().find(|column| column.ends_with("from")).unwrap_or(&times[0]), times.iter().find(|column| column.ends_with("to")).unwrap_or(&times[1]));
    let [first, second] = if is_period { [random.pick(&["<", "<="]), random.pick(&["<", "<="])] } else { [random.pick(&ops), random.pick(&ops)] };
    let mut conditions = match random.below(6) {
        // They overlap.
        0 | 1 => vec![format!("{} {first} {}", value("a", from, random), value("b", to, random)), format!("{} {second} {}", value("b", from, random), value("a", to, random))],
        // A point in a period. The value is the same in both conditions, so there's only one match if they never overlap.
        2 | 3 => {
            let point = value("a", random.pick(times), random);
            let end = value("b", to, random);
            let is_before_end = match random.below(4) {
                0 => format!("({end} IS NULL OR {point} {second} {end})"),
                1 => format!("({} {} {point} OR {end} IS NULL)", end, second.replace('<', ">")),
                _ => format!("{point} {second} {end}"),
            };
            let start = value("b", from, random);
            let is_after_start = if random.below(6) == 0 { format!("({start} IS NULL OR {start} {first} {point})") } else { format!("{start} {first} {point}") };
            vec![is_after_start, is_before_end]
        }
        4 => vec![format!("a.{from} {first} b.{from}"), format!("a.{to} {} b.{to}", random.pick(&ops))],
        _ => {
            let mut condition = || format!("{} {} {}", value("a", random.pick(times), random), random.pick(&ops), value("b", random.pick(times), random));
            vec![condition(), condition()]
        }
    };
    let keys = random.pick(&["", "", "a.k = b.k", "a.k = b.k", "a.k = b.k", "a.s = b.s", "a.m = b.m", "a.k = b.k AND a.s = b.s", "a.k IS NOT DISTINCT FROM b.k"]);
    let others = random.pick(&["", "", "", "a.id < b.id", "a.id < b.id", "a.id <> b.id", "a.u >= b.u", "b.u < 20", "a.id % 3 <> b.id % 3", "(a.id % 2 = 0 OR b.u > 10)", "a.s <> b.s"]);
    conditions.extend([*keys, *others].into_iter().filter(|condition| !condition.is_empty()).map(String::from));
    let first = random.below(conditions.len());
    conditions.rotate_left(first);
    let on = conditions.join(" AND ");
    let above = random.pick(&["", "", "", " WHERE a.u > 5", " WHERE a.k = 1", " WHERE a.id % 4 = 1"]);
    // Something that's joined with either of them.
    let third = random.pick(&["", "", "", " JOIN c ON c.k = a.k AND c.id % 2 = 0", " LEFT JOIN c ON c.k = a.k AND c.t_from < a.t_to AND c.t_to > a.t_from", " SEMI JOIN c ON c.id = a.id"]);
    let both = random.pick(&["count(*), sum(a.id), sum(b.id), max(b.s)", "a.k, count(*), sum(b.u)", "a.id, b.id, a.s, b.f_from", "a.id, b.id"][..if is_large && keys.is_empty() { 2 } else { 4 }]);
    let group = if both.starts_with("a.k, count") { " GROUP BY a.k" } else { "" };
    match random.below(14) {
        0..4 => format!("SELECT {both} FROM a JOIN b ON {on}{third}{above}{group}"),
        4 | 5 => format!("SELECT {both} FROM a LEFT JOIN b ON {on}{third}{above}{group}"),
        6 => format!("SELECT {both} FROM a RIGHT JOIN b ON {on}{above}{group}"),
        7 => format!("SELECT {both} FROM a FULL JOIN b ON {on}{above}{group}"),
        8 => format!("SELECT count(*), sum(a.id) FROM a SEMI JOIN b ON {on}{third}{above}"),
        9 => format!("SELECT a.id, a.s FROM a ANTI JOIN b ON {on}{third}{above}"),
        10 => format!("SELECT a.id FROM a WHERE EXISTS (SELECT * FROM b WHERE {on}) OR a.id % 7 = 0"),
        11 => format!("SELECT a.id, (SELECT count(*) FROM b WHERE {on}), (SELECT min(b.id) FROM b WHERE {on}) FROM a{above}"),
        // What the key and the times are compared with is from different tables.
        12 => format!("SELECT a.id, b.id, c.id FROM a JOIN c ON a.k = c.k AND c.id < 30 JOIN b ON {}{above}", on.replace("a.k =", "c.k =")),
        _ => format!("SELECT count(*), sum(b.id) FROM c JOIN b ON c.k = b.k JOIN a ON {on}{above}"),
    }
}

#[test]
fn random_periods() {
    let mut compared = 0;
    for seed in random::seeds("PERIODS_SEED", "PERIODS_TABLES", 6) {
        let mut random = Random(seed);
        let keys = *random.pick(&[1, 3, 20, 200]);
        let most = [200, 400, 2049, 3000][[1, 3, 20, 200].iter().position(|other| *other == keys).unwrap()];
        let [a, b] = [(); 2].map(|_| *random.pick(&[0, 1, 7, 60, 300, 2049, 3000])).map(|rows| random_table(rows.min(most), keys, &mut random));
        let c = random_table(*random.pick(&[0, 1, 7, 40]), keys, &mut random);
        let directory = Directory::new(&format!("periods-{seed}"));
        let tables = [("a", a), ("b", b), ("c", c)];
        let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let is_large = tables[0].1[0].values.len() * tables[1].1[0].values.len() > 1_000_000;
        let queries: Vec<String> = (0..50).map(|_| random_query(is_large, &mut random)).collect();
        let expected = expected(&setup, &queries);
        for (name, mut engine) in engines(seed) {
            tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{name}, seed {seed}: {query}"), engine.query(query), expected);
                compared += 1;
            }
        }
    }
    println!("compared {compared} results");
}

/// One that's a single number, and one with several parts.
const INTERVALS: [&str; 2] = ["s.to_time - s.from_time", "to_months(s.pages) + to_days(s.country)"];

/// How many sessions were active in each minute, and other totals about them.
#[test]
fn totals_for_each_minute() {
    for seed in random::seeds("PERIODS_SEED", "PERIODS_TABLES", 4) {
        let mut random = Random(seed);
        // Now and then, a minute is missing, so that nobody can calculate where the others are.
        let (is_even, is_unique, has_nulls) = (random.below(4) > 0, random.below(4) > 0, random.below(2) == 0);
        let (minutes, countries) = (*random.pick(&[0, 1, 40, 700]), 1 + random.below(4) as i64);
        let first = *random.pick(&[-100, 0, 5]);
        let rows: Vec<(i64, i64)> = (0..minutes).flat_map(|minute| (0..countries).map(move |country| (first + minute * 7, country))).filter(|_| is_even || random.below(20) > 0).collect();
        let rows: Vec<(i64, i64)> = if is_unique { rows } else { rows.iter().chain(rows.iter().take(3)).copied().collect() };
        let ints = |name: &str, ty: Type, values: Vec<i64>| TestColumn::new(name, ty, values.into_iter().map(Some).collect(), false);
        let calendar = vec![
            ints("minute", Type::Int64, rows.iter().map(|(minute, _)| *minute).collect()),
            ints("time", Type::Timestamp, rows.iter().map(|(minute, _)| minute * 60_000_000).collect()),
            ints("country", Type::Int32, rows.iter().map(|(_, country)| *country).collect()),
            ints("label", Type::Int32, rows.iter().map(|(minute, _)| (minute % 24) as i32 as i64).collect()),
        ];
        let sessions = *random.pick(&[0, 1, 50, 3000]);
        let from: Vec<i64> = (0..sessions).map(|_| random.below(5200) as i64 - 200).collect();
        let to: Vec<i64> = from.iter().map(|from| match random.below(10) { 0 => from - 30, 1 => *from, 2 => 1 << 30, _ => from + random.below(300) as i64 }).collect();
        let mut column = |name: &str, ty: Type, value: &dyn Fn(usize, &mut Random) -> i64| {
            let values = (0..sessions).map(|row| (!has_nulls || random.below(9) > 0).then(|| value(row, &mut random))).collect();
            TestColumn::new(name, ty, values, has_nulls)
        };
        let sessions = vec![
            column("started", Type::Int64, &|row, _| from[row]),
            column("ended", Type::Int64, &|row, _| to[row]),
            column("from_time", Type::Timestamp, &|row, _| from[row] * 60_000_000 + 7),
            column("to_time", Type::Timestamp, &|row, _| to[row] * 60_000_000),
            column("country", Type::Int32, &|_, random| random.below(5) as i64),
            column("pages", Type::Int32, &|_, random| random.below(50) as i64 - 10),
            column("bytes", Type::Int64, &|_, random| random.below(1 << 40) as i64),
            column("price", Type::Decimal { digits: 9, scale: 2 }, &|_, random| random.below(100_000) as i64 - 5000),
            column("score", Type::Float64, &|_, random| (random.below(100) as f64 / 4.0).to_bits() as i64),
        ];
        let directory = Directory::new(&format!("calendar-{seed}"));
        let tables = [("calendar", calendar), ("sessions", sessions)];
        let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let mut queries = vec![];
        let active = ["s.started <= m.minute AND m.minute < s.ended", "s.started < m.minute AND s.ended >= m.minute", "m.time BETWEEN s.from_time AND s.to_time", "s.started <= m.minute + 5 AND m.minute - 3 < s.ended"];
        for on in active {
            for of_key in ["", " AND s.country = m.country"] {
                for kind in ["JOIN", "LEFT JOIN"] {
                    let from = format!("FROM calendar AS m {kind} sessions AS s ON {on}{of_key}");
                    let time = if on.contains("m.time") { "m.time" } else { "m.minute" };
                    let keys = if of_key.is_empty() { time.to_string() } else { format!("m.country, {time}") };
                    queries.extend([
                        format!("SELECT {keys}, count(*) {from} GROUP BY {keys}"),
                        format!("SELECT {keys}, m.label, count(s.pages), sum(s.pages), avg(s.pages), sum(s.price), avg(s.price) {from} GROUP BY m.label, {keys}"),
                        format!("SELECT {keys}, sum(s.bytes), avg(s.bytes), count(*) FILTER (WHERE s.pages > 20), sum(CASE WHEN s.pages < 10 THEN s.pages * 2 ELSE 0 END) {from} GROUP BY {keys} HAVING count(*) > 1"),
                        format!("SELECT count(*), max(n), sum(n), sum(total) FROM (SELECT {keys}, count(s.started) AS n, sum(s.pages + 1) AS total {from} AND s.pages > 0 GROUP BY {keys})"),
                        format!("SELECT {keys}, {} {from} GROUP BY {keys}", INTERVALS.map(|interval| format!("sum(epoch_us({interval}))")).join(", ")),
                        // These need all pairs.
                        format!("SELECT {keys}, max(s.pages), count(DISTINCT s.country), sum(s.score) {from} GROUP BY {keys}"),
                    ]);
                }
                // Something of the sessions is a key as well, so there's no table with all groups.
                if !on.contains("m.time") {
                    for aggregates in ["count(*)", "count(s.pages), sum(s.pages), avg(s.price)", "count(*), max(s.pages)"] {
                        queries.push(format!("SELECT s.country, m.minute, {aggregates} FROM calendar AS m JOIN sessions AS s ON {on}{of_key} AND m.country = 0 GROUP BY s.country, m.minute"));
                        queries.push(format!("SELECT m.minute, s.country, s.pages, {aggregates} FROM (SELECT DISTINCT minute FROM calendar) AS m JOIN sessions AS s ON {on} AND s.pages < 0 GROUP BY m.minute, s.country, s.pages"));
                    }
                }
                queries.push(format!("SELECT m.minute, m.country, (SELECT count(*) FROM sessions AS s WHERE {on}{of_key}), (SELECT sum(s.price) FROM sessions AS s WHERE {on}{of_key}) FROM calendar AS m"));
            }
        }
        let expected = expected(&setup, &queries);
        // DuckDB has no sum of intervals.
        let ours = |query: &String| INTERVALS.iter().fold(query.clone(), |query, interval| query.replace(&format!("sum(epoch_us({interval}))"), &format!("epoch_us(sum({interval}))")));
        let queries: Vec<String> = queries.iter().map(ours).collect();
        for (name, mut engine) in engines(seed) {
            tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{name}, seed {seed}: {query}"), engine.query(query), expected);
            }
        }
    }
}

/// Large tables, whose pyramids have several levels, and where going through everything that passes one of the inequalities would take minutes.
#[test]
fn many_periods() {
    let (rows, keys) = (400_000, 3);
    let mixed = |row: i64| row * 2_654_435_761 % 4_294_967_291;
    let column = |value: &dyn Fn(i64) -> i64| MemoryColumn::int64(&(0..rows).map(value).collect::<Vec<_>>());
    // Each period of a key is 10 long, and the next one starts 5 after it has ended. Only the first one never ends.
    let from = |row: i64| (mixed(row) % rows) * 15;
    let mut engine = make_engine(Options { threads: 4, ..Options::default() });
    let ids: Vec<i64> = (0..rows).collect();
    let mut order: Vec<i64> = ids.clone();
    order.sort_by_key(|row| mixed(*row));
    let places: BTreeMap<i64, i64> = order.iter().enumerate().map(|(place, row)| (*row, place as i64)).collect();
    let start = |row: i64| places[&row] / keys * 15;
    let key = |row: i64| places[&row] % keys;
    let end = |row: i64| if places[&row] == 0 { i64::MAX } else { start(row) + 10 };
    engine.add("periods", MemoryTable::new(vec![("id".into(), column(&|row| row)), ("k".into(), column(&key)), ("start".into(), column(&start)), ("end".into(), column(&end))]));
    engine.add("points", MemoryTable::new(vec![("k".into(), column(&|row| row % keys)), ("t".into(), column(&|row| from(row) / keys))]));
    let count = |sql: &str| rows_of(&engine, sql);
    // For each point, whether it's within the first 10 of 15. All points of the first key are in the period that never ends, too.
    let of_key = |k: i64| (0..rows).filter(|row| row % keys == k).map(|row| from(row) / keys).collect::<Vec<_>>();
    let last_start = |k: i64| (0..rows).filter(|row| key(*row) == k).map(start).max().unwrap();
    let expected: i64 = (0..keys).map(|k| {
        let (points, last) = (of_key(k), last_start(k));
        let within = points.iter().filter(|t| **t % 15 < 10 && **t < last + 15).count() as i64;
        // Those in the first period itself count only once.
        within + if k == 0 { points.iter().filter(|t| **t >= 10).count() as i64 } else { 0 }
    }).sum();
    assert_eq!(count("SELECT count(*) FROM points AS p JOIN periods AS q ON p.k = q.k AND q.start <= p.t AND p.t < q.end"), expected);
    assert_eq!(count("SELECT count(*) FROM periods AS q JOIN points AS p ON p.k = q.k AND q.end > p.t AND q.start <= p.t AND q.id >= 0"), expected);
    // Periods of the same key never overlap, apart from the one that never ends, which does with all others.
    let of_first = (0..rows).filter(|row| key(*row) == 0).count() as i64 - 1;
    assert_eq!(count("SELECT count(*) FROM periods AS a JOIN periods AS b ON a.k = b.k AND a.start < b.end AND b.start < a.end AND a.id < b.id"), of_first);
    assert_eq!(count("SELECT count(*) FROM periods AS a WHERE EXISTS (SELECT * FROM periods AS b WHERE a.k = b.k AND a.start < b.end AND b.start < a.end AND a.id <> b.id)"), of_first + 1);
}

fn rows_of(engine: &Engine, sql: &str) -> i64 {
    rows(&engine.query(sql).unwrap())[0][0].unwrap() as i64
}
