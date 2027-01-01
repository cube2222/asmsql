//! `ASOF JOIN`, where each row only gets the best one of its matches, compared with DuckDB.
//!
//! If several rows are equally good there, any of them can be the match. So the random queries are compared twice: with DuckDB's own join, but only as far as the result is
//! certain, and with a version that numbers all pairs. That one also knows which row we take. `ASOF RIGHT JOIN` and `ASOF FULL JOIN` are only compared with the
//! latter, because DuckDB 2.0.1 [loses some rows](../../../../docs/other_engine_bugs.md) there.

use crate::{common::*, memory::table, orders::{random_rule, with_last}, subqueries::{compare_fixed, compare_rewritten}};
use compiler::{DAY, Error};
use runtime::{RangeSearch, Engine, Filtering, GroupsFirst, JoinOptions, KeyFilters, MemoryColumn, MemoryTable, Options, Tables, Type, Value, Zone};
use std::collections::BTreeMap;

/// Engines that look for matches in different ways.
fn engines(seed: u64, time_zone: Zone) -> Vec<(String, Engine)> {
    let default = JoinOptions::default();
    let mut options = vec![("default".to_string(), default.clone(), Filtering::Adaptive)];
    for (i, range_search) in [RangeSearch::FromLast, RangeSearch::AllAtOnce].into_iter().enumerate() {
        options.push((format!("{range_search:?}"), JoinOptions { range_search, rule: random_rule(seed + i as u64), enough_for_pyramid: i * 1000, most_for_thread: (1 - i) * 100, ..default.clone() }, Filtering::First));
        options.push((format!("{range_search:?} with bad hashes"), JoinOptions { range_search, enough_for_pyramid: 0, tables: Tables::Hashes, filters: KeyFilters::Always, hash_mask: 0xc000_0000_0000_001f, ..default.clone() }, Filtering::AnyOrder));
    }
    options.extend((0..3).map(|last| (format!("table {last} comes last"), JoinOptions { rule: with_last(last), filters_early: last == 0, ..default.clone() }, Filtering::Together)));
    // Any of the two sides can be stored first.
    options.extend((3..7).map(|i| (format!("random order {i}"), JoinOptions { rule: random_rule(seed + i), ..default.clone() }, Filtering::First)));
    options.push(("bitmaps, and groups first".into(), JoinOptions { tables: Tables::Bitmaps, groups_first: GroupsFirst::Always, sample_price: 0, ..default.clone() }, Filtering::First));
    options.push(("keys, and groups first now and then".into(), JoinOptions { tables: Tables::Keys, groups_first: GroupsFirst::Random(seed), rule: random_rule(seed + 2), ..default }, Filtering::AnyOrder));
    options.into_iter().map(|(name, joins, filtering)| (name, make_engine(Options { threads: 3, joins, filtering, time_zone, record: true, ..Default::default() }))).collect()
}

/// The columns that can be compared with each other.
const TIMES: [&[&str]; 7] = [&["text_day", "text_time"], &["text_day", "text_time", "word"], &["t", "u", "small"], &["time", "day", "moment"], &["f", "g", "t"], &["money", "price"], &["extreme", "t"]];

/// A table with keys, and several columns that stand for a time. `id` is the number of the row.
fn random_table(rows: usize, keys: usize, random: &mut Random) -> Vec<TestColumn> {
    let has_nulls = random.below(3) > 0;
    // Files are often in the order of time, or nearly.
    let (is_sorted, spread) = (random.below(2) == 0, *random.pick(&[3, 50, 100_000]));
    let mut times: Vec<usize> = (0..rows).map(|_| random.below(spread)).collect();
    if is_sorted {
        times.sort_unstable();
        (0..random.below(3)).for_each(|_| if rows > 0 { times[random.below(rows)] = random.below(spread) });
    }
    let texts: Vec<String> = (0..keys).map(|key| if key % 2 == 0 { format!("k{key}") } else { format!("a key that doesn't fit into 16 bytes {key}") }).collect();
    // Dates and times that nobody has converted, and texts of any kind.
    let days: Vec<String> = (0..1000).map(|day| Value::new(19_700 + day, Type::Date).to_string()).collect();
    let moments: Vec<String> = days.iter().flat_map(|day| [day.clone(), format!("{day} 12:30:00")]).collect();
    let long = "a long text that only differs after more than sixty-four bytes, such as this number: ";
    let words: Vec<String> = (0..60).map(|i| match i % 4 { 0 => format!("{long}{i}"), 1 => days[i * 11].clone(), 2 => ["", "a", "ab", "é", "😀", "2023-12", "2024-01-011", "z"][i % 8].into(), _ => format!("{}", i * i) }).collect();
    let float = |i: usize| [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.0].get(i).copied().unwrap_or(i as f64 / 2.0);
    let mut column = |name: &str, ty: Type, texts: &[String], value: &mut dyn FnMut(usize, &mut Random) -> i64| {
        let values = (0..rows).map(|row| (!has_nulls || random.below(9) > 0).then(|| value(row, random))).collect();
        TestColumn { name: name.into(), ty, values, texts: texts.to_vec(), nullable: has_nulls }
    };
    let mut columns = vec![
        column("k", Type::Int32, &[], &mut |_, random| random.below(keys) as i64),
        // Mostly one of them, so that a single key has most of the rows.
        column("m", Type::Int64, &[], &mut |_, random| if random.below(4) > 0 { 7 } else { random.below(keys) as i64 * 1_000_003 }),
        column("s", Type::Text, &texts, &mut |_, random| random.below(keys) as i64),
        column("t", Type::Int64, &[], &mut |row, _| times[row] as i64 - 5),
        column("u", Type::Int64, &[], &mut |_, random| random.below(spread) as i64),
        column("small", Type::Int32, &[], &mut |row, _| times[row] as i64),
        column("time", Type::Timestamp, &[], &mut |row, random| (20_000 + times[row] as i64 % 1000) * DAY + random.below(3) as i64 * (DAY / 2)),
        column("moment", Type::TimestampTz(Zone::utc()), &[], &mut |row, _| (20_000 + times[row] as i64 % 1000) * DAY),
        column("day", Type::Date, &[], &mut |row, _| 20_000 + times[row] as i64 % 1000),
        column("text_day", Type::Text, &days, &mut |row, _| times[row] as i64 % 1000),
        column("text_time", Type::Text, &moments, &mut |row, random| 2 * (times[row] as i64 % 1000) + random.below(2) as i64),
        column("word", Type::Text, &words, &mut |_, random| random.below(60) as i64),
        column("f", Type::Float64, &[], &mut |_, random| float(random.below(40)).to_bits() as i64),
        column("g", Type::Float32, &[], &mut |_, random| (float(random.below(40)) as f32).to_bits() as i32 as i64),
        column("money", Type::Decimal { digits: 9, scale: 2 }, &[], &mut |row, _| times[row] as i64 * 50),
        column("price", Type::Decimal { digits: 15, scale: 2 }, &[], &mut |row, _| times[row] as i64 * 25),
        column("extreme", Type::Int64, &[], &mut |_, random| *random.pick(&[i64::MIN, i64::MAX, i64::MIN + 1, i64::MAX - 1, 0, 5, 20])),
    ];
    columns.push(TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false));
    columns
}

/// Queries for us, and what's the same in DuckDB.
type Queries = Vec<(String, String)>;

fn random_queries(random: &mut Random) -> Queries {
    let kind = random.pick(&["", "INNER ", "LEFT ", "LEFT ", "RIGHT ", "FULL ", "SEMI ", "ANTI "]).to_string();
    let times = random.pick(&TIMES);
    let (left, right) = (*random.pick(times), *random.pick(times));
    let (op, opposite, direction) = *random.pick(&[(">=", "<=", "DESC"), (">", "<", "DESC"), ("<=", ">=", ""), ("<", ">", "")]);
    let keys = random.pick(&["", "a.k = b.k", "a.k = b.k", "a.s = b.s", "a.m = b.m", "a.k = b.k AND b.s = a.s", "a.k = b.k AND a.m = b.m", "a.k IS NOT DISTINCT FROM b.k", "a.k + 1 = b.k"]);
    // The later time can also be some time after the other one.
    let has_offset = !matches!(right, "f" | "g" | "day" | "time" | "moment" | "extreme" | "text_day" | "text_time" | "word");
    let by = match random.below(6) {
        0 if has_offset => format!("b.{right} + 3"),
        1 if has_offset => format!("b.{right} - 2"),
        _ => format!("b.{right}"),
    };
    let inequality = if random.below(2) == 0 { format!("a.{left} {op} {by}") } else { format!("{by} {opposite} a.{left}") };
    let of_one_side = random.pick(&["", "", "", "", "b.u > 20", "b.id % 3 = 1", "a.u > 20", "a.id % 3 = 1 AND b.id % 3 = 1", "b.k = 1", "a.k < 2", "b.id < 0"]);
    let of_both = random.pick(&["", "", "", "", "", "a.id <> b.id", "a.u + b.u <> 25", "a.s <> b.s", "(a.k = 1 OR b.u > 20)", "a.id % 4 <> b.id % 4"]);
    let mut conditions: Vec<&str> = [&inequality[..], keys, of_one_side, of_both].into_iter().filter(|condition| !condition.is_empty()).collect();
    let first = random.below(conditions.len());
    conditions.rotate_left(first);
    let on = conditions.join(" AND ");
    let above = random.pick(&["", "", "", " WHERE b.u > 20", " WHERE a.u > b.u", " WHERE b.id IS NULL", " WHERE b.u IS NULL OR a.u > b.u", " WHERE coalesce(b.u, 1) < 30", " WHERE a.k = 1", " WHERE b.id IS NOT NULL AND a.u < 30", " WHERE a.id < 100 AND b.k = 1"]);
    let only_left = matches!(&kind[..], "SEMI " | "ANTI ");
    // Now and then, the rows are joined with a third table, which can have several matches for each of them.
    let others = ["", "", "", " JOIN c ON c.k = a.k", " ASOF LEFT JOIN c ON c.k = a.k AND c.id < a.id", " LEFT JOIN c ON c.k = b.k", " LEFT JOIN c ON c.u = b.u AND c.id % 2 = 0", " ASOF LEFT JOIN c ON c.id < b.id"];
    let other = others[random.below(if only_left { 5 } else { others.len() })];
    let above = if only_left && above.contains("b.") { "" } else { above };
    let items = match (only_left, random.below(6)) {
        (true, 0) => "count(*), sum(a.id)",
        (true, _) if other.is_empty() => "a.id, a.s, a.time",
        (true, _) => "a.id, a.s, c.id",
        (_, 0) => "count(*), sum(a.id), sum(b.id), max(b.u)",
        (_, 1) => "b.k, count(*), sum(a.id), min(b.id)",
        (_, 2) => "a.k, a.s, count(b.id), sum(b.u)",
        _ if other.is_empty() => "a.id, a.t, a.s, b.id, b.s, b.k, b.u, b.time, b.f",
        _ => "a.id, a.t, a.s, b.id, b.s, b.k, c.id, c.s",
    };
    let group = if items.starts_with("b.k, count") { " GROUP BY b.k" } else if items.starts_with("a.k, a.s, count") { " GROUP BY a.k, a.s" } else { "" };
    let query = |tables: &str| format!("SELECT {items} FROM {tables}{other}{above}{group}");
    let sql = query(&format!("a ASOF {kind}JOIN b ON {on}"));

    // With the best of all pairs, numbered by what's best. Nobody promises which one of several equal rows it is, but it's always the same one: the last one in the table if it's about
    // the latest time.
    let last = if direction == "DESC" { "b.id DESC" } else { "b.id" };
    let found = format!("(SELECT a.id AS of_a, b.id AS of_b FROM a JOIN b ON {on} QUALIFY row_number() OVER (PARTITION BY a.id ORDER BY {by} {direction} NULLS LAST, {last}) = 1) AS m");
    let numbered = match &kind[..] {
        "LEFT " => query(&format!("a LEFT JOIN {found} ON a.id = m.of_a LEFT JOIN b ON b.id = m.of_b")),
        "RIGHT " => query(&format!("a JOIN {found} ON a.id = m.of_a RIGHT JOIN b ON b.id = m.of_b")),
        "FULL " => query(&format!("a LEFT JOIN {found} ON a.id = m.of_a FULL JOIN b ON b.id = m.of_b")),
        "SEMI " | "ANTI " => query(&format!("a {kind}JOIN {found} ON a.id = m.of_a")),
        _ => query(&format!("a JOIN {found} ON a.id = m.of_a JOIN b ON b.id = m.of_b")),
    };

    // It may choose any of several equal rows.
    let mut queries = vec![(sql, numbered.clone())];
    if above.is_empty() && !matches!(&kind[..], "RIGHT " | "FULL ") {
        let own = format!("SELECT a.id{} FROM a ASOF {kind}JOIN b ON {on}", if only_left { "".into() } else { format!(", b.{right}") });
        queries.push((own.clone(), own));
    }
    // Written in other ways, also with an order for rows that are equally good. These don't have to become an `ASOF JOIN`, so the order has to say exactly which row it is.
    let then = *random.pick(&["", "", ", b.u DESC, b.id", ", b.id DESC", ", b.f NULLS FIRST, b.k DESC, b.id DESC", ", b.day DESC NULLS FIRST, b.id"]);
    let [found, numbered] = [found, numbered].map(|query| query.replace(&format!("NULLS LAST, {last}) = 1"), &format!("NULLS LAST{then}, {last}) = 1")));
    let direction = format!("{direction}{then}");
    let best = format!("SELECT * FROM b WHERE {on} ORDER BY {by} {direction} LIMIT 1");
    let of_best = |what: &str| format!("SELECT a.id, {what} FROM a LEFT JOIN {found} ON a.id = m.of_a LEFT JOIN b ON b.id = m.of_b");
    // It isn't an `ASOF JOIN` if different numbers can be the same as floats. Then it's not certain which one of several equal rows comes first.
    let is_exact = (right != "t" || !matches!(left, "f" | "g")) && (left != "g" || !matches!(right, "f" | "small"));
    queries.push(match (&kind[..], random.below(3)) {
        // Without such an order, only the time of the match is certain.
        _ if !is_exact || then.is_empty() => (format!("SELECT a.id, (SELECT b.{right} FROM b WHERE {on} ORDER BY {by} {direction} LIMIT 1) FROM a"), of_best(&format!("b.{right}"))),
        ("" | "INNER ", 0) => (query(&format!("a, LATERAL ({best}) AS b")), numbered),
        ("" | "INNER ", _) => (query(&format!("a JOIN LATERAL ({best}) AS b ON {}", if random.below(2) == 0 { "true" } else { "b.id >= 0" })), numbered),
        ("LEFT ", 0) => (query(&format!("a LEFT JOIN LATERAL ({best}) AS b ON true")), numbered),
        (_, 1) => {
            let value = random.pick(&["b.id", "b.s", "b.u + a.id", "coalesce(b.s, 'none')", "7"]);
            (format!("SELECT a.id, (SELECT {value} FROM b WHERE {on} ORDER BY {by} {direction} LIMIT 1) FROM a"), of_best(&format!("CASE WHEN b.id IS NOT NULL THEN {value} END")))
        }
        _ => {
            let extreme = if direction.starts_with("DESC") { "max" } else { "min" };
            (format!("SELECT a.id, (SELECT {extreme}({by}) FROM b WHERE {on}) FROM a"), of_best(&by))
        }
    });
    queries
}

/// All kinds of these joins, by times of all types, and with other conditions.
#[test]
fn random_as_of_joins() {
    let (mut compared, mut found_for_stored) = (0, 0);
    for seed in random::seeds("AS_OF_SEED", "AS_OF_TABLES", 12) {
        let mut random = Random(seed);
        let keys = *random.pick(&[1, 3, 20, 500]);
        let [a, b] = [(); 2].map(|_| *random.pick(&[0, 1, 7, 60, 300, 2049, 5000])).map(|rows| random_table(if keys < 20 { rows.min(2049) } else { rows }, keys, &mut random));
        let c = random_table(*random.pick(&[0, 1, 7, 40]), keys, &mut random);
        let directory = Directory::new(&format!("as-of-{seed}"));
        let tables = [("a", a), ("b", b), ("c", c)];
        let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let (ours, theirs): (Vec<String>, Vec<String>) = (0..60).flat_map(|_| random_queries(&mut random)).unzip();
        let expected = expected(&setup, &theirs);
        for (name, mut engine) in engines(seed, Zone::utc()) {
            tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
            for (query, expected) in ours.iter().zip(&expected) {
                let result = engine.query(query);
                found_for_stored += result.iter().flat_map(|result| &result.record).filter(|note| note.text.contains("finds the best matches for")).count();
                check(&format!("{name}, seed {seed}: {query}"), result, expected);
                compared += 1;
            }
        }
    }
    println!("compared {compared} results");
    assert!(found_for_stored > compared / 100, "the left side was only stored {found_for_stored} times");
}

/// Next to other joins, in subqueries, and with other tables on either side.
#[test]
fn with_others() {
    compare_fixed("as-of", &[
        // The numbers of the rows are the time, so there are no equal ones.
        "SELECT a.id, b.id, b.s FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id",
        "SELECT a.id, b.id, c.id FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id ASOF LEFT JOIN c ON c.m = a.m AND a.id < c.id",
        "SELECT a.id, b.id, c.id FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id ASOF LEFT JOIN c ON c.m = b.m AND b.id > c.id",
        "SELECT a.id, b.id, c.id FROM a JOIN c ON a.k = c.k ASOF JOIN b ON a.m = b.m AND a.id > b.id",
        "SELECT a.id, b.id, c.id FROM a JOIN c ON a.k = c.k ASOF JOIN b ON c.m = b.m AND a.id > b.id",
        "SELECT a.id, b.id, c.id FROM a ASOF JOIN b ON a.m = b.m AND a.id > b.id JOIN c ON b.k = c.k",
        "SELECT a.id, b.id, c.id FROM a ASOF LEFT JOIN b ON a.m = b.m AND a.id > b.id LEFT JOIN c ON b.k = c.k AND c.x > 20",
        "SELECT a.id, b.id, c.id FROM a LEFT JOIN c ON a.k = c.k ASOF LEFT JOIN b ON a.m = b.m AND c.id > b.id",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.m = b.m AND a.id > b.id SEMI JOIN c ON b.k = c.k",
        "SELECT a.id, b.id, c.id, d.id FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id >= b.id LEFT JOIN c ON b.m = c.m AND b.x < c.x SEMI JOIN c AS e ON a.k = e.k AND a.x < e.x LEFT JOIN b AS d ON c.id = d.id",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.m = b.m AND a.id > b.id WHERE EXISTS (SELECT * FROM c WHERE c.k = b.k AND c.x > a.x)",
        // The right side is more than a table.
        "SELECT a.id, t.id, t.x FROM a ASOF JOIN (SELECT b.k, b.id, c.x FROM b JOIN c ON b.id = c.id WHERE c.x > 10) AS t ON a.k = t.k AND a.id >= t.id",
        "SELECT a.id, t.n, t.last FROM a ASOF LEFT JOIN (SELECT k, count(*) AS n, max(id) AS last FROM b GROUP BY k) AS t ON a.k = t.k AND a.id >= t.last",
        "SELECT a.id, t.id FROM a ASOF JOIN (SELECT * FROM b WHERE x > 10 UNION ALL SELECT * FROM b WHERE x < 5) AS t ON a.k = t.k AND a.id >= t.id",
        // Both sides can be read right from the sides of a `UNION ALL`, also with functions of texts.
        "SELECT a.id, t.id, t.n FROM a ASOF JOIN (SELECT k, id * 2 AS id, length(s) AS n FROM b UNION ALL SELECT k, id * 2 + 1, length(s) + 100 FROM c) AS t ON a.k = t.k AND a.id * 2 >= t.id",
        "SELECT t.id, t.n, b.id FROM (SELECT k, id, length(s) AS n FROM a UNION ALL SELECT k, id + 1000, length(upper(s)) FROM c) AS t ASOF LEFT JOIN b ON b.k = t.k AND t.id >= b.id",
        "SELECT a.id, t.n FROM a ASOF JOIN (SELECT k, length(s) AS n FROM b UNION ALL SELECT k, length(s) + x FROM c) AS t ON a.k = t.k AND a.x >= t.n",
        "SELECT t.id, t.n, b.id FROM (SELECT k, id, length(s) AS n FROM a UNION ALL SELECT m, id + 1000, x FROM c) AS t ASOF JOIN b ON b.k = t.k AND t.n <= b.id",
        "SELECT p.id, p.n, q.id, q.s FROM (SELECT k, id, length(s) AS n FROM a UNION ALL SELECT k, id + 1000, 7 FROM c) AS p, LATERAL (SELECT * FROM (SELECT id * 2 AS id, k, upper(s) AS s FROM b UNION ALL SELECT id * 2 + 1, k, s FROM c) AS u WHERE u.k = p.k AND u.id <= p.n ORDER BY u.id DESC LIMIT 1) AS q",
        "WITH t AS (SELECT * FROM b WHERE x > 10) SELECT p.id, q.id FROM t AS p ASOF JOIN t AS q ON p.k = q.k AND p.id > q.id",
        "SELECT a.id, c.id, t.id FROM a CROSS JOIN (SELECT * FROM c WHERE id < 5) AS c ASOF JOIN b AS t ON a.k = t.k AND a.id > t.id",
        // By text: a column, functions of one, numbers that become text, and one that only has a few values.
        "SELECT a.id, b.s FROM a ASOF JOIN b ON a.k = b.k AND a.s >= b.s",
        "SELECT a.id, b.s, c.id FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.s < b.s ASOF LEFT JOIN c ON c.k = a.k AND c.id > a.id",
        "SELECT a.id, upper(b.s) FROM a ASOF LEFT JOIN b ON a.k = b.k AND upper(a.s) < upper(b.s)",
        "SELECT a.id, b.s FROM a ASOF LEFT JOIN b ON substring(a.s, 1, 2) > b.s",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id::VARCHAR >= b.id::VARCHAR",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.s >= b.id::VARCHAR",
        "SELECT a.id, b.s FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id::VARCHAR || 'x' < b.s",
        "SELECT a.id, t.id FROM a ASOF JOIN (SELECT k, id, lpad(id::VARCHAR, 6, '0') AS day FROM b) AS t ON a.k = t.k AND lpad(a.id::VARCHAR, 6, '0') >= t.day",
        "SELECT a.id, t.s FROM a ASOF JOIN (SELECT k, s FROM b UNION ALL SELECT k, upper(s) FROM c) AS t ON a.k = t.k AND a.s <= t.s",
        "SELECT t.s, b.s FROM (VALUES ('b'), ('zz'), (''), (NULL)) AS t (s) ASOF LEFT JOIN b ON t.s > b.s",
        "SELECT b.s FROM (SELECT 'k' AS s) AS t ASOF JOIN b ON b.s >= t.s",
        "SELECT a.id, t.s, t.x FROM a, LATERAL (SELECT s, x FROM b WHERE b.k = a.k AND b.s <= a.s ORDER BY s DESC, x, id LIMIT 1) AS t",
        "SELECT a.id, (SELECT max(b.s) FROM b WHERE b.k = a.k AND b.s < a.s), (SELECT min(b.s) FROM b WHERE b.s > a.s) FROM a",
        "SELECT a.id, b.id FROM a JOIN b ON a.k = b.k AND a.s <= b.s AND b.id::VARCHAR < a.id::VARCHAR",
        "SELECT a.id, b.id FROM a JOIN b ON b.s BETWEEN a.s AND concat(a.s, 'zz')",
        // Conditions after the join don't change which row is the match.
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id WHERE b.x > 20",
        "SELECT a.id, b.id FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id >= b.id WHERE b.x IS NULL OR b.x > a.x",
        "SELECT * FROM (SELECT a.id AS p, b.id AS q, b.x FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id) AS t WHERE x > 20 AND p > 5",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id AND b.x > 20 WHERE b.x < 30",
        // Groups, orders and limits.
        "SELECT b.id, count(*), sum(a.x) FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id GROUP BY b.id",
        "SELECT b.s, count(*) FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id >= b.id GROUP BY b.s",
        "SELECT DISTINCT b.k FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id",
        "SELECT count(*) FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id >= b.id",
        "SELECT count(*) FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id ORDER BY a.id DESC LIMIT 5",
        "SELECT a.id, b.id, row_number() OVER (PARTITION BY b.id ORDER BY a.id) FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id",
        "SELECT id FROM a WHERE id IN (SELECT b.id FROM c ASOF JOIN b ON c.k = b.k AND c.id >= b.id)",
        "SELECT * FROM a ASOF JOIN b USING (k, id)",
        "SELECT * FROM a ASOF LEFT JOIN b USING (k, id)",
        "WITH RECURSIVE r (id, n) AS (SELECT id, 0 FROM a WHERE id < 10 UNION ALL SELECT b.id, n + 1 FROM r ASOF JOIN b ON b.id > r.id AND b.x > n WHERE n < 5) SELECT * FROM r",
        "WITH RECURSIVE r (id, n) AS (SELECT id, 0 FROM a WHERE id < 10 UNION ALL SELECT b.id, n + 1 FROM r, LATERAL (SELECT * FROM b WHERE b.k = r.id % 8 AND b.id > r.id ORDER BY b.id LIMIT 1) AS b) SELECT * FROM r",
        // The right side is stored by another key first, to find out which of its rows have a match in `c`.
        "SELECT t.x FROM c AS d, LATERAL (SELECT d.id FROM a ASOF JOIN b ON a.k = b.k AND a.k > b.id LEFT JOIN c ON b.m = c.id) AS t (x)",
        "SELECT t.x, t.s FROM c AS d, LATERAL (SELECT d.id, b.s FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id > b.id LEFT JOIN c ON b.m = c.id) AS t (x, s)",
        // A constant on the left side can also be merged by `USING`, or be all that there is.
        "SELECT t.k, b.id, b.s FROM (SELECT DISTINCT k, 30 AS id FROM a) AS t ASOF LEFT JOIN b USING (k, id)",
        "SELECT b.id FROM (SELECT 12 AS n) AS t ASOF JOIN b ON b.id > t.n",
        // It can also be several conditions in one.
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id BETWEEN b.id AND 20",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON (a.k = b.k AND (a.id >= b.id))",
        "SELECT p.id, b.id FROM a AS p, a AS q ASOF JOIN b ON p.k = b.k AND q.id >= b.id WHERE p.id = q.id",
        // With null as the time, there's no match. That can also come from a subquery.
        "SELECT a.id, b.id FROM (SELECT id, NULL::INT AS x FROM a) AS a ASOF JOIN b ON a.x >= b.x",
        "SELECT a.id, b.id FROM (SELECT id, NULL::INT AS x FROM a) AS a ASOF LEFT JOIN b ON a.x >= b.x",
        "SELECT a.id, b.id FROM (SELECT id, k, (SELECT max(x) FROM b WHERE id < 0) AS x FROM a) AS a ASOF LEFT JOIN b ON a.k = b.k AND a.x >= b.x",
        "SELECT a.id, b.id FROM a ASOF LEFT JOIN (SELECT id, k, NULL::INT AS x FROM b) AS b ON a.k = b.k AND a.x >= b.x",
        // The time on the left can be a constant, and so can the key.
        "SELECT a.id, b.id FROM (SELECT id, k, 20 AS time FROM a) AS a ASOF JOIN b ON a.k = b.k AND b.id <= a.time",
        "SELECT a.id, b.id FROM (SELECT id, k, 20 AS time FROM a) AS a ASOF LEFT JOIN b ON a.k = b.k AND a.time < b.id AND b.x > 5",
        "SELECT a.id, b.id FROM a, (SELECT 20 AS time) AS t ASOF JOIN b ON a.k = b.k AND b.id < t.time",
        "SELECT a.id, b.id FROM (SELECT id, k, 20 AS time FROM a) AS a ASOF ANTI JOIN b ON a.k = b.k AND b.id <= a.time",
        "SELECT t.k, b.id FROM (SELECT 3 AS k, 20 AS time) AS t ASOF JOIN b ON t.k = b.k AND b.id < t.time",
        "SELECT t.k, b.id FROM (SELECT 3 AS k, 20 AS time) AS t ASOF LEFT JOIN b ON t.k = b.k AND b.id < t.time - 100",
        "SELECT t.k, b.id, c.id FROM (SELECT 3 AS k, 20 AS time) AS t ASOF JOIN b ON t.k = b.k AND b.id < t.time JOIN c ON c.k = b.k",
        "SELECT a.k, b.id FROM (SELECT 3 AS k, 20 AS id, id AS n FROM a) AS a ASOF JOIN b USING (k, id)",
        "SELECT a.id, t.time, b.id FROM (SELECT 3 AS k, 20 AS time) AS t FULL JOIN a ON a.k = t.k ASOF LEFT JOIN b ON a.k = b.k AND b.id < t.time",
        "SELECT a.id, t.time, b.id FROM a LEFT JOIN (SELECT 3 AS k, 20 AS time) AS t ON a.k = t.k ASOF JOIN b ON a.m = b.m AND b.id < t.time",
        // So can a value from a row that may be missing.
        "SELECT a.id, t.time, b.id FROM a LEFT JOIN (SELECT k, coalesce(x, 5) + 1 AS time FROM c) AS t ON a.k = t.k ASOF JOIN b ON a.m = b.m AND b.id < t.time",
        "SELECT a.id, t.time, b.id FROM a LEFT JOIN (SELECT id, coalesce(x, 5) + 1 AS time FROM c) AS t ON a.id = t.id ASOF LEFT JOIN b ON a.m = b.m AND b.id >= t.time",
        "SELECT a.id, t.time, (SELECT b.id FROM b WHERE a.m = b.m AND b.id < t.time ORDER BY b.id DESC LIMIT 1) FROM a LEFT JOIN (SELECT id, coalesce(x, 5) + 1 AS time FROM c) AS t ON a.id = t.id",
        // The other side of the first join has no rows, so that there's always one of this side.
        "SELECT a.id, t.time, b.id FROM (SELECT 3 AS k, 20 AS time) AS t FULL JOIN (SELECT * FROM a WHERE false) AS a ON a.k = t.k ASOF LEFT JOIN b ON t.k = b.k AND b.id < t.time",
        "SELECT a.id, t.time, b.id FROM (SELECT 3 AS k, 20 AS time) AS t FULL JOIN (SELECT * FROM a WHERE false) AS a ON a.k = t.k ASOF LEFT JOIN b ON a.k = b.k AND b.id < t.time",
        // Both constants together don't fit into 64 bits.
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id + 5000000000000000000 >= b.id - 5000000000000000000",
        "SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id - 5000000000000000000 < b.id + 5000000000000000000",
    ]);
    // The best match of each row in `a`.
    let of = |on: &str| format!("(SELECT a.id AS of_a, b.id AS of_b FROM a JOIN b ON {on} QUALIFY row_number() OVER (PARTITION BY a.id ORDER BY b.id DESC) = 1) AS m");
    let (by_k, by_m, by_id) = (of("a.k = b.k AND a.id >= b.id"), of("a.m = b.m AND a.id > b.id"), of("a.id >= b.id"));
    let of_c = format!("SELECT a.id, b.id, c.id FROM a LEFT JOIN {by_m} ON a.id = m.of_a FULL JOIN b ON b.id = m.of_b JOIN c ON coalesce(a.k, b.k) = c.k");
    let right = format!("SELECT a.id, b.id, c.id FROM c JOIN a ON a.k = c.k JOIN {by_m} ON a.id = m.of_a RIGHT JOIN b ON b.id = m.of_b");
    let right_using = format!("SELECT b.k, b.id, a.m, a.x, a.s, b.m, b.x, b.s FROM a JOIN {by_k} ON a.id = m.of_a RIGHT JOIN b ON b.id = m.of_b");
    let full_using = format!("SELECT coalesce(a.k, b.k), coalesce(a.id, b.id), a.m, a.x, a.s, b.m, b.x, b.s FROM a LEFT JOIN {by_k} ON a.id = m.of_a FULL JOIN b ON b.id = m.of_b");
    let full_by_id = format!("SELECT coalesce(a.id, b.id), a.id, b.id FROM a LEFT JOIN {by_id} ON a.id = m.of_a FULL JOIN b ON b.id = m.of_b");
    compare_rewritten("as-of", &[
        ("SELECT a.id, b.id, c.id FROM a ASOF FULL JOIN b ON a.m = b.m AND a.id > b.id JOIN c ON coalesce(a.k, b.k) = c.k", &of_c),
        ("SELECT a.id, b.id, c.id FROM c JOIN a ON a.k = c.k ASOF RIGHT JOIN b ON a.m = b.m AND a.id > b.id", &right),
        ("SELECT k, id, a.m, a.x, a.s, b.m, b.x, b.s FROM a ASOF RIGHT JOIN b USING (k, id)", &right_using),
        ("SELECT k, id, a.m, a.x, a.s, b.m, b.x, b.s FROM a ASOF FULL JOIN b USING (k, id)", &full_using),
        ("SELECT id, a.id, b.id FROM a ASOF FULL JOIN b USING (id)", &full_by_id),
        // As in Snowflake, rows without a match stay.
        ("SELECT a.id, b.id FROM a ASOF JOIN b MATCH_CONDITION (a.id >= b.id) ON a.k = b.k", "SELECT a.id, b.id FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id >= b.id"),
        ("SELECT a.id, b.id FROM a ASOF JOIN b MATCH_CONDITION (a.id < b.id) USING (k)", "SELECT a.id, b.id FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id < b.id"),
        ("SELECT a.id, b.id FROM a ASOF JOIN b MATCH_CONDITION (a.id >= b.id)", "SELECT a.id, b.id FROM a ASOF LEFT JOIN b ON a.id >= b.id"),
        ("SELECT a.id, b.id FROM a ASOF JOIN (SELECT * FROM b WHERE x > 5) AS b MATCH_CONDITION (a.id >= b.id) ON a.k = b.k", "SELECT a.id, b.id FROM a ASOF LEFT JOIN (SELECT * FROM b WHERE x > 5) AS b ON a.k = b.k AND a.id >= b.id"),
        // With subqueries that depend on the query around them.
        ("SELECT id, (SELECT count(*) FROM b ASOF JOIN c ON b.k = c.k AND b.id > c.id WHERE b.m = a.m) FROM a", "SELECT id, (SELECT count(*) FROM (SELECT b.m, b.id FROM b ASOF JOIN c ON b.k = c.k AND b.id > c.id) AS t WHERE t.m = a.m) FROM a"),
        ("SELECT id, (SELECT sum(c.id) FROM b ASOF JOIN c ON b.k = c.k AND c.id < b.id AND c.m = a.m) FROM a", "SELECT id, (SELECT sum(best) FROM (SELECT max(c.id) AS best FROM b JOIN c ON b.k = c.k AND c.id < b.id AND c.m = a.m GROUP BY b.id) AS t) FROM a"),
        ("SELECT a.id, b.id FROM a ASOF JOIN b ON a.k = b.k AND a.id >= b.id AND b.x > (SELECT avg(x) FROM c WHERE c.k = b.k)", "SELECT a.id, t.id FROM a ASOF JOIN (SELECT * FROM b WHERE b.x > (SELECT avg(x) FROM c WHERE c.k = b.k)) AS t ON a.k = t.k AND a.id >= t.id"),
        ("SELECT a.id, b.id FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id >= b.id AND a.x > (SELECT avg(x) FROM c WHERE c.k = a.k)", "SELECT a.id, CASE WHEN a.x > (SELECT avg(x) FROM c WHERE c.k = a.k) THEN b.id END FROM a ASOF LEFT JOIN b ON a.k = b.k AND a.id >= b.id"),
    ]);
}

#[test]
fn unsupported_as_of_joins() {
    let mut engine = engine();
    let column = |name: &str, ty: Type| TestColumn::new(name, ty, vec![Some(1)], false);
    for name in ["a", "b"] {
        engine.add(name, table(&[column("k", Type::Int64), column("t", Type::Int64), column("n", Type::TimestampNs), column("time", Type::Timestamp), column("nz", Type::TimestampTzNs(Zone::utc())), column("tz", Type::TimestampTz(Zone::utc())), TestColumn { texts: vec!["".into(), "x".into()], ..column("s", Type::Text) }, TestColumn { texts: vec!["1".into(), "2".into()], ..column("j", Type::Json) }]));
    }
    let error = |sql: &str| match engine.query(sql) {
        Err(runtime::Error::Compiler(Error::Unsupported(reason))) => reason,
        Err(other) => other.to_string(),
        Ok(_) => panic!("{sql} works"),
    };
    for (join, reason) in [
        ("ASOF JOIN b ON a.k = b.k", "without an inequality"),
        ("ASOF JOIN b ON a.k <> b.k", "without an inequality"),
        ("ASOF JOIN b ON a.t > 5", "without an inequality"),
        ("ASOF JOIN b ON b.t > 5", "without an inequality"),
        ("ASOF JOIN b ON a.k = b.k AND b.t < 5", "without an inequality"),
        ("ASOF JOIN b ON a.t > b.t OR a.k = b.k", "without an inequality"),
        ("ASOF JOIN b ON a.t > b.t + a.k", "without an inequality"),
        ("ASOF SEMI JOIN b ON a.k = b.k", "without an inequality"),
        ("ASOF JOIN b", "without a condition"),
        ("ASOF JOIN b ON a.t > b.t AND a.k < b.k", "several inequalities"),
        ("ASOF ANTI JOIN b ON a.t > b.t AND a.k < b.k", "several inequalities"),
        ("ASOF JOIN b ON a.t BETWEEN b.t AND b.k", "several inequalities"),
        ("ASOF JOIN b MATCH_CONDITION (a.t > b.t) ON a.k < b.k", "several inequalities"),
        ("ASOF JOIN b ON a.time > b.n", "nanoseconds"),
        ("ASOF JOIN b ON a.tz > b.nz", "nanoseconds"),
        ("ASOF JOIN b ON a.time > b.nz", "nanoseconds"),
        ("ASOF JOIN b ON a.j > b.j", "JSON"),
        ("ASOF RIGHT SEMI JOIN b ON a.t > b.t", "RIGHT SEMI"),
    ] {
        let error = error(&format!("SELECT count(*) FROM a {join}"));
        assert!(error.contains(reason), "{join}: {error}");
    }
    let recursion = "WITH RECURSIVE r (k, t) AS (SELECT k, t FROM a UNION ALL SELECT r.k, r.t FROM b ASOF JOIN r ON b.t > r.t) SELECT count(*) FROM r";
    assert!(error(recursion).contains("an `ASOF JOIN` that looks for a match in `r`"), "{}", error(recursion));
    // The other way around, nothing is lost.
    assert_eq!(rows(&engine.query("SELECT count(*) FROM a ASOF JOIN b ON a.n < b.time").unwrap()), [[Some(1)]]);
    // They can still be names.
    assert_eq!(rows(&engine.query("SELECT \"asof\".k FROM a AS \"asof\" JOIN b ON \"asof\".k = b.k").unwrap()), [[Some(1)]]);
}

/// If several rows are equally good, nobody promises which one it is. But it's always the same one, also if many threads read the table, and whichever side is stored. And if one side is
/// much smaller, only that one takes memory.
#[test]
fn few_rows_and_many() {
    // For each key, every time comes 100 times, spread over all of the table.
    let (few, many) = (1000, 1_000_000);
    let time = |row: i64| (row * 7919) % 1000 * 2;
    let text = |row: i64| format!("the text of row {row}, which has to be copied");
    let number = |rows: i64, value: &dyn Fn(i64) -> i64| MemoryColumn::int64(&(0..rows).map(value).collect::<Vec<_>>());
    let texts: Vec<Option<String>> = (0..many).map(|row| Some(text(row))).collect();
    let few_table = || MemoryTable::new(vec![("id".into(), number(few, &|row| row)), ("k".into(), number(few, &|row| row % 12)), ("t".into(), number(few, &|row| row * 31 % 2100 - 50))]);
    let many_table = || MemoryTable::new(vec![("id".into(), number(many, &|row| row)), ("k".into(), number(many, &|row| row % 10)), ("t".into(), number(many, &time)), ("s".into(), MemoryColumn::text(&texts))]);
    // The first row for each key and time, and the later one of two equal ones.
    let mut first = BTreeMap::<(i64, i64), [i64; 2]>::new();
    (0..many).for_each(|row| first.entry((row % 10, time(row))).or_insert([row, row])[1] = row);
    let expected = |is_largest: bool, is_last: bool| -> Vec<Row> {
        let best = |row: i64| {
            let (k, t) = (row % 12, row * 31 % 2100 - 50);
            let of_key = if is_largest { first.range((k, i64::MIN)..=(k, t)).next_back() } else { first.range((k, t)..=(k, i64::MAX)).next() };
            of_key.map(|(_, rows)| rows[is_last as usize])
        };
        (0..few).map(|row| {
            let best = best(row);
            vec![Some(Cell::Number(row as i128)), best.map(|best| Cell::Number(best as i128)), best.map(|best| Cell::Text(text(best)))]
        }).collect()
    };
    for (name, rule, megabytes) in [("the usual way", JoinOptions::default().rule, 16), ("the large table is stored", with_last(0), 1000)] {
        let mut engine = make_engine(Options { threads: 8, query_memory: megabytes << 20, joins: JoinOptions { rule, ..JoinOptions::default() }, ..Options::default() });
        engine.add("few", few_table());
        engine.add("many", many_table());
        for (on, order, is_largest, is_last) in [
            ("many.t <= few.t", None, true, true),
            ("many.t >= few.t", None, false, false),
            ("many.t <= few.t", Some("many.t DESC, many.id"), true, false),
            ("many.t >= few.t", Some("many.t, many.id DESC"), false, true),
        ] {
            let sql = match order {
                None => format!("SELECT few.id, many.id, many.s FROM few ASOF LEFT JOIN many ON many.k = few.k AND {on}"),
                Some(order) => format!("SELECT few.id, m.id, m.s FROM few LEFT JOIN LATERAL (SELECT * FROM many WHERE many.k = few.k AND {on} ORDER BY {order} LIMIT 1) AS m ON true"),
            };
            let mut rows = expected(is_largest, is_last);
            check(&format!("{name}: {sql}"), engine.query(&sql), &rows);
            if order.is_none() {
                // This also keeps rows without a match. If the small table is stored, it's only known later what the match is.
                let sql = format!("{sql} WHERE many.id IS NULL OR many.id % 1000 > few.id");
                rows.retain(|row| !matches!((&row[0], &row[1]), (Some(Cell::Number(few)), Some(Cell::Number(many))) if *many % 1000 <= *few));
                assert!((100..900).contains(&rows.len()), "{} rows are left", rows.len());
                check(&format!("{name}: {sql}"), engine.query(&sql), &rows);
            }
        }
    }
}

/// When the clocks change, two local times can be the same moment, and two moments the same local time.
#[test]
fn clocks_that_change() {
    let zone = Zone::named("America/New_York").unwrap();
    let mut random = Random(5);
    // Half an hour apart, around both changes in 2024: 2:00 to 3:00 on March 10 doesn't exist, and 1:00 to 2:00 on November 3 comes twice.
    let mut table_with = |rows: usize| {
        let mut times = |name: &str, ty: Type, offset: i64| {
            let values = (0..rows).map(|_| Some((*random.pick(&[19_792, 20_030]) * 48 + offset + random.below(12) as i64) * (DAY / 48))).collect();
            TestColumn::new(name, ty, values, false)
        };
        let columns = [times("local", Type::Timestamp, 0), times("moment", Type::TimestampTz(zone), 8)];
        let numbers = |name: &str, value: fn(usize) -> i64| TestColumn::new(name, Type::Int64, (0..rows).map(|row| Some(value(row))).collect(), false);
        [columns, [numbers("id", |row| row as i64), numbers("k", |row| row as i64 % 3)]].into_iter().flatten().collect::<Vec<_>>()
    };
    let tables = [("a", table_with(200)), ("b", table_with(60)), ("c", table_with(4))];
    for (name, mut engine) in engines(9, zone) {
        tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
        for (a, b) in [("a", "b"), ("b", "a"), ("c", "a"), ("a", "c")] {
            for (x, y) in [("local", "moment"), ("moment", "local"), ("local", "local"), ("moment", "moment")] {
                for (op, direction) in [(">=", "DESC"), (">", "DESC"), ("<=", "ASC"), ("<", "ASC")] {
                    let on = format!("a.k = b.k AND a.{x} {op} b.{y}");
                    let joined = format!("SELECT a.id, b.id, b.{y} FROM {a} AS a ASOF JOIN {b} AS b ON {on}");
                    let numbered = |by: &str| format!("SELECT a.id, b.id, b.{y} FROM {a} AS a JOIN {b} AS b ON {on} QUALIFY row_number() OVER (PARTITION BY a.id ORDER BY {by}) = 1");
                    // Two local times are compared as they are, and otherwise, it's about the moments.
                    let by = if x == y { format!("b.{y}") } else { format!("CAST(b.{y} AS TIMESTAMPTZ)") };
                    // Of equal ones, it's the last one in the table if it's about the latest time, although nobody promises that.
                    check(&format!("{name}: {joined}"), engine.query(&joined), &cells(&engine.query(&numbered(&format!("{by} {direction}, b.id {direction}"))).unwrap()));
                    let first = format!("SELECT a.id, t.id, t.{y} FROM {a} AS a, LATERAL (SELECT * FROM {b} AS b WHERE {on} ORDER BY b.{y} {direction}, b.id LIMIT 1) AS t");
                    check(&format!("{name}: {first}"), engine.query(&first), &cells(&engine.query(&numbered(&format!("b.{y} {direction}, b.id"))).unwrap()));
                }
            }
        }
    }
}

/// Files that can't skip anything, and whose number of rows is only a guess at first.
#[test]
fn as_of_joins_of_csv_files() {
    let directory = Directory::new("as-of-csv");
    let write = |name: &str, rows: usize, spread: usize, random: &mut Random| {
        let rows: String = (0..rows).map(|row| format!("{},{row},{},text {row}\n", random.below(5), random.below(spread))).collect();
        std::fs::write(directory.0.join(name), format!("k,id,t,s\n{rows}")).unwrap();
    };
    let mut random = Random(7);
    let sizes = [("few.csv", 50), ("more.csv", 3000), ("many.csv", 60_000)];
    sizes.iter().for_each(|(name, rows)| write(name, *rows, 100_000, &mut random));
    let from = |name: &str| format!("'{}'", directory.0.join(name).display());
    let queries: Vec<String> = [("few.csv", "many.csv"), ("many.csv", "few.csv"), ("more.csv", "many.csv"), ("few.csv", "few.csv")].iter().flat_map(|(a, b)| {
        let (a, b) = (from(a), from(b));
        ["b.t <= a.t", "b.t > a.t"].map(|on| {
            let direction = if on.contains("<=") { "DESC" } else { "ASC" };
            // Only the times are certain, because several rows can have the same one.
            [format!("SELECT a.id, b.t FROM {a} AS a ASOF LEFT JOIN {b} AS b ON a.k = b.k AND {on}"), format!("SELECT a.id, b.t, b.s FROM {a} AS a, LATERAL (SELECT * FROM {b} AS b WHERE a.k = b.k AND {on} ORDER BY b.t {direction}, b.id LIMIT 1) AS b")]
        })
    }).flatten().collect();
    let expected = expected("", &queries);
    for (name, engine) in engines(3, Zone::utc()) {
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{name}: {query}"), engine.query(query), expected);
        }
    }
}
