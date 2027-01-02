//! Queries over several tables, compared with DuckDB. The tables are read in all kinds of orders, which mustn't make a difference.

use crate::{common::*, memory::table, orders::{random_rule, with_last}};
use compiler::DAY;
use runtime::{AtOnce, ByCode, ByRows, Cancel, ComparingPairs, Engine, Error, Filtering, GroupOptions, GroupingTables, GroupsFirst, JoinOptions, JoinRule, JoinedRows, Joins, KeyFilters, ManyPairs, MemoryColumn, MemoryTable, MergeEarly, Optimization, OptimizerOptions, Options, Stage, Strategy, Tables, Type};
use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc::{RecvTimeoutError, channel},
    },
    time::{Duration, Instant},
};

// ---- Orders ----

/// Kinds of tables to force, and whether there's a filter in front of hash tables.
const KINDS: [(Tables, KeyFilters); 5] = [
    (Tables::Bitmaps, KeyFilters::Adaptive),
    (Tables::Keys, KeyFilters::Never),
    (Tables::Keys, KeyFilters::Always),
    (Tables::Hashes, KeyFilters::Never),
    (Tables::Hashes, KeyFilters::Always),
];

/// Engines that go through the tables in different orders. Rare cases happen all the time in some of them.
fn joining_engines(seed: u64) -> Vec<(String, Engine)> {
    let default = JoinOptions::default();
    let mut options = vec![("default".to_string(), default.clone(), Filtering::Adaptive)];
    let filtering = [Filtering::AnyOrder, Filtering::First, Filtering::Together];
    options.extend((0..5).map(|last| (format!("table {last} comes last"), JoinOptions { rule: with_last(last), ..default.clone() }, filtering[last % 3])));
    options.extend((0..3).map(|i| (format!("random order {i}"), JoinOptions { rule: random_rule(seed + i), filters_early: i != 1, ..default.clone() }, filtering[i as usize])));
    options.push(("always takes samples".into(), JoinOptions { sample_price: 0, ..default.clone() }, Filtering::First));
    for (i, (tables, filters)) in KINDS.into_iter().enumerate() {
        let joins = JoinOptions { rule: random_rule(seed + 3 + i as u64), tables, filters, ..default.clone() };
        options.push((format!("{tables:?} with filters {filters:?}"), joins, Filtering::AnyOrder));
    }
    // Rows with the same key are always sorted if a condition is about a range, or never.
    let sorting = JoinOptions { rule: random_rule(seed + 20), always_sorts: true, most_for_thread: 0, ..default.clone() };
    options.push(("always sorts".into(), sorting, Filtering::First));
    // Few different buckets, and hardly anything to tell keys apart by.
    for tables in [Tables::Keys, Tables::Hashes] {
        let joins = JoinOptions { hash_mask: 0xc000_0000_0000_001f, tables, filters: KeyFilters::Always, ..default.clone() };
        options.push((format!("{tables:?} with bad hashes"), joins, Filtering::AnyOrder));
    }
    // These tables are so small that some of them are read at the same time by default.
    options.push(("one table at a time".into(), JoinOptions { at_once: AtOnce::Never, ..default.clone() }, Filtering::Adaptive));
    options.push(("as many tables at once as possible".into(), JoinOptions { rule: random_rule(seed + 30), at_once: AtOnce::Always, ..default.clone() }, Filtering::First));
    // Groups by rows wherever that's possible, or never.
    options.push(("grouped by rows".into(), JoinOptions { by_row: ByRows::Always, ..default.clone() }, Filtering::Adaptive));
    options.push(("grouped by rows, bad hashes".into(), JoinOptions { by_row: ByRows::Always, rule: random_rule(seed + 40), hash_mask: 0xc000_0000_0000_001f, ..default.clone() }, Filtering::First));
    options.push(("never grouped by rows".into(), JoinOptions { by_row: ByRows::Never, ..default.clone() }, Filtering::Adaptive));
    // Groups before the last lookups wherever that's possible, or for some of the batches.
    options.push(("groups first".into(), JoinOptions { groups_first: GroupsFirst::Always, ..default.clone() }, Filtering::Adaptive));
    options.push(("groups first, by rows".into(), JoinOptions { groups_first: GroupsFirst::Always, by_row: ByRows::Always, rule: random_rule(seed + 50), ..default.clone() }, Filtering::First));
    options.push(("groups first now and then".into(), JoinOptions { groups_first: GroupsFirst::Random(seed), rule: random_rule(seed + 60), ..default.clone() }, Filtering::AnyOrder));
    let engine = |joins, filtering| make_engine(Options { threads: 3, joins, filtering, ..Default::default() });
    let mut engines: Vec<(String, Engine)> = options.into_iter().map(|(name, joins, filtering)| (name, engine(joins, filtering))).collect();
    // Tables for these groups are full all the time, and then the groups either go on, or to partitions.
    for (name, few_shared) in [("go on", 101), ("go to partitions", 0)] {
        let joins = JoinOptions { groups_first: GroupsFirst::Always, rule: random_rule(seed + 70), ..default.clone() };
        let groups = GroupOptions { table_size: 0, few_shared, ..Default::default() };
        engines.push((format!("groups first, which {name}"), make_engine(Options { threads: 3, joins, groups, ..Default::default() })));
    }
    // All pairs that a condition is about are compared first, but not all engines can store those that match.
    for (name, most, joins) in [("pairs first", usize::MAX - 1, default.clone()), ("pairs first in random orders", usize::MAX - 1, JoinOptions { rule: random_rule(seed + 80), ..default.clone() }), ("pairs first, mostly in vain", 20, default.clone())] {
        let optimizer = OptimizerOptions { pairs: ComparingPairs::UpTo(most), ..Default::default() };
        engines.push((name.into(), make_engine(Options { threads: 3, joins, optimizer, ..Default::default() })));
    }
    // Tables are grouped before they are joined wherever that's possible. Or joins stop after some pairs, but these are too few to do anything about it.
    let always = |seed: u64| OptimizerOptions { grouping: GroupingTables::Always(seed), ..Default::default() };
    let stopping = JoinOptions { many_pairs: ManyPairs { enough: 100, far_more: 0, far_longer: 0.0 }, ..default.clone() };
    for (name, optimizer, joins) in [("tables grouped first", always(seed), default.clone()), ("tables grouped first, in random orders", always(seed + 1), JoinOptions { rule: random_rule(seed + 90), ..default.clone() }), ("stops after some pairs", OptimizerOptions::default(), stopping)] {
        engines.push((name.into(), make_engine(Options { threads: 3, joins, optimizer, ..Default::default() })));
    }
    // All tables that can be are on disk, and loaded as a whole, or in several parts.
    for (name, joins) in [
        ("on disk", default.clone()), ("on disk, in random orders", JoinOptions { rule: random_rule(seed + 100), ..default.clone() }),
        ("on disk, in small parts", JoinOptions { rule: random_rule(seed + 110), largest_round: 30_000, ..default.clone() }),
        ("on disk, bad hashes", JoinOptions { rule: random_rule(seed + 120), largest_round: 100_000, hash_mask: 0xc000_0000_0000_001f, ..default.clone() }),
        ("on disk, only some", JoinOptions { rule: random_rule(seed + 130), largest_round: 100_000, on_disk: Some(seed), ..default }),
    ] {
        engines.push((name.into(), make_engine(Options { threads: 3, joins, spill: all_on_disk(1 << 20), record: true, ..Default::default() })));
    }
    random::some_of(seed, engines)
}

// ---- Random joins ----

const NAMES: [&str; 5] = ["a", "b", "c", "d", "e"];

/// Columns that can be joined with others of the same kind.
const KEYS: [&[&str]; 5] = [&["i", "l", "m"], &["s", "t"], &["f", "g"], &["day", "time"], &["money", "price", "i"]];

/// How large a table is.
#[derive(Clone, Copy, Debug)]
struct Size {
    rows: usize,
    /// About how many different keys of each kind it has.
    different: usize,
    /// Whether a third of the rows have the same one.
    is_skewed: bool,
}

impl Size {
    /// `different` is about how many keys all tables together have.
    fn random(different: usize, random: &mut Random) -> Size {
        let rows = *random.pick(&[1, 7, 60, 300, 2049, 5000, 9000]);
        Size { rows, different: different * random.pick(&[1, 2, 2, 4]) / 2, is_skewed: random.below(4) == 0 }
    }

    /// About how many rows match a row of another table.
    fn matches(self) -> f64 {
        self.rows as f64 * (1.0 / self.different as f64 + if self.is_skewed { 0.1 } else { 0.0 })
    }
}

/// A table with some keys of each kind.
fn random_table(Size { rows, different, is_skewed }: Size, random: &mut Random) -> Vec<TestColumn> {
    let texts: Vec<String> = (0..different).map(|i| if i % 3 == 0 { format!("key {i}") } else { format!("a long key with the same start {i}") }).collect();
    let floats = [f64::NAN, 0.0, -0.0, f64::INFINITY, 1.5];
    let has_nulls = random.below(3) == 0;
    // Most keys of a row have the same number, so that there are often rows that match by several of them.
    let numbers: Vec<usize> = (0..rows).map(|_| if is_skewed && random.below(3) == 0 { 0 } else { random.below(different) }).collect();
    let mut column = |name: &str, ty: Type, value: &dyn Fn(usize) -> i64| {
        let nullable = has_nulls || name == "n";
        let values = numbers.iter().map(|number| {
            let number = if random.below(10) == 0 { random.below(different) } else { *number };
            (!nullable || random.below(8) > 0).then(|| value(number))
        });
        TestColumn { name: name.into(), ty, values: values.collect(), texts: if ty == Type::Text { texts.clone() } else { vec![] }, nullable }
    };
    let float = |i: usize| floats.get(i).copied().unwrap_or(i as f64 / 4.0);
    let mut columns = vec![
        column("i", Type::Int32, &|i| i as i64),
        column("l", Type::Int64, &|i| i as i64),
        column("m", Type::Int64, &|i| i as i64 - 3),
        column("s", Type::Text, &|i| i as i64),
        column("t", Type::Text, &|i| i as i64),
        column("f", Type::Float64, &|i| float(i).to_bits() as i64),
        column("g", Type::Float32, &|i| (float(i) as f32).to_bits() as i32 as i64),
        column("day", Type::Date, &|i| 9000 + i as i64),
        column("time", Type::Timestamp, &|i| (9000 + i as i64) * DAY + (i as i64 % 2)),
        column("money", Type::Decimal { digits: 9, scale: 2 }, &|i| i as i64 * 50),
        column("price", Type::Decimal { digits: 15, scale: 2 }, &|i| i as i64 * 50),
        column("n", Type::Int64, &|i| i as i64 * 1001),
    ];
    let numbers = (0..rows).map(|i| Some(i as i64)).collect();
    columns.push(TestColumn::new("v", Type::Int32, numbers, false));
    columns
}

/// A query in parts, so that it can also be asked for in other ways.
struct JoinQuery {
    /// `FROM` and `WHERE`.
    from: String,
    /// Columns whose values are always printed in the same way, those with integers, and all of them.
    columns: Vec<String>,
    numbers: Vec<String>,
    all: Vec<String>,
}

/// The columns of [`random_table`].
const COLUMNS: [&str; 13] = ["i", "l", "m", "s", "t", "f", "g", "day", "time", "money", "price", "n", "v"];

impl JoinQuery {
    /// The same with the whole join in a subquery, which gives all of its columns other names.
    fn in_subquery(self, columns: &[&str], random: &mut Random) -> JoinQuery {
        let tables: Vec<String> = (0..6).map(|i| format!("x{i}")).filter(|table| self.from.contains(&format!(" AS {table}"))).collect();
        let named = |sql: &String| tables.iter().fold(sql.clone(), |sql, table| sql.replace(&format!("{table}."), &format!("q.{table}_")));
        let all = tables.iter().flat_map(|table| columns.iter().map(move |column| (table, column)));
        let from = if random.below(2) == 0 {
            let list: Vec<String> = all.map(|(table, column)| format!("{table}.{column} AS {table}_{column}")).collect();
            format!("(SELECT {} FROM {}) AS q", list.join(", "), self.from)
        } else {
            let (values, names): (Vec<String>, Vec<String>) = all.map(|(table, column)| (format!("{table}.{column}"), format!("{table}_{column}"))).unzip();
            format!("(SELECT {} FROM {}) AS q ({})", values.join(", "), self.from, names.join(", "))
        };
        let list = |list: &[String]| list.iter().map(named).collect();
        JoinQuery { from, columns: list(&self.columns), numbers: list(&self.numbers), all: list(&self.all) }
    }
}

/// A table, or a subquery with the same columns. In some of them, columns are calculated from others.
fn table_or_subquery(table: &str, columns: &[&str], random: &mut Random) -> String {
    let calculated = |column: &str, random: &mut Random| match column {
        // These have the same type.
        "l" if random.below(2) == 0 => "m AS l".into(),
        "m" if random.below(2) == 0 => "l AS m".into(),
        // Not a `CASE`, because we compare each of its values, and then it can't be a key.
        "s" => random.pick(&["s", "t AS s", "substring(t, 1, 28) AS s", "regexp_replace(s, 'start', 'end') AS s", "upper(s) AS s", "(s || '/' || t) AS s"]).to_string(),
        "i" if random.below(2) == 0 => "CASE WHEN v % 4 = 0 THEN 3 ELSE i END AS i".into(),
        other => other.to_string(),
    };
    match random.below(10) {
        5 | 6 => {
            // The latest row of each key, which is read again after it was found.
            let key = random.pick(&["i", "l", "s", "day"]);
            let of = format!("(SELECT * FROM {table} QUALIFY row_number() OVER (PARTITION BY {key} ORDER BY v DESC) = 1)");
            if random.below(2) == 0 {
                return of;
            }
            let list: Vec<String> = columns.iter().map(|column| calculated(column, random)).collect();
            format!("(SELECT {} FROM {of} AS latest{})", list.join(", "), random.pick(&["", " WHERE upper(s) <> 'KEY 3'", " WHERE v % 2 = 0"]))
        }
        0 => format!("(SELECT * FROM {table})"),
        1 => format!("(SELECT * FROM {table} WHERE v % 5 <> {})", random.below(5)),
        2 | 3 => {
            let list: Vec<String> = columns.iter().rev().map(|column| calculated(column, random)).collect();
            let filter = random.pick(&["", " WHERE s <> 'key 3'", " WHERE n IS NOT NULL"]);
            format!("(SELECT {} FROM {table}{filter})", list.join(", "))
        }
        4 => {
            // Each part has some of the rows. What's known about the columns of one of them isn't true for the others.
            let parts = 2 + random.below(2);
            let mut part = |part: usize| {
                let mut value = |column: &&str| match (*column, random.below(4)) {
                    ("i", 0) => "i + 1".into(),
                    ("n", 0) => "NULL".into(),
                    ("l" | "n", 1) => "7".into(),
                    ("t", 0) => "'key 3'".into(),
                    ("t", 1) => "CASE WHEN v % 3 = 0 THEN s ELSE 'key 6' END".into(),
                    ("money", 0) => "3".into(),
                    ("f", 0) => "v / 4".into(),
                    _ => calculated(column, random),
                };
                let list: Vec<String> = columns.iter().map(&mut value).collect();
                // The last kind has to be stored first.
                let filter = match random.below(5) {
                    0 => format!("v % {parts} = {part} AND s <> 'key 3'"),
                    1 => format!("v % {parts} = {part} AND i > 2 LIMIT 100000"),
                    _ => format!("v % {parts} = {part}"),
                };
                format!("(SELECT {} FROM {table} WHERE {filter})", list.join(", "))
            };
            let first = columns.join(", ");
            let parts: Vec<String> = (0..parts).map(&mut part).collect();
            // The names are those of the first one.
            format!("(SELECT * FROM (SELECT {first} FROM {table} WHERE v < 0 UNION ALL {}) AS parts)", parts.join(" UNION ALL "))
        }
        _ => table.into(),
    }
}

fn join_query(sizes: &[Size], columns: &[&str], random: &mut Random) -> JoinQuery {
    // Tables whose combinations would be far too many are left out.
    let mut tables: Vec<usize> = vec![random.below(sizes.len())];
    let mut expected = sizes[tables[0]].rows as f64;
    let count = 2 + random.below(4);
    for _ in 0..20 {
        let table = random.below(sizes.len());
        let more = expected * sizes[table].matches();
        if tables.len() < count && more < 20_000.0 {
            expected = more.max(1.0);
            tables.push(table);
        }
    }
    if tables.len() == 1 {
        tables.push(tables[0]);
    }
    let names: Vec<String> = (0..tables.len()).map(|i| format!("x{i}")).collect();
    let shape = random.below(4);
    let equality = |a: usize, b: usize, random: &mut Random| {
        let kind = random.pick(&KEYS);
        let (left, right) = (random.pick(kind), random.pick(kind));
        // Now and then, something is calculated.
        match random.below(12) {
            0 => format!("extract(month FROM {}.day) = extract(month FROM {}.time)", names[a], names[b]),
            1 => format!("substring({}.s, 1, 5) = substring({}.t, 1, 5) AND {}.i = {}.l", names[a], names[b], names[a], names[b]),
            2 => format!("{}.{left} = {}.{right}", names[b], names[a]),
            _ => format!("{}.{left} = {}.{right}", names[a], names[b]),
        }
    };
    // The conditions that connect each table with the ones before.
    let mut on: Vec<Vec<String>> = vec![vec![]];
    for i in 1..tables.len() {
        let other = match shape {
            0 => i - 1,
            1 => 0,
            _ => random.below(i),
        };
        on.push((0..1 + random.below(5) / 4).map(|_| equality(other, i, random)).collect());
    }
    if shape == 2 && tables.len() > 2 {
        for _ in 0..1 + random.below(2) {
            let b = 1 + random.below(tables.len() - 1);
            let condition = equality(random.below(b), b, random);
            on[b].push(condition);
        }
    }
    // The same key everywhere.
    if shape == 3 && random.below(2) == 0 {
        (1..tables.len()).for_each(|i| on[i] = vec![format!("{}.i = {}.l", names[i - 1], names[i])]);
        (2..tables.len()).for_each(|i| on[i].push(format!("{}.l = {}.i", names[i - 1], names[i - 1])));
    }
    let mut filters = vec![];
    for name in &names {
        filters.extend(match random.below(12) {
            0 => Some(format!("{name}.v < {}", random.below(2000))),
            1 => Some(format!("{name}.s LIKE '%{}%'", random.below(10))),
            2 => Some(format!("{name}.n IS NOT NULL")),
            3 => Some(format!("{name}.i <> {}", random.below(5))),
            4 => Some(format!("({name}.i < 20 OR {name}.t = 'key 3')")),
            _ => None,
        });
    }
    let (first, second) = (random.pick(&names).clone(), random.pick(&names).clone());
    filters.extend(match random.below(9) {
        0 => Some(format!("{first}.v < {second}.v")),
        1 => Some(format!("({first}.i < 5 OR {second}.i > 7)")),
        2 => Some(format!("{first}.s <= {second}.t")),
        3 => Some(format!("{first}.l + {second}.l <> 7")),
        4 => Some(format!("length(substring({first}.t, 3, 9)) <= length({second}.s)")),
        6 => Some(format!("({first}.s || {second}.i) <> ({second}.t || {first}.i)")),
        5 => Some(format!("({first}.s LIKE '%1%' OR {second}.n IS NULL OR substring(substring({second}.t, 2), 2, 3) = 'y 1')")),
        _ => None,
    });
    let mut from = String::new();
    let uses_on = random.below(2) == 0;
    for (i, table) in tables.iter().enumerate() {
        let table = format!("{} AS {}", table_or_subquery(NAMES[*table], columns, random), names[i]);
        from += &match i {
            0 => table,
            _ if uses_on => format!(" JOIN {table} ON {}", on[i].join(" AND ")),
            _ => format!(", {table}"),
        };
    }
    if !uses_on {
        filters.extend(on.concat());
    }
    if !filters.is_empty() {
        from += &format!(" WHERE {}", filters.join(" AND "));
    }
    // Functions of strings, also of what other functions return, and with columns of two tables.
    let functions = names.iter().enumerate().flat_map(|(i, name)| {
        let other = &names[(i + 1) % names.len()];
        [
            format!("substring({name}.s, 2, 20)"),
            format!("length(substring({name}.t, 3, 9))"),
            format!("regexp_replace(substring({name}.s, 2), '[0-9]+', 'some number')"),
            format!("({name}.s || ' of ' || {name}.i)"),
            format!("upper({name}.t || {name}.n)"),
            format!("CASE WHEN {name}.s < {other}.t THEN {name}.s ELSE {other}.s END"),
        ]
    });
    let functions: Vec<String> = functions.collect();
    let of = |columns: &[&str]| names.iter().flat_map(|name| columns.iter().map(move |column| format!("{name}.{column}"))).collect::<Vec<String>>();
    let printed = [of(&["i", "l", "s", "t", "day", "time", "money", "n", "v"]), functions].concat();
    let query = JoinQuery { from, columns: printed, numbers: of(&["i", "l", "m", "n", "v"]), all: of(&["i", "l", "s", "t", "f", "g", "day", "time", "money", "price", "n", "v"]) };
    if random.below(4) == 0 { query.in_subquery(columns, random) } else { query }
}

/// Some tables that are joined in brackets, or without if they are all that there is.
struct Joined {
    sql: String,
    /// The ones that can still be used after that.
    names: Vec<String>,
    /// About how many rows there are.
    rows: f64,
}

/// Joins of all kinds, also in brackets, with any conditions. Most of them have an equality.
fn random_tree(sizes: &[Size], joins: usize, next: &mut usize, random: &mut Random) -> Joined {
    let table = |joins: usize, next: &mut usize, random: &mut Random| {
        if joins > 0 && *next < 5 && random.below(4) == 0 {
            let Joined { sql, names, rows } = random_tree(sizes, 1 + random.below(joins), next, random);
            return Joined { sql: format!("({sql})"), names, rows };
        }
        let number = random.below(sizes.len());
        *next += 1;
        let name = format!("x{}", *next - 1);
        let source = if random.below(3) == 0 { table_or_subquery(NAMES[number], &COLUMNS, random) } else { NAMES[number].into() };
        Joined { sql: format!("{source} AS {name}"), names: vec![name], rows: sizes[number].rows as f64 }
    };
    let is_outermost = *next == 0;
    let mut all = table(joins, next, random);
    // A side of the last equality. Several joins with the same one can share a stored table, whatever other conditions they have. And if it's
    // the right side, there are two tables with the same key that the next one could be looked up from.
    let mut last: Option<(String, &str, &[&str])> = None;
    for number in 0..joins {
        // With `IN` in the condition of an outer join, DuckDB crashes if some other join comes after that. See docs/other_engine_bugs.md.
        let can_have_in = is_outermost && number == joins - 1;
        let other = table(joins - 1, next, random);
        // Each row has about as many matches as there are rows with the same key. Some of them have more.
        let different = sizes.iter().map(|size| size.different).min().unwrap() as f64;
        let is_skewed = sizes.iter().any(|size| size.is_skewed);
        let pairs = all.rows * other.rows * (1.0 / different + if is_skewed { 0.1 } else { 0.0 });
        let kinds = ["SEMI JOIN", "ANTI JOIN", "JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"];
        let kind = random.pick(if pairs < 20_000.0 { &kinds } else { &kinds[..2] });
        let (mut left, right) = (random.pick(&all.names).clone(), random.pick(&other.names).clone());
        let same = last.clone().filter(|(table, ..)| all.names.contains(table) && random.below(2) == 0);
        left = same.as_ref().map_or(left, |(table, ..)| table.clone());
        let mut on = vec![];
        for _ in 0..1 + random.below(5) / 4 {
            let (a, of) = same.as_ref().map_or_else(|| { let of = random.pick(&KEYS); (*random.pick(of), *of) }, |(_, a, of)| (*a, *of));
            let b = random.pick(of);
            last = Some(if random.below(2) == 0 { (left.clone(), a, of) } else { (right.clone(), b, of) });
            // Text can also be calculated, on one side or on both.
            let of_text = |name: &str, column: &str, random: &mut Random| match random.below(5) {
                3 => format!("coalesce({name}.{column}, 'key 3')"),
                0 => format!("upper({name}.{column})"),
                1 => format!("{name}.{column} || '!'"),
                2 => format!("CASE WHEN {name}.v % 3 = 0 THEN 'key 3' ELSE {name}.{column} END"),
                _ => format!("{name}.{column}"),
            };
            on.push(match random.below(8) {
                _ if a == "s" && random.below(3) == 0 => {
                    // Mostly in the same way, or there would hardly be any matches.
                    let mut same = Random(random.next());
                    let on_left = of_text(&left, a, &mut Random(same.0));
                    let on_right = if random.below(3) > 0 { of_text(&right, b, &mut same) } else { of_text(&right, b, random) };
                    format!("{on_left} = {on_right}")
                }
                0 if random.below(2) == 0 => format!("({left}.{a} = {right}.{b} OR ({left}.{a} IS NULL AND {right}.{b} IS NULL))"),
                0 => format!("{left}.{a} IS NOT DISTINCT FROM {right}.{b}"),
                1 => format!("{right}.{b} = {left}.{a}"),
                // Null is a value like any other there.
                2 if KEYS[..2].contains(&of) => format!("ARRAY[{left}.{a}] = ARRAY[{right}.{b}]"),
                _ => format!("{left}.{a} = {right}.{b}"),
            });
        }
        let is_by_pairs = random.below(5) == 0 && all.rows * other.rows < 1e6;
        if is_by_pairs {
            let (a, b) = (random.pick(&["i", "l", "m", "v"]), random.pick(&["i", "l", "m", "v"]));
            on = vec![match random.below(if can_have_in { 17 } else { 15 }) {
                // Only about one of the sides, so it says for each row whether it matches all of the other side or none.
                12 => format!("{left}.{a} {}", random.pick(&["< 9", "IS NULL", "% 3 = 0"])),
                13 => format!("{left}.v % 2 = 0 AND {right}.{b} IS NULL"),
                14 => format!("{}.v % 3 > 0 AND {left}.{a} <= {right}.{b}", random.pick(&all.names)),
                15 => random_in(&left, sizes, 1, random),
                16 => random_in(&right, sizes, 1, random),
                0 => format!("{left}.{a} BETWEEN {right}.{b} AND {right}.v + 5"),
                1 => format!("{right}.{b} BETWEEN {left}.{a} - 2 AND {left}.{a} + 2"),
                2 => format!("({left}.{a} = {right}.{b} OR {left}.s = {right}.t)"),
                3 => format!("{left}.{a} <> {right}.{b}"),
                4 => format!("{left}.s > {right}.t"),
                // Then nothing is needed of a table just for joining it.
                5 => "true".into(),
                8 | 9 => format!("{right}.v < {}", random.below(2000)),
                6 => format!("{left}.f >= {right}.g AND {left}.f <= {right}.f"),
                10 => format!("greatest({left}.{a}, 1) = greatest({right}.{b}, 1)"),
                11 => is_nullable(&format!("{left}.{a}"), &format!("{right}.{b}"), random),
                _ => format!("{left}.{a} {} {right}.{b}", random.pick(&["<", "<=", ">", ">="])),
            }];
        }
        if random.below(2) == 0 {
            let other = random.pick(&all.names);
            let numbers = [(&left, "i"), (&right, "l")].map(|(name, column)| format!("{name}.{column}"));
            let texts = [(&left, "s"), (&right, "t")].map(|(name, column)| format!("{name}.{column}"));
            on.push(match random.below(if can_have_in { 28 } else { 26 }) {
                26 => random_in(&left, sizes, 2, random),
                27 => random_in(&right, sizes, 2, random),
                24 => format!("{left}.n IS DISTINCT FROM {right}.n"),
                25 => format!("({left}.i IS NOT DISTINCT FROM {right}.l) IS NOT TRUE"),
                0 => format!("{left}.v < {right}.v"),
                1 => format!("{left}.v % 3 = 0"),
                2 => format!("{right}.v % 3 > 0"),
                3 => format!("{left}.i <> {right}.i"),
                4 => format!("{left}.s <= {right}.t"),
                5 => format!("({left}.v < 100 OR {right}.n IS NULL)"),
                6 => format!("{right}.s LIKE '%1%'"),
                7 => format!("{left}.l + {right}.l <> 7"),
                8 => format!("length(substring({left}.t, 3, 9)) <= length({right}.s)"),
                9 => format!("{other}.v > {right}.v"),
                10 => format!("{right}.n IS NULL"),
                // Often null, so that this isn't always known for rows that are looked up by something else.
                11 => format!("{left}.l BETWEEN {right}.v - 40 AND {right}.v + 40"),
                12 => format!("{right}.l + 3 > {left}.v"),
                13 => format!("{left}.l < {right}.v"),
                14 => format!("{left}.s || {right}.t > 'key 2'"),
                15 => format!("upper({left}.s) <> upper({right}.t)"),
                16 => format!("CASE WHEN {left}.v % 2 = 0 THEN {left}.s ELSE 'key 3' END <= {right}.t || '!'"),
                17 => format!("CASE WHEN {left}.s = CASE WHEN {left}.v > 5 THEN {left}.t ELSE 'key 1' END THEN {left}.v END < {right}.v"),
                18 => format!("{left}.v > CASE WHEN {right}.s <> {right}.t THEN {right}.v ELSE {right}.l END"),
                19 => format!("{} > 2", of_nullable(&numbers[0], &numbers[1], false, random)),
                20 => format!("{} <> 'key 3'", of_nullable(&texts[1], &texts[0], true, random)),
                21 => is_nullable(&numbers[1], &numbers[0], random),
                22 => is_nullable(&texts[0], &texts[1], random),
                _ => format!("{left}.n IS NOT NULL"),
            });
        }
        // DuckDB gets these wrong if they have both a range and another condition, but no key. See docs/other_engine_bugs.md.
        let has_range = on.iter().any(|condition| condition.contains(" AND "));
        if is_by_pairs && has_range && ["SEMI JOIN", "ANTI JOIN"].contains(kind) {
            on.truncate(1);
        }
        let is_plain = random.below(6) == 0 && all.names.len() == 1 && other.names.len() == 1;
        let on = if is_plain { "USING (i)".into() } else { format!("ON {}", on.join(" AND ")) };
        let keeps_right = *kind != "SEMI JOIN" && *kind != "ANTI JOIN";
        all = Joined {
            sql: format!("{} {kind} {} {on}", all.sql, other.sql),
            names: if keeps_right { [all.names, other.names].concat() } else { all.names },
            rows: if keeps_right { pairs.max(all.rows).max(other.rows) } else { all.rows },
        };
    }
    all
}

/// Whether a value is `IN` a table, often with more of these within the subquery. All of them can be null.
fn random_in(name: &str, sizes: &[Size], depth: usize, random: &mut Random) -> String {
    let number = random.below(sizes.len());
    let (own, columns) = (format!("{name}_{depth}"), ["i", "l", "m"]);
    let (value, column) = (random.pick(&columns), random.pick(&columns));
    let mut conditions = vec![];
    if depth < 3 && random.below(3) > 0 {
        conditions.push(random_in(&own, sizes, depth + 1, random));
    }
    match random.below(8) {
        0 => conditions.push(format!("{own}.t = {name}.t")),
        1 => conditions.push(format!("{own}.v % 5 > 1")),
        2 if sizes[number].rows < 1000 => conditions.push(format!("{own}.v < {name}.v")),
        3 => conditions.push(format!("{own}.{column} IS NOT NULL")),
        _ => {}
    }
    let filter = if conditions.is_empty() { String::new() } else { format!(" WHERE {}", conditions.join(random.pick(&[" AND ", " AND ", " OR "]))) };
    let not = if random.below(3) > 0 { "NOT " } else { "" };
    match random.below(8) {
        0 => format!("{not}EXISTS (SELECT * FROM {} AS {own}{filter})", NAMES[number]),
        1 => format!("({name}.{value} IN (SELECT {own}.{column} FROM {} AS {own}{filter})) IS {not}NULL", NAMES[number]),
        2 => format!("{name}.{value} {not}IN (SELECT 5 FROM {} AS {own}{filter})", NAMES[number]),
        _ => format!("{name}.{value} {not}IN (SELECT {own}.{column} FROM {} AS {own}{filter})", NAMES[number]),
    }
}

/// A query with joins of all kinds.
fn query_of_all_kinds(sizes: &[Size], random: &mut Random) -> JoinQuery {
    let joins = 1 + random.below(3);
    let Joined { sql, names, .. } = random_tree(sizes, joins, &mut 0, random);
    let mut filters = vec![];
    for _ in 0..random.below(5) / 2 {
        let (a, b) = (random.pick(&names), random.pick(&names));
        let numbers = [(a, "i"), (b, "m")].map(|(name, column)| format!("{name}.{column}"));
        let texts = [(a, "t"), (b, "s")].map(|(name, column)| format!("{name}.{column}"));
        filters.push(match random.below(31) {
            27 => format!("{a}.i IS NOT DISTINCT FROM {b}.l"),
            28 => format!("{a}.s IS DISTINCT FROM {b}.s"),
            29 => format!("{a}.n IS DISTINCT FROM 1"),
            0 => format!("{a}.v < {}", random.below(2000)),
            1 => format!("{a}.i IS NULL"),
            2 => format!("{a}.s IS NOT NULL"),
            3 => format!("coalesce({a}.i, 3) = 3"),
            4 => format!("({a}.v IS NULL OR {b}.v < 1000)"),
            5 => format!("({a}.s LIKE '%1%' OR {b}.n IS NULL)"),
            6 => format!("{a}.v <= {b}.v"),
            7 => format!("({a}.i > 3) IS NOT TRUE"),
            8 => format!("{a}.l + {b}.l <> 7"),
            // With several of these, the range of each table can depend on the rows of another one.
            9 => format!("{a}.v BETWEEN {b}.v - 300 AND {b}.v + 300"),
            10 => format!("{a}.l >= {b}.v - 9"),
            11 => format!("{b}.i > {a}.i - 2"),
            12 => format!("{a}.v < {b}.l + 100"),
            13 => format!("coalesce({a}.s, 'none') || {b}.t LIKE '%key 1%'"),
            14 => format!("CASE WHEN {a}.s = {a}.t THEN {a}.v ELSE 7 END < {b}.v"),
            15 => format!("upper({a}.t) >= {b}.s || 'x'"),
            16..19 => random_in(a, sizes, 0, random),
            19 | 20 => format!("{} < 9", of_nullable(&numbers[0], &numbers[1], false, random)),
            21 | 22 => format!("{} >= 'key 3'", of_nullable(&texts[0], &texts[1], true, random)),
            23..25 => is_nullable(&numbers[0], &numbers[1], random),
            25..27 => is_nullable(&texts[0], &texts[1], random),
            _ => format!("CASE WHEN {a}.v IS NULL THEN {b}.i > 2 ELSE {a}.i < 9 END"),
        });
    }
    joined(if filters.is_empty() { sql } else { format!("{sql} WHERE {}", filters.join(" AND ")) }, names, random)
}

/// Asks for the columns of these tables, and for functions of them.
fn joined(from: String, names: Vec<String>, random: &mut Random) -> JoinQuery {
    let functions = names.iter().flat_map(|name| {
        let other = random.pick(&names);
        [
            format!("substring({name}.s, 2, 20)"), format!("coalesce({name}.t, 'no text')"), format!("{name}.v IS NULL"),
            of_nullable(&format!("{name}.i"), &format!("{other}.l"), false, random), of_nullable(&format!("{name}.s"), &format!("{other}.t"), true, random),
        ]
    });
    let functions: Vec<String> = functions.collect();
    let of = |columns: &[&str]| names.iter().flat_map(|name| columns.iter().map(move |column| format!("{name}.{column}"))).collect::<Vec<String>>();
    let columns = [of(&["i", "l", "s", "t", "day", "time", "money", "n", "v"]), functions].concat();
    JoinQuery { from, columns, numbers: of(&["i", "l", "m", "n", "v"]), all: of(&["i", "l", "s", "t", "f", "g", "day", "time", "money", "price", "n", "v"]) }
}

/// A join whose condition is also about just one of its sides, or only about that. Each side has one or two tables with the same key, all of which can be null.
fn query_about_one_side(sizes: &[Size], random: &mut Random) -> JoinQuery {
    // The tables of one side, their columns for each key, and about how many rows it has. The tables usually share a key that the other side is joined by, too.
    let side = |names: [&str; 2], keys: &[&[&str]; 2], random: &mut Random| {
        let number = random.below(sizes.len());
        let mut rows = sizes[number].rows as f64;
        let columns: [[String; 2]; 2] = names.map(|name| keys.map(|of| format!("{name}.{}", random.pick(of))));
        let mut tables = vec![names[0].to_string()];
        let mut sql = format!("{} AS {}", NAMES[number], names[0]);
        let other = random.below(sizes.len());
        if random.below(2) == 0 && rows * sizes[other].matches() < 5000.0 {
            rows = (rows * sizes[other].matches()).max(rows);
            tables.push(names[1].into());
            let on: Vec<String> = (0..1 + random.below(2)).map(|key| format!("{} = {}", columns[0][key], columns[1][key])).collect();
            sql = format!("{sql} {} {} AS {} ON {}", random.pick(&["JOIN", "JOIN", "JOIN", "LEFT JOIN"]), NAMES[other], names[1], on.join(" AND "));
        }
        (sql, tables, columns, rows)
    };
    let of_keys = [*random.pick(&KEYS), *random.pick(&KEYS)];
    let (left, lefts, left_columns, left_rows) = side(["x0", "x1"], &of_keys, random);
    let (mut right, mut rights, right_columns, mut right_rows) = side(["x2", "x3"], &of_keys, random);
    let matches = |rows: f64| rows / sizes.iter().map(|size| size.different).min().unwrap() as f64;
    let smallest = (0..sizes.len()).min_by_key(|table| sizes[*table].rows).unwrap();
    if left_rows * matches(right_rows) > 50_000.0 {
        (right, rights, right_rows) = (format!("{} AS x2", NAMES[smallest]), vec!["x2".into()], sizes[smallest].rows as f64);
    }
    let mut on = vec![];
    // Without a key, each row matches all of the other side or none.
    if random.below(4) > 0 || left_rows * right_rows > 100_000.0 {
        for key in 0..1 + random.below(2) {
            let (a, b) = (&left_columns[random.below(lefts.len())][key], &right_columns[random.below(rights.len())][key]);
            on.push(if random.below(2) == 0 { format!("{a} IS NOT DISTINCT FROM {b}") } else { format!("{a} = {b}") });
        }
    }
    // Conditions that are true, false or null, and some that could fail, but don't.
    let about = |name: &str, random: &mut Random| match random.below(12) {
        0 => format!("{name}.v % 3 > 0"),
        1 => format!("{name}.i < 9"),
        2 => format!("{name}.n > 3003"),
        3 => format!("{name}.{} IS NULL", random.pick(&["i", "l", "n", "s"])),
        4 => format!("{name}.{} IS NOT NULL", random.pick(&["i", "l", "n", "s"])),
        5 => format!("({name}.n > 3003) IS NOT TRUE"),
        6 => format!("{name}.s LIKE '%1%'"),
        7 => format!("({name}.i = 3 OR {name}.n IS NULL)"),
        8 => format!("CAST(replace(replace({name}.s, 'a long key with the same start ', ''), 'key ', '') AS INTEGER) % 2 = 0"),
        9 => format!("{name}.l * 1000000007 % 5 > 1"),
        _ => random_in(name, sizes, 2, random),
    };
    let about_left = *random.pick(&[0, 1, 2, 2]);
    for _ in 0..1 + random.below(3) {
        let names = if random.below(2) < about_left { &lefts } else { &rights };
        on.push(about(random.pick(names), random));
    }
    if random.below(5) == 0 {
        on.push(format!("{}.v {} {}.v", random.pick(&lefts), random.pick(&["<", "<>", ">="]), random.pick(&rights)));
    }
    let on = on.join(" AND ");
    let [left, right] = [(left, &lefts), (right, &rights)].map(|(sql, tables)| if tables.len() > 1 { format!("({sql})") } else { sql });
    let (name, other) = (random.pick(&lefts), random.pick(&rights));
    let (value, of) = (random.pick(&["i", "l", "m"]), random.pick(&["i", "l", "m"]));
    let not = random.pick(&["", "NOT "]);
    let kind = random.below(10);
    let from = match kind {
        0..3 => format!("{left} LEFT JOIN {right} ON {on}"),
        3 => format!("{left} RIGHT JOIN {right} ON {on}"),
        4..6 => format!("{left} FULL JOIN {right} ON {on}"),
        6 => format!("{left} ANTI JOIN {right} ON {on}"),
        7 => format!("{left} SEMI JOIN {right} ON {on}"),
        8 => format!("{left} WHERE {name}.v % 7 = 3 OR {not}EXISTS (SELECT * FROM {right} WHERE {on})"),
        _ => format!("{left} WHERE {}", match random.below(3) {
            0 => format!("{name}.{value} NOT IN (SELECT {other}.{of} FROM {right} WHERE {on})"),
            1 => format!("({name}.{value} IN (SELECT {other}.{of} FROM {right} WHERE {on})) IS {not}NULL"),
            _ => format!("({name}.v % 7 = 3 OR {name}.{value} NOT IN (SELECT {other}.{of} FROM {right} WHERE {on}))"),
        }),
    };
    joined(from, if kind < 6 { [lefts, rights].concat() } else { lefts }, random)
}

/// Tables with a condition that all of their pairs have to be compared for, and other tables that are joined with these before, after or around it.
fn query_comparing_pairs(sizes: &[Size], random: &mut Random) -> JoinQuery {
    let few = |random: &mut Random| {
        let possible: Vec<usize> = (0..sizes.len()).filter(|table| sizes[*table].rows <= 300).collect();
        if possible.is_empty() { (0..sizes.len()).min_by_key(|table| sizes[*table].rows).unwrap() } else { *random.pick(&possible) }
    };
    let (first, second) = (few(random), few(random));
    let mut rows = (sizes[first].rows.max(1) * sizes[second].rows.max(1)) as f64;
    let compared = |random: &mut Random| match random.below(12) {
        0 => "x0.s || x1.t > 'key 2'".into(),
        1 => "x1.s LIKE '%' || x0.i || '%'".into(),
        2 => "x0.s NOT LIKE '%' || x1.i || '%'".into(),
        3 => "x0.l + x1.l <> 7".into(),
        4 => "(x0.v + x1.v) % 7 = 3".into(),
        5 => "coalesce(x0.s, 'none') || coalesce(x1.t, 'none') LIKE '%1%n%'".into(),
        6 => "upper(x0.s) <> upper(x1.t)".into(),
        7 => "(x0.i = x1.l OR x0.s = x1.t)".into(),
        // It could fail, but doesn't.
        8 => "CAST(x0.v || '' || x1.v AS BIGINT) % 3 = 0".into(),
        9 => "x0.v < x1.v AND x0.s <> x1.s".into(),
        10 => is_nullable("x0.i", "x1.l", random),
        _ => "contains(x1.s, x0.s)".to_string(),
    };
    let kinds = ["JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "LEFT JOIN", "FULL JOIN", "SEMI JOIN", "ANTI JOIN"];
    let kind = *random.pick(&kinds);
    let mut on = compared(random);
    match random.below(8) {
        0 => on += " AND x0.i = x1.m",
        1 => on += " AND x0.v % 3 > 0",
        2 => on += " AND x1.n IS NOT NULL",
        3 => on = format!("{on} AND {}", compared(random)),
        _ => {}
    }
    let (first_table, second_table) = (format!("{} AS x0", NAMES[first]), format!("{} AS x1", NAMES[second]));
    let has_second = !["SEMI JOIN", "ANTI JOIN"].contains(&kind);
    // The other tables, each with how it's joined with one of these. `None` if there would be too many rows, which take DuckDB too long.
    let mut names = vec!["x0".to_string()];
    let mut join = |number: usize, to: &str, random: &mut Random| -> Option<(String, String, String)> {
        let name = format!("x{number}");
        let has_key = random.below(4) > 0;
        // All rows so far can have the key that a third of a skewed table has.
        let with = |table: usize| {
            let Size { rows: count, different, is_skewed } = sizes[table];
            let matches = count as f64 / if !has_key { 1.0 } else if is_skewed { 3.0 } else { different as f64 };
            rows * matches.max(1.0)
        };
        let possible: Vec<usize> = (0..sizes.len()).filter(|table| with(*table) <= 500_000.0).collect();
        if possible.is_empty() {
            return None;
        }
        let table = *random.pick(&possible);
        rows = with(table);
        let of = random.pick(&KEYS);
        let on = match random.below(3) {
            _ if has_key => format!("{to}.{} = {name}.{}", random.pick(of), random.pick(of)),
            0 => format!("{name}.v % 5 = 1"),
            1 => format!("{to}.v < {name}.v"),
            _ => "true".into(),
        };
        let on = if random.below(3) == 0 { format!("{on} AND {name}.v % 3 <> 1") } else { on };
        Some((random.pick(&["JOIN", "JOIN", "LEFT JOIN", "LEFT JOIN", "SEMI JOIN", "ANTI JOIN"]).to_string(), format!("{} AS {name}", NAMES[table]), on))
    };
    let mut sql = first_table;
    let is_around = random.below(4) == 0;
    if !is_around && random.below(2) == 0 && let Some((kind, table, on)) = join(2, "x0", random) {
        sql = format!("{sql} {kind} {table} ON {on}");
        names.extend((!["SEMI JOIN", "ANTI JOIN"].contains(&&kind[..])).then(|| "x2".into()));
    }
    sql = format!("{sql} {kind} {second_table} ON {on}");
    names.extend(has_second.then(|| "x1".into()));
    if is_around && let Some((kind, table, on)) = join(2, random.pick(&names).clone().as_str(), random) {
        // Its own rows are the ones that stay.
        let kind = if kind.starts_with("LEFT") { "LEFT JOIN" } else { "JOIN" };
        sql = format!("{table} {kind} ({sql}) ON {on}");
        names.push("x2".into());
    }
    for number in 3..3 + random.below(3) {
        let Some((kind, table, on)) = join(number, random.pick(&names).clone().as_str(), random) else { continue };
        sql = format!("{sql} {kind} {table} ON {on}");
        names.extend((!["SEMI JOIN", "ANTI JOIN"].contains(&&kind[..])).then(|| format!("x{number}")));
    }
    if random.below(3) == 0 {
        let name = random.pick(&names).clone();
        sql += &format!(" WHERE {}", random.pick(&["x0.v % 4 > 0".to_string(), format!("{name}.v IS NULL"), format!("coalesce({name}.v, 1) % 2 = 1")]));
    }
    joined(sql, names, random)
}

/// What to check: all rows in any order, rows in order, or that some rows are among all of them.
enum Asked {
    AnyOrder(String),
    Sorted(Box<RowQuery>),
    Some { sql: String, all: String, limit: usize, offset: usize },
}

fn ask(JoinQuery { from, columns, numbers, all }: &JoinQuery, random: &mut Random) -> Asked {
    let some = |from: &[String], random: &mut Random| (0..1 + random.below(4)).map(|_| random.pick(from).clone()).collect::<Vec<_>>();
    let mut aggregates = vec!["count(*)".to_string()];
    for _ in 0..random.below(4) {
        aggregates.push(match random.below(6) {
            0 => format!("{}({})", random.pick(&["min", "max"]), if random.below(2) == 0 { random.pick(all) } else { random.pick(columns) }),
            1 => format!("count({})", random.pick(all)),
            2 => format!("avg({})", random.pick(numbers)),
            3 => {
                let of = if random.below(2) == 0 { all } else { columns };
                format!("count(DISTINCT {})", random.pick(of))
            }
            4 => format!("{}(DISTINCT {})", random.pick(&["sum", "avg"]), random.pick(numbers)),
            _ => format!("sum({})", random.pick(numbers)),
        });
    }
    let aggregates = aggregates.join(", ");
    let distinct = random.pick(&["", "", "DISTINCT "]);
    match random.below(8) {
        0 => Asked::AnyOrder(format!("SELECT {aggregates} FROM {from}")),
        // It makes no difference how often a row comes, and nothing is needed of most tables.
        6 | 7 => {
            // Within a subquery, they are called `q.x0_i` instead of `x0.i`.
            let one = random.pick(all);
            let table = &one[..=one.rfind(['.', '_']).expect("all columns have a table")];
            let own: Vec<String> = all.iter().filter(|column| column.starts_with(table)).cloned().collect();
            let keys = if random.below(2) == 0 { some(&own, random).join(", ") } else { String::new() };
            let functions = ["min", "max", "count(DISTINCT"].map(|name| format!("{name}{}{})", if name.contains('(') { " " } else { "(" }, random.pick(&own)));
            let outputs = [if random.below(3) == 0 { functions[..random.below(2)].join(", ") } else { functions.join(", ") }, keys.clone()];
            let outputs = outputs.into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(", ");
            let outputs = if outputs.is_empty() { format!("max({table}v)") } else { outputs };
            Asked::AnyOrder(format!("SELECT {outputs} FROM {from}{}", if keys.is_empty() { String::new() } else { format!(" GROUP BY {keys}") }))
        }
        1 | 2 => {
            let keys = some(if random.below(2) == 0 { all } else { columns }, random).join(", ");
            let having = random.pick(&["", "", " HAVING count(*) > 1"]);
            Asked::AnyOrder(format!("SELECT {keys}, {aggregates} FROM {from} GROUP BY {keys}{having}"))
        }
        3 => Asked::AnyOrder(format!("SELECT {distinct}{} FROM {from}", some(all, random).join(", "))),
        4 => {
            let outputs = some(columns, random);
            let list = outputs.join(", ");
            let keys = outputs.iter().map(|key| format!("{key}{}", random.pick(&["", " DESC", " NULLS FIRST"]))).collect::<Vec<_>>().join(", ");
            let limit = (random.below(3) > 0).then(|| *random.pick(&[1, 10, 1000]));
            let end = limit.map_or(String::new(), |limit| format!(" LIMIT {limit}"));
            let sql = format!("SELECT {list} FROM {from} ORDER BY {keys}{end}");
            let all = format!("SELECT {list}, false, {list} FROM {from} ORDER BY {keys}");
            Asked::Sorted(Box::new(RowQuery { sql, all, outputs: outputs.len(), sorts: true, grouped: false, offset: 0, limit }))
        }
        _ => {
            let (limit, offset) = (*random.pick(&[0, 1, 10, 3000]), *random.pick(&[0, 0, 5]));
            let all = format!("SELECT {distinct}{} FROM {from}", some(columns, random).join(", "));
            Asked::Some { sql: format!("{all} LIMIT {limit} OFFSET {offset}"), all, limit, offset }
        }
    }
}

impl Asked {
    /// The query for DuckDB.
    fn all(&self) -> &String {
        match self {
            Asked::AnyOrder(sql) => sql,
            Asked::Sorted(query) => &query.all,
            Asked::Some { all, .. } => all,
        }
    }

    fn sql(&self) -> &String {
        match self {
            Asked::AnyOrder(sql) | Asked::Some { sql, .. } => sql,
            Asked::Sorted(query) => &query.sql,
        }
    }

    /// Returns whether it could be checked.
    fn check(&self, name: &str, engine: &Engine, expected: &[Row]) -> bool {
        let Some(result) = query_in_time(name, engine, self.sql()) else { return false };
        match self {
            Asked::AnyOrder(sql) => check(&format!("{sql} -- {name}"), result, expected),
            Asked::Sorted(query) => check_rows(name, query, result, &Ok(expected.to_vec())),
            Asked::Some { sql, limit, offset, .. } => {
                let context = format!("{sql} -- {name}");
                let mut ours = cells(&result.unwrap_or_else(|error| panic!("{context}: {error}")));
                assert_eq!(ours.len(), expected.len().saturating_sub(*offset).min(*limit), "{context}: the number of rows");
                ours.sort();
                let mut all = expected.to_vec();
                all.sort();
                let mut possible = all.iter();
                assert!(ours.iter().all(|row| possible.any(|other| other == row)), "{context}: there's a row that doesn't exist");
            }
        }
        true
    }
}

/// Some orders go through far more rows than the usual one. `None` if that takes too long.
pub fn query_in_time(name: &str, engine: &Engine, sql: &str) -> Option<runtime::Result<runtime::QueryResult>> {
    if name == "default" {
        return Some(engine.query(sql));
    }
    let (cancel, (done, is_done)) = (&Cancel::new(), channel::<()>());
    std::thread::scope(|scope| {
        scope.spawn(move || {
            if is_done.recv_timeout(Duration::from_secs(5)) == Err(RecvTimeoutError::Timeout) {
                cancel.cancel();
            }
        });
        let result = engine.query_with(sql, cancel);
        drop(done);
        Some(result).filter(|result| !matches!(result, Err(Error::Cancelled)))
    })
}

/// Those with at most 100,000 rows. The others take too long, and all of their rows would be in memory several times.
fn with_few_rows(asked: Vec<Asked>, setup: &str) -> Vec<Asked> {
    let counts = results(setup, &asked.iter().map(|asked| format!("SELECT count(*) FROM ({})", asked.all())).collect::<Vec<_>>());
    let (asked, counts) = that_duckdb_can_run(asked, counts, |asked| asked.all());
    let is_small = |count: &[Row]| matches!(count[0][0], Some(Cell::Number(..=100_000)));
    asked.into_iter().zip(&counts).filter(|(_, count)| is_small(count)).map(|(asked, _)| asked).collect()
}

/// Some joins need the result of others as a table of its own.
fn is_too_complicated(engine: &Engine, asked: &Asked) -> bool {
    let sql = asked.sql();
    if std::env::var_os("JOIN_STAGES").is_some() {
        println!("{sql}");
    }
    matches!(engine.query(sql), Err(error) if error.to_string().contains("this combination of joins"))
}

/// Runs queries on all engines, each of them on one of several threads.
fn check_all(engines: &[(String, Engine)], asked: &[Asked], expected: &[Vec<Row>]) {
    let (next, skipped) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let i = next.fetch_add(1, Relaxed)
                    && i < asked.len()
                {
                    let missing = engines.iter().filter(|(name, engine)| !asked[i].check(name, engine, &expected[i])).count();
                    skipped.fetch_add(missing, Relaxed);
                }
            });
        }
    });
    let skipped = skipped.into_inner();
    if skipped > 0 {
        println!("{skipped} orders took too long");
    }
    assert!(skipped <= (asked.len() * engines.len() / 20).max(engines.len()), "{skipped} orders took too long");
}

#[test]
fn random_joins() {
    check_random("joins", 12, &|sizes, random| join_query(sizes, &COLUMNS, random));
}

#[test]
fn random_joins_of_all_kinds() {
    check_random("kinds", 12, &query_of_all_kinds);
}

#[test]
fn random_conditions_about_one_side() {
    check_random("one-side", 12, &query_about_one_side);
}

#[test]
fn random_pairs_that_are_compared() {
    check_random("pairs", 12, &query_comparing_pairs);
}

/// Joins that form a cycle, where a key can come from the only match in another table. `k` is unique in most of the small ones.
#[test]
fn random_cycles() {
    let found = Arc::new(AtomicUsize::new(0));
    for seed in random::seeds("JOIN_SEED", "JOIN_SETS", 8) {
        let mut random = Random(seed);
        let mut table_of = |rows: usize, is_unique: bool, keys: usize| {
            let nulls = *random.pick(&[0, 0, 5]);
            let mut column = |name: &str, ty: Type, value: &mut dyn FnMut(usize, &mut Random) -> i64| {
                TestColumn::new(name, ty, (0..rows).map(|row| (nulls == 0 || random.below(nulls) > 0).then(|| value(row, &mut random))).collect(), nulls > 0)
            };
            let mut columns = vec![
                column("k", Type::Int32, &mut |row, random| if is_unique { row as i64 * 3 } else { random.below(keys) as i64 * 3 }),
                column("g", Type::Int64, &mut |_, random| random.below(keys / 2 + 1) as i64),
                column("w", Type::Int32, &mut |_, random| random.below(12) as i64),
                column("d", Type::Decimal { digits: 9, scale: 2 }, &mut |_, random| random.below(20) as i64 * 100),
                column("id", Type::Text, &mut |_, random| random.below(keys / 2 + 1) as i64),
            ];
            columns[4].texts = (0..keys / 2 + 1).map(|number| if seed % 2 == 0 { format!("a longer name, number {number}") } else { format!("n{number}") }).collect();
            columns
        };
        let keys = [5, 60, 400][seed as usize % 3];
        let sizes = [("s", keys, seed % 4 > 0), ("t", keys, true), ("u", keys, true), ("a", 1200, false), ("b", 1200, false)];
        let tables = sizes.map(|(name, rows, is_unique)| (name, table_of(rows, is_unique, keys)));
        let directory = Directory::new(&format!("cycles-test-{seed}"));
        let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let between = ["s.id = t.id", "s.g = t.g", "s.g + 1 = t.g", "s.d = t.d AND s.id = t.id", "s.g = u.k AND u.id = t.id", "s.w = t.w AND s.g <= t.g", "s.id = u.id AND u.k = t.k"];
        let mut queries = vec![];
        for between in between {
            let from = format!("a JOIN b ON a.w = b.w{} JOIN s ON a.k = s.k JOIN t ON b.k = t.k{}", [" + 2", "", " AND a.d < b.d"][queries.len() % 3], if between.contains("u.") { " CROSS JOIN u" } else { "" });
            queries.extend([
                format!("SELECT count(*), sum(a.g), max(b.d), min(s.id), max(t.w) FROM {from} WHERE {between}"),
                format!("SELECT s.id, t.k, count(*), sum(b.g) FROM {from} WHERE {between} AND a.g > 1 GROUP BY s.id, t.k"),
                format!("SELECT a.k, count(*) FROM {from} LEFT JOIN (SELECT k, max(g) AS g FROM u GROUP BY k) AS v ON v.k = b.g WHERE {between} AND coalesce(v.g, 1) > 0 GROUP BY a.k"),
                format!("SELECT count(*), count(DISTINCT a.k) FROM {from} WHERE {between} AND EXISTS (SELECT * FROM u AS v WHERE v.g = b.g AND v.id <> s.id)"),
            ]);
        }
        queries.extend([
            "SELECT count(*), sum(a.g), max(s.w) FROM a, b, s WHERE a.w = b.w AND a.k = s.k AND s.id = b.id".into(),
            "SELECT count(*), sum(a.g), max(s.w) FROM a, b, s WHERE a.w = b.w AND a.k = s.k AND s.g = b.g AND s.id = b.id".into(),
            "SELECT s.g, count(*), sum(b.w) FROM a, b, s WHERE a.w = b.w AND a.k = s.k AND s.g = b.k GROUP BY s.g".into(),
        ]);
        let expected = expected(&setup, &queries);
        let counted = {
            let (rule, found) = (random_rule(seed + 90), found.clone());
            let has_gained = |joins: &Joins, stage: &Stage| !stage.keys.is_subset(&joins.keys_of(stage.table));
            let rule: JoinRule = Arc::new(move |joins, finished, estimates| {
                found.fetch_add(finished.last().is_some_and(|finished| has_gained(joins, &finished.stage)) as usize, Relaxed);
                rule(joins, finished, estimates)
            });
            make_engine(Options { threads: 3, joins: JoinOptions { rule, ..Default::default() }, ..Default::default() })
        };
        for (name, mut engine) in joining_engines(seed).into_iter().chain([("random order, counted".to_string(), counted)]) {
            tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
            for (query, expected) in queries.iter().zip(&expected) {
                check(&format!("{name}, seed {seed}: {query}"), engine.query(query), expected);
            }
        }
    }
    assert!(found.load(Relaxed) > 0, "no table was stored by a key from another one");
}

/// A condition can only fail for pairs that are still there at the end, also if they are compared before that.
#[test]
fn pairs_that_nobody_needs() {
    let text = |values: &[&str]| MemoryColumn::text(&values.iter().map(|text| Some(text.to_string())).collect::<Vec<_>>());
    let ints = |values: &[i64]| MemoryColumn::typed(Type::Int32, values);
    let options = [ComparingPairs::Adaptive, ComparingPairs::UpTo(usize::MAX - 1), ComparingPairs::UpTo(1)];
    for pairs in options {
        let mut engine = make_engine(Options { threads: 2, optimizer: OptimizerOptions { pairs, ..Default::default() }, ..Default::default() });
        // The second row of `a` can't be converted, but it has no match in `c`. The third one has two matches in `b`.
        engine.add("a", MemoryTable::new(vec![("k".into(), ints(&[1, 2, 3])), ("s".into(), text(&["1", "x", "2"]))]));
        engine.add("b", MemoryTable::new(vec![("s".into(), text(&["1", "2", "22"]))]));
        engine.add("c", MemoryTable::new(vec![("k".into(), ints(&[1, 1, 4]))]));
        let run = |sql: &str| engine.query(sql).map(|result| cells(&result).into_iter().map(|row| row.into_iter().map(|cell| cell.map(|cell| cell.number())).collect::<Vec<_>>()).collect::<Vec<_>>());
        for (sql, expected) in [
            ("SELECT count(*), count(b.s) FROM a LEFT JOIN b ON CAST(a.s || b.s AS INTEGER) > 12 JOIN c ON c.k = a.k", vec![vec![Some(2), Some(2)]]),
            ("SELECT count(*), count(b.s) FROM a JOIN c ON c.k = a.k LEFT JOIN b ON CAST(a.s || b.s AS INTEGER) > 200", vec![vec![Some(2), Some(0)]]),
            ("SELECT count(*) FROM a JOIN b ON CAST(a.s || b.s AS INTEGER) > 11 JOIN c ON c.k = a.k", vec![vec![Some(4)]]),
            ("SELECT count(*), max(length(v)) FROM (SELECT (SELECT b.s FROM b WHERE b.s LIKE '%' || a.s || '%') AS v FROM a JOIN c ON c.k = a.k)", vec![vec![Some(2), Some(1)]]),
        ] {
            assert_eq!(run(sql).unwrap_or_else(|error| panic!("{sql}, {pairs:?}: {error}")), expected, "{sql}, {pairs:?}");
        }
        for (sql, error) in [
            ("SELECT count(*), count(b.s) FROM a LEFT JOIN b ON CAST(a.s || b.s AS INTEGER) > 12 JOIN c ON c.k < a.k", "'x"),
            ("SELECT max(v) FROM (SELECT (SELECT b.s FROM b WHERE b.s LIKE '%' || a.s || '%') AS v FROM a JOIN c ON c.k < a.k)", "more than one row"),
        ] {
            let result = run(sql);
            assert!(result.as_ref().is_err_and(|other| other.to_string().contains(error)), "{sql}, {pairs:?}: {result:?}");
        }
    }
}

/// `JOIN_SEED` and `JOIN_SETS` are for longer hunts. With `JOIN_SQL`, it's only this query over the tables of a seed.
fn check_random(name: &str, sets: u64, query: &dyn Fn(&[Size], &mut Random) -> JoinQuery) {
    let (mut rows, mut empty) = (0, 0);
    for seed in random::seeds("JOIN_SEED", "JOIN_SETS", sets) {
        let mut random = Random(seed);
        let different = *random.pick(&[4, 40, 400, 4000]);
        let mut sizes: Vec<Size> = NAMES.iter().map(|_| Size::random(different, &mut random)).collect();
        if seed % 4 == 0 {
            sizes[random.below(NAMES.len())].rows = 0;
        }
        let tables: Vec<Vec<TestColumn>> = sizes.iter().map(|size| random_table(*size, &mut random)).collect();
        let directory = Directory::new(&format!("{name}-test-{seed}"));
        let setup: String = NAMES.iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let asked: Vec<Asked> = (0..60).map(|_| {
            let query = query(&sizes, &mut random);
            ask(&query, &mut random)
        }).collect();
        let asked = std::env::var("JOIN_SQL").map_or(asked, |sql| vec![Asked::AnyOrder(sql)]);
        let asked = with_few_rows(asked, &setup);
        let results = results(&setup, &asked.iter().map(|asked| asked.all().clone()).collect::<Vec<_>>());
        let (asked, expected) = that_duckdb_can_run(asked, results, |asked| asked.all());
        rows += expected.iter().map(|rows| rows.len()).sum::<usize>();
        empty += expected.iter().filter(|rows| rows.is_empty()).count();
        let mut engines = joining_engines(seed);
        for (_, engine) in &mut engines {
            NAMES.iter().zip(&tables).for_each(|(name, columns)| engine.add(*name, table(columns)));
        }
        let (possible, others): (Vec<_>, Vec<_>) = asked.into_iter().zip(expected).partition(|(asked, _)| !is_too_complicated(&engines[0].1, asked));
        let (asked, expected): (Vec<Asked>, Vec<Vec<Row>>) = possible.into_iter().unzip();
        println!("seed {seed}: {} queries without {} that aren't possible, over {:?}", asked.len(), others.len(), sizes.iter().map(|size| (size.rows, size.different)).collect::<Vec<_>>());
        check_all(&engines, &asked, &expected);
    }
    println!("{rows} rows, and {empty} queries without any");
}

/// Tables that are sorted in several parts, where the rows of a key can start in one part and go on in the next ones.
#[test]
fn ranges_over_large_tables() {
    let ints = |rows: i64, of: &dyn Fn(i64) -> i64| (0..rows).map(|i| Some(of(i))).collect::<Vec<_>>();
    let int = |name: &str, values: Vec<Option<i64>>| TestColumn::new(name, Type::Int32, values, false);
    let mixed = |i: i64, below: i64| (i * 2_654_435_761 % 4_294_967_291) % below;
    let tables = [
        // The first one is never sorted, and the others have few keys, some of which aren't in the first one.
        ("few", vec![int("k", ints(400, &|i| i % 7)), int("y", ints(400, &|i| mixed(i, 1_000_000))), int("v", ints(400, &|i| i))]),
        ("large", vec![int("k", ints(100_000, &|i| i * i % 5)), int("y", ints(100_000, &|i| mixed(i + 7, 1_000_000))), int("v", ints(100_000, &|i| i % 1000))]),
        ("ties", vec![int("k", ints(100_000, &|i| i % 3)), int("y", ints(100_000, &|i| mixed(i, 500))), int("v", ints(100_000, &|i| i % 1000))]),
    ];
    let queries = [
        "SELECT f.v, count(*), sum(l.v) FROM few AS f JOIN large AS l ON f.k = l.k AND l.y BETWEEN f.y AND f.y + 3000 GROUP BY f.v",
        "SELECT f.v, count(*), min(l.y), max(l.y) FROM few AS f LEFT JOIN large AS l ON f.k = l.k AND l.y < f.y / 100 GROUP BY f.v",
        "SELECT f.v, count(*), sum(t.v) FROM few AS f JOIN ties AS t ON f.k = t.k AND t.y > f.y % 500 AND t.y <= f.y % 500 + 2 GROUP BY f.v",
        "SELECT count(*), sum(l.v) FROM large AS l SEMI JOIN few AS f ON f.k = l.k AND l.y BETWEEN f.y AND f.y + 10",
        // Here, the large ones are what the totals are for.
        "SELECT count(*), sum(s), min(s), max(s) FROM (SELECT (SELECT sum(f.v) FROM few AS f WHERE f.k = l.k AND f.y < l.y) AS s FROM large AS l)",
        "SELECT count(*), sum(s), min(s), max(s) FROM (SELECT (SELECT count(*) FROM few AS f WHERE f.y >= l.y) AS s FROM large AS l)",
        "SELECT t.k, t.y, count(*), sum(f.v) FROM ties AS t JOIN few AS f ON f.k = t.k AND f.y % 500 < t.y GROUP BY t.k, t.y",
        "SELECT t.k, t.y, count(*), sum(f.v) FROM (SELECT DISTINCT k, y FROM ties) AS t JOIN few AS f ON f.k = t.k AND f.y % 500 < t.y GROUP BY t.k, t.y",
        "SELECT t.k, t.y, count(*), sum(f.v) FROM (SELECT DISTINCT k, y FROM ties) AS t JOIN few AS f ON f.k = t.k AND f.y % 500 < t.y GROUP BY ROLLUP (t.k, t.y)",
        // The groups are grouped once more.
        "SELECT count(*), max(n), sum(s) FROM (SELECT t.k, t.y, count(*) AS n, sum(f.v) AS s FROM (SELECT DISTINCT k, y FROM ties) AS t JOIN few AS f ON f.k = t.k AND f.y % 500 < t.y GROUP BY t.k, t.y)",
        "SELECT k, max(n) FROM (SELECT t.k, t.y, count(*) AS n FROM (SELECT DISTINCT k, y FROM ties) AS t JOIN few AS f ON f.k = t.k AND f.y % 500 >= t.y GROUP BY t.k, t.y) GROUP BY k",
        "SELECT l.k, l.y, count(*), max(f.v) FROM large AS l JOIN few AS f ON f.k = l.k AND f.y > l.y WHERE l.y > 900000 GROUP BY l.k, l.y",
        // Several of their rows are in one group, so these do need the pairs.
        "SELECT t.k, count(*), sum(f.v) FROM (SELECT DISTINCT k, y FROM ties) AS t JOIN few AS f ON f.k = t.k AND f.y % 500 < t.y GROUP BY t.k",
        "SELECT t.y, count(*), sum(f.v) FROM (SELECT DISTINCT k, y FROM ties) AS t JOIN few AS f ON f.k = t.k AND f.y % 500 >= t.y GROUP BY t.y",
    ].map(String::from);
    let directory = Directory::new("large-ranges-test");
    let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let expected = expected(&setup, &queries);
    let default = JoinOptions::default();
    let options = [
        ("default", default.clone()),
        ("all pairs", JoinOptions { running: false, ..default.clone() }),
        ("few comes last", JoinOptions { rule: with_last(0), ..default.clone() }),
        ("the other one comes last", JoinOptions { rule: with_last(1), ..default }),
    ];
    for (name, joins) in options {
        let mut engine = make_engine(Options { threads: 3, joins, ..Default::default() });
        tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
        for (sql, expected) in queries.iter().zip(&expected) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// The stored rows that have a match are marked, and several threads go through these marks at the end. That's done in different ways, depending on the condition.
#[test]
fn marks_of_large_tables() {
    let ints = |rows: i64, of: &dyn Fn(i64) -> Option<i64>| (0..rows).map(of).collect::<Vec<_>>();
    let int = |name: &str, values: Vec<Option<i64>>, nullable: bool| TestColumn::new(name, Type::Int32, values, nullable);
    let mixed = |i: i64, below: i64| (i * 2_654_435_761 % 4_294_967_291) % below;
    let key = |i: i64, below: i64| (i % 11 != 0).then(|| mixed(i, below));
    let tables = [
        ("stored", vec![int("k", ints(100_000, &|i| key(i, 30_000)), true), int("y", ints(100_000, &|i| Some(mixed(i + 7, 1000))), false), int("v", ints(100_000, &|i| Some(i)), false)]),
        // Many keys of the other one aren't in there.
        ("found", vec![int("k", ints(150_000, &|i| key(i + 5, 60_000).map(|k| k / 3 * 3)), true), int("y", ints(150_000, &|i| Some(mixed(i, 1000))), false), int("v", ints(150_000, &|i| Some(i)), false)]),
    ];
    let mut queries = vec![];
    for also in ["", " AND f.y % 3 <> s.y % 3", " AND f.y < s.y", " AND f.y < s.y AND f.y + 200 > s.y", " AND f.v < s.y"] {
        queries.extend(["SEMI", "ANTI"].map(|kind| format!("SELECT count(*), sum(s.v), min(s.v), max(s.v) FROM stored AS s {kind} JOIN found AS f ON s.k = f.k{also}")));
        queries.extend(["LEFT", "FULL"].map(|kind| format!("SELECT count(*), sum(s.v), sum(f.v), count(f.v), sum(CASE WHEN f.v IS NULL THEN s.v END) FROM stored AS s {kind} JOIN found AS f ON s.k = f.k{also}")));
        queries.push(format!("SELECT count(*), count(CASE WHEN m THEN 1 END), sum(CASE WHEN m THEN v END) FROM (SELECT s.v, EXISTS (SELECT * FROM found AS f WHERE s.k = f.k{also}) AS m FROM stored AS s)"));
    }
    let directory = Directory::new("large-marks-test");
    let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let expected = expected(&setup, &queries);
    for (threads, last) in [(3, 1), (1, 1), (3, 0)] {
        let joins = JoinOptions { rule: with_last(last), ..Default::default() };
        let mut engine = make_engine(Options { threads, joins, ..Default::default() });
        tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
        for (sql, expected) in queries.iter().zip(&expected) {
            check(&format!("{sql} -- {threads} threads, table {last} comes last"), engine.query(sql), expected);
        }
    }
}

/// The right side comes last, because it's larger. Its order says which row groups can have the best rows, but all others still have to be
/// read: whatever only has a match in there would seem to have none.
#[test]
fn best_rows_of_outer_joins() {
    let directory = Directory::new("best-rows-test");
    let path = |name: &str| directory.0.join(format!("{name}.parquet")).display().to_string();
    let setup = format!(
        "CREATE TABLE small AS SELECT * FROM (VALUES (5), (10), (-1), (15000), (19000), (NULL)) AS t(id);\n\
         CREATE TABLE large AS SELECT i AS id, i * 2 AS v FROM range(20480) AS t(i);\n\
         COPY small TO '{}';\nCOPY large TO '{}' (ROW_GROUP_SIZE 2048);\n",
        path("small"),
        path("large")
    );
    let mut queries = vec![];
    for kind in ["LEFT JOIN", "FULL JOIN", "JOIN"] {
        for order in ["l.v NULLS FIRST", "l.v NULLS LAST", "l.v DESC NULLS FIRST", "l.v DESC NULLS LAST", "l.id NULLS FIRST"] {
            queries.extend([1, 3, 5].map(|limit| format!("SELECT s.id, l.v FROM small AS s {kind} large AS l ON s.id = l.id ORDER BY {order}, s.id LIMIT {limit}")));
        }
    }
    let expected = expected(&setup, &queries);
    for (name, mut engine) in joining_engines(1) {
        for table in ["small", "large"] {
            engine.add(table, engine.open(&[path(table)]).unwrap());
        }
        for (sql, expected) in queries.iter().zip(&expected) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// Every pair of rows can be on its own until the groups are merged. If there are few groups, that must not need memory for all pairs.
#[test]
fn few_groups_of_many_pairs() {
    let numbers = |count: i64, of: &dyn Fn(i64) -> i64| MemoryColumn::nullable(Type::Int64, &(0..count).map(|i| Some(of(i))).collect::<Vec<_>>());
    // 2,000 groups of 10,000 pairs. Each thread sees all groups again and again, but there's never a row with the same one next to it.
    let query = "SELECT g, count(*), sum(x) FROM a JOIN b USING (k) GROUP BY g";
    let run = |merge_early: MergeEarly, query_memory: usize| {
        let groups = GroupOptions { strategy: Strategy::Partition, merge_early, ..Default::default() };
        let mut engine = make_engine(Options { threads: 3, groups, query_memory, optimizer: with_all_pairs(), ..Default::default() });
        let a = vec![("k".into(), numbers(2000, &|i| i % 2)), ("g".into(), numbers(2000, &|i| i))];
        let b = vec![("k".into(), numbers(20_000, &|i| i % 2)), ("x".into(), numbers(20_000, &|i| i * 7919 % 10_007))];
        engine.add("a", MemoryTable::new(a));
        engine.add("b", MemoryTable::new(b));
        engine.query(query).map(|result| {
            let mut rows = cells(&result);
            rows.sort();
            rows
        })
    };
    let all = run(MergeEarly::Never, 8 << 30).unwrap();
    assert_eq!(all.len(), 2000);
    assert!(matches!(run(MergeEarly::Never, 200 << 20), Err(Error::QueryMemory(_))));
    assert!(run(MergeEarly::IfNeeded, 200 << 20).unwrap() == all);
    assert!(run(MergeEarly::Always, 200 << 20).unwrap() == all);
}

/// Aggregates over all pairs in a range, by hand and as a subquery. They don't need the pairs, but the result has to be the same.
#[test]
fn aggregates_over_ranges() {
    let mut found = 0;
    for seed in random::seeds("JOIN_SEED", "JOIN_SETS", 12) {
        let mut random = Random(seed);
        let different = *random.pick(&[2, 20, 400]);
        let mut sizes: Vec<Size> = NAMES.iter().map(|_| Size::random(different, &mut random)).collect();
        if seed % 4 == 0 {
            sizes[random.below(NAMES.len())].rows = 0;
        }
        // Otherwise, all of them can be too large for the pairs below.
        sizes[0].rows = sizes[0].rows.min(1000);
        let tables: Vec<Vec<TestColumn>> = sizes.iter().map(|size| random_table(*size, &mut random)).collect();
        let directory = Directory::new(&format!("ranges-test-{seed}"));
        let setup: String = NAMES.iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        // Going through all pairs of the others takes too long.
        let all = (0..NAMES.len()).flat_map(|a| (0..NAMES.len()).map(move |b| (a, b)));
        let pairs: Vec<(&str, &str)> = all.filter(|(a, b)| sizes[*a].rows * sizes[*b].rows < 2_000_000).map(|(a, b)| (NAMES[a], NAMES[b])).collect();
        let queries: Vec<String> = (0..60).map(|_| {
            let (outer, inner) = *random.pick(&pairs);
            // Many of them are the same as others, or null.
            let (own, other) = (random.pick(&["i", "l", "m", "v"]), random.pick(&["i", "l", "m", "v"]));
            let op = random.pick(&["<", "<=", ">", ">="]);
            let offset = random.pick(&["", "", " + 3", " - 1"]);
            let mut conditions = vec![format!("t.{other} {op} o.{own}{offset}")];
            // Often, they only count from one number to another one, which can also be the smaller one.
            if random.below(3) == 0 {
                let opposite = if op.starts_with('<') { [">", ">="] } else { ["<", "<="] };
                conditions.push(format!("t.{}{} {} o.{own}", random.pick(&["i", "l", "m", "v"]), random.pick(&["", " + 100", " - 7"]), random.pick(&opposite)));
            }
            match random.below(6) {
                0 | 1 => conditions.push("t.t = o.t".into()),
                2 => conditions.push("t.i = o.l".into()),
                3 => conditions.extend(["t.i = o.i".into(), "o.s = t.t".into()]),
                _ => {}
            }
            // Something in the way: a filter, or another inequality, for which all pairs are needed.
            match random.below(8) {
                0 => conditions.push("t.v % 3 = 0".into()),
                1 => conditions.push("t.v < o.v".into()),
                2 => conditions.push(format!("t.v > {}", random.below(3000))),
                _ => {}
            }
            let aggregates = ["sum(t.v)", "count(*)", "count(t.l)", "min(t.l)", "max(t.s)", "min(t.t)", "avg(t.m)", "sum(t.l)", "max(t.day)", "stddev(t.v)", "min(t.v) + count(*)", "sum(t.f)",
                // Not null for an outer row on its own, although all columns of the others are.
                "sum(3)", "sum(CASE WHEN t.v % 2 = 0 THEN 2 ELSE 1 END)", "max(coalesce(t.l, 100000))", "count(t.v IS NULL)", "min(coalesce(t.s, ''))",
            ];
            // If they also need the outer row, there's no way around the pairs.
            let of_both = [format!("sum(t.v + o.{own})"), format!("max(t.v - o.{own})"), format!("count(t.l > o.{own})")];
            // Each row of the first table also comes once on its own, and then all others have to be null.
            let (third, of_third) = (if random.below(4) == 0 { format!(" JOIN {} AS u ON u.v = t.v", random.pick(&NAMES)) } else { String::new() }, ["sum(u.l)", "count(u.v)", "max(u.i)"]);
            let mut aggregate = || match random.below(5) {
                0 => &of_both[random.below(3)][..],
                1 | 2 if !third.is_empty() => *random.pick(&of_third),
                _ => *random.pick(&aggregates),
            };
            let (a, b) = (aggregate(), aggregate());
            let on = conditions.join(" AND ");
            let from = format!("FROM {inner} AS t{third}");
            match random.below(5) {
                0 => format!("SELECT o.v, (SELECT {a} {from} WHERE {on}) AS x FROM {outer} AS o"),
                1 => format!("SELECT o.v, (SELECT {a} {from} WHERE {on} HAVING count(*) > 2) AS x FROM {outer} AS o WHERE o.v % 7 > 0"),
                2 => format!("SELECT count(*), sum(o.v) FROM {outer} AS o WHERE o.v > (SELECT {} {from} WHERE {on})", random.pick(&["avg(t.v)", "min(t.v)", "count(*)"])),
                3 => format!("SELECT o.v, o.i, x, y FROM {outer} AS o, LATERAL (SELECT {a} AS x, {b} AS y {from} WHERE {on}) AS s"),
                _ => {
                    // The rows of the first table may be there several times, and then they count that often.
                    let mut keys: Vec<String> = ["i", "l", "m", "v", "s", "t"].iter().filter(|column| on.contains(&format!("o.{column}"))).map(|column| format!("o.{column}")).collect();
                    // Several of its rows can also be in one group, or be different in something that the join doesn't need.
                    let columns = keys.join(", ") + ", o.n";
                    match random.below(4) {
                        0 if keys.len() > 1 => _ = keys.remove(random.below(keys.len())),
                        1 => keys.push("o.n".into()),
                        _ => {}
                    }
                    let keys = keys.join(", ");
                    let from = if random.below(2) == 0 { format!("{outer} AS o") } else { format!("(SELECT DISTINCT {columns} FROM {outer} AS o) AS o") };
                    // Without a condition, there must be no group for a row that has no match at all.
                    let having = if random.below(2) == 0 { String::new() } else { format!(" HAVING count(*) > {}", 1 + random.below(3)) };
                    let kind = if random.below(3) == 0 { "LEFT JOIN" } else { "JOIN" };
                    format!("SELECT {keys}, {a}, {b} FROM {from} {kind} {inner} AS t ON {on}{third} GROUP BY {keys}{having}")
                }
            }
        }).collect();
        let results = results(&setup, &queries);
        let (queries, mut expected) = that_duckdb_can_run(queries, results, |query| query);
        expected.iter_mut().for_each(|rows| rows.sort());
        found += expected.iter().map(|rows| rows.len()).sum::<usize>();
        let default = JoinOptions::default();
        let options = [
            ("default", default.clone()),
            ("always sorts", JoinOptions { always_sorts: true, ..default.clone() }),
            ("always sorts, any order", JoinOptions { always_sorts: true, rule: random_rule(seed), ..default.clone() }),
            ("all pairs", JoinOptions { running: false, ..default }),
        ];
        for (name, joins) in options {
            let mut engine = make_engine(Options { threads: 3, joins, ..Default::default() });
            NAMES.iter().zip(&tables).for_each(|(name, columns)| engine.add(*name, table(columns)));
            for (sql, expected) in queries.iter().zip(&expected) {
                check(&format!("{sql} -- {name}, seed {seed}"), engine.query(sql), expected);
            }
        }
    }
    assert!(found > 100_000, "{found}");
}

/// Tables in memory, and in files of all kinds, together in a query.
/// Several rows can have the same strings, or none at all, and rows without a match belong to the latter.
#[test]
fn groups_by_columns_of_stored_tables() {
    let texts = |name: &str, texts: Vec<String>, values: Vec<Option<i64>>| TestColumn { name: name.into(), ty: Type::Text, values, texts, nullable: true };
    let ints = |name: &str, values: Vec<i64>| TestColumn::new(name, Type::Int32, values.into_iter().map(Some).collect(), false);
    let mixed = |i: i64, below: i64| (i * 2_654_435_761 % 4_294_967_291) % below;
    const DIMS: i64 = 5000;
    let names: Vec<String> = (0..1000).map(|i| if i % 2 == 0 { format!("name {i}") } else { format!("a name that is longer, {i}") }).collect();
    let cities: Vec<String> = ["Gdansk", "a city with a long name", "", "Warsaw"].map(String::from).to_vec();
    let tables = [
        // Some keys have no match.
        ("fact", vec![ints("k", (0..100_000).map(|i| mixed(i, DIMS + 500)).collect()), ints("m", (0..100_000).map(|i| i % 3).collect()), ints("x", (0..100_000).map(|i| mixed(i + 7, 1000)).collect())]),
        ("dim", vec![
            ints("id", (0..DIMS).collect()),
            // Some rows have null in both, but not the first one, because its number is also what's in memory that nobody wrote to.
            texts("name", names, (0..DIMS).map(|i| (i % 50 != 7).then_some(i % 1000)).collect()),
            texts("city", cities, (0..DIMS).map(|i| (i % 10 != 7).then(|| mixed(i % 1000, 4))).collect()),
            ints("n", (0..DIMS).map(|i| i % 1000 / 7).collect()),
            ints("other", (0..DIMS).map(|i| i % 20).collect()),
        ]),
        ("small", vec![ints("id", (0..20).collect()), texts("kind", vec!["one kind".into(), "another kind of these".into()], (0..20).map(|i| (i % 7 > 0).then_some(i % 2)).collect())]),
    ];
    let joined = "FROM fact AS f JOIN dim AS d ON f.k = d.id";
    let left = "FROM fact AS f LEFT JOIN dim AS d ON f.k = d.id";
    let queries: Vec<String> = [
        format!("SELECT d.name, sum(x), count(*) {joined} GROUP BY d.name"),
        format!("SELECT d.name, d.city, min(x), avg(x) {joined} GROUP BY d.name, d.city"),
        format!("SELECT d.city, d.name, d.n, f.m, max(x) {joined} GROUP BY d.name, d.city, f.m, d.n"),
        // All of these are different.
        format!("SELECT d.id, d.name, d.city, sum(x) {joined} GROUP BY d.id, d.name, d.city"),
        format!("SELECT f.k, d.name, sum(x) {joined} WHERE d.n < 50 GROUP BY f.k, d.name"),
        // Null in all columns, as in rows without a match.
        format!("SELECT d.name, d.city, sum(x), count(*), count(d.id) {left} GROUP BY d.name, d.city"),
        format!("SELECT d.id, d.name, count(*) {left} GROUP BY d.id, d.name"),
        format!("SELECT d.name, f.m, count(*) {left} AND d.n < 20 GROUP BY d.name, f.m"),
        "SELECT d.city, d.name, count(*), count(f.x) FROM dim AS d LEFT JOIN fact AS f ON f.k = d.id AND f.x < 30 GROUP BY d.city, d.name".into(),
        "SELECT d.name, d.city, sum(f.x), count(*) FROM fact AS f FULL JOIN dim AS d ON f.k = d.id AND f.x < 30 GROUP BY d.name, d.city".into(),
        // Something that's made from these columns, and something that isn't.
        format!("SELECT upper(d.name), length(d.city), d.name, d.city, sum(x) {joined} GROUP BY upper(d.name), length(d.city), d.name, d.city"),
        format!("SELECT d.name, d.name || f.m, substring(d.city, 1, 3), sum(x) {joined} GROUP BY d.name, d.name || f.m, substring(d.city, 1, 3)"),
        // What comes after the groups, with and without the columns.
        format!("SELECT d.name, d.city, sum(x) AS s {joined} GROUP BY d.name, d.city HAVING sum(x) > 40000"),
        format!("SELECT d.name, sum(x) AS s {joined} GROUP BY d.name HAVING d.name LIKE '%longer%' AND sum(x) > 40000"),
        format!("SELECT d.city, count(*), sum(s) FROM (SELECT d.name, d.city, sum(x) AS s {joined} GROUP BY d.name, d.city) AS d GROUP BY d.city"),
        format!("SELECT count(*), max(s) FROM (SELECT sum(x) AS s {joined} GROUP BY d.name, d.city) AS d"),
        format!("SELECT DISTINCT d.name, d.city {joined}"),
        format!("SELECT d.city, count(DISTINCT x), median(x), count(DISTINCT f.m) {joined} GROUP BY d.city"),
        format!("SELECT d.city, s.kind, d.name, count(*) {joined} JOIN small AS s ON d.other = s.id GROUP BY s.kind, d.city, d.name"),
        format!("SELECT s.kind, count(*) {left} LEFT JOIN small AS s ON d.other = s.id GROUP BY s.kind"),
        format!("SELECT d.name, sum(x) {joined} WHERE f.x > 5000 GROUP BY d.name"),
        // Window functions have columns of their own, and what comes after them is about these.
        format!("SELECT d.name, d.city, sum(x), rank() OVER (PARTITION BY d.city ORDER BY sum(x) DESC) {joined} GROUP BY d.name, d.city"),
        format!("SELECT d.city, d.name, sum(sum(x)) OVER (PARTITION BY d.city), count(*) OVER () {left} GROUP BY d.city, d.name"),
        format!("SELECT d.id, d.name, count(*), rank() OVER (ORDER BY count(*) DESC, d.id) {joined} GROUP BY d.id, d.name"),
        format!("SELECT d.name, d.city, sum(x) {joined} GROUP BY d.name, d.city QUALIFY row_number() OVER (PARTITION BY d.city ORDER BY sum(x) DESC, d.name) <= 2"),
        format!("SELECT r, count(*), min(name) FROM (SELECT d.name, rank() OVER (PARTITION BY d.city ORDER BY sum(x)) AS r {joined} GROUP BY d.name, d.city) AS d WHERE r > 3 GROUP BY r"),
        // Some keys are null for another reason here.
        format!("SELECT d.city, d.name, sum(x) {joined} GROUP BY ROLLUP (d.city, d.name)"),
    ]
    .to_vec();
    let sorted: Vec<String> = [
        format!("SELECT d.name, d.city, sum(x) AS s {joined} GROUP BY d.name, d.city ORDER BY s DESC, d.name, d.city LIMIT 10"),
        format!("SELECT sum(x) AS s, count(*) AS n, d.name {joined} GROUP BY d.id, d.name ORDER BY s DESC, n, d.id LIMIT 10 OFFSET 3"),
        format!("SELECT d.name, sum(x) AS s {left} GROUP BY d.name ORDER BY d.name DESC NULLS FIRST LIMIT 12"),
        format!("SELECT d.id, d.city, sum(x) AS s {joined} GROUP BY d.id, d.city ORDER BY s, d.id"),
    ]
    .to_vec();
    let directory = Directory::new("grouped-rows");
    let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let (expected, expected_in_order) = (expected(&setup, &queries), results(&setup, &sorted));
    for (by_row, rule, threads) in [(ByRows::Always, None, 3), (ByRows::Always, Some(3), 1), (ByRows::Always, Some(8), 4), (ByRows::Adaptive, None, 3), (ByRows::Never, None, 2)] {
        let joins = JoinOptions { by_row, ..Default::default() };
        let joins = if let Some(seed) = rule { JoinOptions { rule: random_rule(seed), ..joins } } else { joins };
        let mut engine = make_engine(Options { threads, joins, ..Default::default() });
        tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{query} -- {by_row:?}, {rule:?}"), engine.query(query), expected);
        }
        for (query, expected) in sorted.iter().zip(&expected_in_order) {
            assert_eq!(cells(&engine.query(query).unwrap()), *expected.as_ref().unwrap(), "{query} -- {by_row:?}, {rule:?}");
        }
        // Only for groups that exist, and also if it comes after the columns are fetched.
        for having in ["10 // (sum(x) - sum(x)) > 1", "10 // (length(d.name) - length(d.name)) > 1"] {
            assert!(engine.query(&format!("SELECT d.name {joined} GROUP BY d.name HAVING {having}")).is_err());
            assert_eq!(engine.query(&format!("SELECT d.name {joined} WHERE x > 5000 GROUP BY d.name HAVING {having}")).unwrap().rows.len(), 0);
        }
    }
}

#[test]
fn joins_over_all_sources() {
    let mut random = Random(1);
    let directory = Directory::new("joined-files-test");
    let size = |rows| Size { rows, different: 300, is_skewed: false };
    let tables: Vec<Vec<TestColumn>> = [3000, 900, 300].map(|rows| {
        let mut columns = random_table(size(rows), &mut random);
        // CSV and JSON don't have other types than these.
        columns.retain(|column| ["l", "m", "s", "t", "f", "day", "time", "n"].contains(&&column.name[..]));
        columns.extend([TestColumn::new("i", Type::Int64, columns[0].values.clone(), true), TestColumn::new("v", Type::Int64, (0..rows as i64).map(Some).collect(), false)]);
        // What isn't a number doesn't exist in JSON.
        let not_finite = [f64::NAN, f64::INFINITY].map(|float| Some(float.to_bits() as i64));
        let floats = columns.iter_mut().find(|column| column.name == "f").unwrap();
        floats.nullable = true;
        floats.values.iter_mut().filter(|value| not_finite.contains(value)).for_each(|value| *value = None);
        columns
    }).into();
    let mut setup: String = ["a", "b", "c"].iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let path = |name: &str, ending: &str| directory.0.join(format!("{name}.{ending}")).display().to_string();
    for name in ["a", "b", "c"] {
        setup += &format!("COPY {name} TO '{}' (ROW_GROUP_SIZE 2048);\n", path(name, "parquet"));
        setup += &format!("COPY {name} TO '{}';\nCOPY {name} TO '{}';\n", path(name, "csv"), path(name, "json"));
    }
    let sizes = [size(3000), size(900), size(300)];
    // The other types aren't in all of the files.
    let others = ["g", "money", "price"];
    let columns: Vec<&str> = COLUMNS.into_iter().filter(|column| !others.contains(column)).collect();
    let asked: Vec<(JoinQuery, u64)> = (0..60).map(|_| (join_query(&sizes, &columns, &mut random), random.next())).collect();
    let is_possible = |sql: &str| !others.iter().any(|column| sql.contains(&format!(".{column}")) || sql.contains(&format!("_{column}")));
    let asked: Vec<Asked> = asked.iter().map(|(query, seed)| ask(query, &mut Random(*seed))).filter(|asked| is_possible(asked.all())).collect();
    let asked = with_few_rows(asked, &setup);
    assert!(asked.len() > 10, "only {} queries", asked.len());
    let results = results(&setup, &asked.iter().map(|asked| asked.all().clone()).collect::<Vec<_>>());
    let (asked, expected) = that_duckdb_can_run(asked, results, |asked| asked.all());
    for round in 0..6 {
        let mut engines = joining_engines(round);
        for (_, engine) in &mut engines {
            for (name, columns) in ["a", "b", "c"].iter().zip(&tables) {
                let ending = *random.pick(&["memory", "parquet", "csv", "json"]);
                let file = || runtime::LocalFile::open(Path::new(&path(name, ending))).map(|file| Arc::new(file) as Arc<dyn runtime::Storage>).unwrap();
                match ending {
                    "memory" => engine.add(*name, table(columns)),
                    "parquet" => engine.add(*name, engine.open(&[path(name, ending)]).unwrap()),
                    "csv" => engine.add(*name, open_lines(&engine, LineFormat::Csv { delimiter: Some(b',') }, vec![file()]).unwrap()),
                    _ => engine.add(*name, open_lines(&engine, LineFormat::Json, vec![file()]).unwrap()),
                }
            }
        }
        check_all(&engines, &asked, &expected);
    }
}

/// Tables in Parquet files, where most keys have dictionaries. So all entries can be looked up before the rows are. Some files have small pages or only a few rows for each dictionary, and some
/// columns change to plain values in the middle of a row group.
#[test]
fn random_joins_by_code() {
    let mut by_code = 0;
    for seed in random::seeds("JOIN_SEED", "JOIN_SETS", 6) {
        let mut random = Random(seed);
        let different = *random.pick(&[3, 40, 400]);
        let sizes: Vec<Size> = NAMES.iter().map(|_| Size { rows: *random.pick(&[300, 5000, 20_000]), different: different * (1 + random.below(3)), is_skewed: random.below(4) == 0 }).collect();
        let tables: Vec<Vec<TestColumn>> = sizes.iter().map(|size| random_table(*size, &mut random)).collect();
        let directory = Directory::new(&format!("by-code-test-{seed}"));
        let mut setup: String = NAMES.iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let path = |name: &str| directory.0.join(format!("{name}.parquet")).display().to_string();
        for (name, columns) in NAMES.iter().zip(&tables) {
            let row_groups = *random.pick(&[2048, 5000, 100_000]);
            if random.below(2) == 0 {
                // With such a small limit, it often gives up on a dictionary, but not in all row groups.
                setup += &format!("COPY {name} TO '{}' (ROW_GROUP_SIZE {row_groups}, DICTIONARY_SIZE_LIMIT {});\n", path(name), random.pick(&[50, 100_000]));
            } else {
                let mut writer = make_engine(Options::default());
                writer.add("t", table(columns));
                writer.run_all(&format!("COPY t TO '{}' (ROW_GROUP_SIZE {row_groups})", path(name)), &runtime::Cancel::new(), |_| {}).unwrap();
            }
        }
        let asked: Vec<Asked> = (0..40).map(|i| {
            let query = if i % 2 == 0 { join_query(&sizes, &COLUMNS, &mut random) } else { query_of_all_kinds(&sizes, &mut random) };
            ask(&query, &mut random)
        }).collect();
        let asked = std::env::var("JOIN_SQL").map_or(asked, |sql| vec![Asked::AnyOrder(sql)]);
        let asked = with_few_rows(asked, &setup);
        let results = results(&setup, &asked.iter().map(|asked| asked.all().clone()).collect::<Vec<_>>());
        let (asked, expected) = that_duckdb_can_run(asked, results, |asked| asked.all());
        let engine = |by_code: ByCode, rule: JoinRule, filtering: Filtering, threads: usize| {
            let mut engine = make_engine(Options { threads, joins: JoinOptions { by_code, rule, ..Default::default() }, filtering, ..Default::default() });
            NAMES.iter().for_each(|name| engine.add(*name, engine.open(&[path(name)]).unwrap()));
            engine
        };
        let mut engines: Vec<(String, Engine)> = (0..5).map(|last| (format!("always, table {last} comes last"), engine(ByCode::Always, with_last(last), Filtering::First, 1 + last % 2))).collect();
        engines.push(("always, filters in any order".into(), engine(ByCode::Always, random_rule(seed), Filtering::AnyOrder, 3)));
        engines.push(("if it's faster".into(), engine(ByCode::Adaptive, random_rule(seed + 1), Filtering::Adaptive, 3)));
        engines.push(("never".into(), engine(ByCode::Never, random_rule(seed + 2), Filtering::Adaptive, 3)));
        let (possible, others): (Vec<_>, Vec<_>) = asked.into_iter().zip(expected).partition(|(asked, _)| !is_too_complicated(&engines[6].1, asked));
        let (asked, expected): (Vec<Asked>, Vec<Vec<Row>>) = possible.into_iter().unzip();
        println!("seed {seed}: {} queries without {} that aren't possible, over {:?}", asked.len(), others.len(), sizes.iter().map(|size| (size.rows, size.different)).collect::<Vec<_>>());
        let before = JoinedRows::so_far();
        check_all(&engines, &asked, &expected);
        by_code += JoinedRows::so_far().since(before).by_code;
    }
    assert!(by_code > 100_000, "only {by_code} rows found their match by code");
}

/// What only happens if entries are looked up, and not rows.
#[test]
fn keys_with_codes() {
    let directory = Directory::new("keys-with-codes-test");
    let path = |name: &str| directory.0.join(format!("{name}.parquet")).display().to_string();
    let numbers = "i, i % 5 AS k, CASE WHEN i % 7 > 0 THEN i % 5 END AS n, CASE WHEN i < 3000 THEN i % 5 END AS later";
    duckdb(&format!(
        "COPY (SELECT {numbers}, CASE i % 5 WHEN 3 THEN 'three' ELSE (i % 5)::VARCHAR END AS s FROM range(20000) AS r(i)) TO '{}' (ROW_GROUP_SIZE 6000); COPY (SELECT * FROM (VALUES (0, 'zero', '0'), (1, 'one', '1'), (1, 'uno', '1'), (4, 'four', '4'), (9, 'nine', '9')) v(k, name, s)) TO '{}';",
        path("a"), path("b")
    ));
    for (by_code, threads) in [(ByCode::Always, 1), (ByCode::Always, 3), (ByCode::Adaptive, 1), (ByCode::Never, 1)] {
        let engine = make_engine(Options { threads, joins: JoinOptions { by_code, rule: with_last(0), ..Default::default() }, ..Default::default() });
        let (a, b) = (format!("'{}' AS a", path("a")), format!("'{}' AS b", path("b")));
        for (sql, expected) in [
            // A key can have several matches, and so can rows without a value or a match.
            (format!("SELECT count(*), sum(i) FROM {a} JOIN {b} ON a.k = b.k"), "16000 159984000"),
            (format!("SELECT count(*), count(b.k) FROM {a} JOIN {b} ON a.n = b.k"), "13714 13714"),
            (format!("SELECT count(*), count(name) FROM {a} LEFT JOIN {b} ON a.n = b.k"), "23429 13714"),
            (format!("SELECT count(*), sum(i) FROM {a} WHERE NOT EXISTS (SELECT * FROM {b} WHERE b.k = a.n)"), "9715 97147144"),
            (format!("SELECT count(*), sum(i) FROM {a} WHERE k IN (SELECT k FROM {b})"), "12000 119990000"),
            (format!("SELECT count(*), sum(i) FROM {a} JOIN {b} ON a.later = b.k"), "2400 3597600"),
            // The key is needed later as well, or by something else in the condition.
            (format!("SELECT sum(a.k), sum(i) FROM {a} JOIN {b} ON a.k = b.k"), "24000 159984000"),
            (format!("SELECT count(*), sum(a.k) FROM {a} JOIN {b} ON a.k = b.k AND a.k + a.i > length(name) + 19990"), "5 10"),
            (format!("SELECT a.n, count(*) FROM {a} JOIN {b} ON a.n = b.k WHERE i % 100 = 4 GROUP BY 1"), "4 172"),
            // It's calculated, also in a way that fails for an entry that no row has anymore. If one has it, the query fails.
            (format!("SELECT count(*), sum(i) FROM {a} JOIN {b} ON a.k + 1 = b.k"), "12000 119982000"),
            (format!("SELECT count(*), sum(i) FROM (SELECT * FROM {a} WHERE s <> 'three') AS a JOIN {b} ON a.s::INTEGER = b.k"), "16000 159984000"),
            // Null can be a key, or become one.
            (format!("SELECT count(*), count(b.k) FROM {a} JOIN (SELECT k FROM {b} UNION ALL SELECT NULL) AS b ON a.n IS NOT DISTINCT FROM b.k"), "16572 13714"),
            (format!("SELECT count(*), sum(i) FROM {a} JOIN {b} ON coalesce(a.n, 9) = b.k"), "16572 165707711"),
            // Texts are keys as well, also if something else needs a function of them, and then only in fewer rows.
            (format!("SELECT count(*), max(name) FROM {a} JOIN {b} ON a.s = b.s"), "16000 zero"),
            (format!("SELECT count(*), sum(ascii(a.s)) FROM {a} JOIN {b} ON a.s = b.s WHERE i % 3 = 0 AND i % 7 <> 3"), "4571 226262"),
        ] {
            let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let row: Vec<String> = result.rows.iter().next().unwrap().map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect();
            assert_eq!(row.join(" "), expected, "{by_code:?}, {threads} threads: {sql}");
        }
        let error = engine.query(&format!("SELECT count(*) FROM {a} JOIN {b} ON a.s::INTEGER = b.k")).unwrap_err().to_string();
        assert!(error.contains("three"), "{error}");
    }
}

// ---- Special cases ----

/// The result of a query in all orders, which has to be the same. Rows are sorted.
fn run(tables: &[(&str, Vec<(&str, MemoryColumn)>)], sql: &str) -> Result<Vec<Vec<Option<i128>>>, String> {
    let results = joining_engines(1).into_iter().map(|(name, mut engine)| {
        for (name, columns) in tables {
            engine.add(*name, MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
        }
        (name, engine.query(sql).map(|result| rows(&result)).map_err(|error| error.to_string()))
    });
    let results: Vec<_> = results.collect();
    results.iter().for_each(|(name, result)| assert_eq!(*result, results[0].1, "{sql} -- {name}"));
    results[0].1.clone()
}

/// Threads that group rows before a join pass on all of their groups now and then, and otherwise keep them from one turn to the next. Tables are full all the time here,
/// so most rows go straight to partitions.
#[test]
fn groups_first_with_many_rows_and_keys() {
    const KEYS: i64 = 200_000;
    let engine = |threads: usize, groups_first: GroupsFirst| {
        let joins = JoinOptions { groups_first, ..Default::default() };
        let mut engine = make_engine(Options { threads, joins, groups: GroupOptions { table_size: 0, ..Default::default() }, ..Default::default() });
        let column = |rows: i64, value: &dyn Fn(i64) -> i64| MemoryColumn::int64(&(0..rows).map(value).collect::<Vec<_>>());
        engine.add("keys", MemoryTable::new(vec![("k".into(), column(KEYS, &|row| row)), ("x".into(), column(KEYS, &|row| row % 10))]));
        engine.add("many", MemoryTable::new(vec![("k".into(), column(4 * KEYS, &|row| row * 7919 % KEYS)), ("v".into(), column(4 * KEYS, &|row| row % 1000))]));
        engine
    };
    let sql = "SELECT keys.x, sum(many.v), count(*) FROM many JOIN keys ON keys.k = many.k GROUP BY keys.x ORDER BY keys.x";
    let expected = rows(&engine(1, GroupsFirst::Never).query(sql).unwrap());
    assert_eq!(expected.len(), 10);
    for way in (0..10).map(GroupsFirst::Random).chain([GroupsFirst::Always]) {
        for threads in [1, 3] {
            assert_eq!(rows(&engine(threads, way).query(sql).unwrap()), expected, "{way:?}, {threads} threads");
        }
    }
}

/// Groups come in the order of their hashes. If the ones after the join had the same hashes, each of them would have to pass more and more of the others in their table, and this would take
/// minutes instead of a fraction of a second.
#[test]
fn groups_first_by_the_same_key() {
    const KEYS: i64 = 1_500_000;
    let joins = JoinOptions { groups_first: GroupsFirst::Always, ..Default::default() };
    let mut engine = make_engine(Options { threads: 1, joins, groups: GroupOptions { table_size: 1 << 30, ..Default::default() }, ..Default::default() });
    let column = |rows: i64| MemoryColumn::int64(&(0..rows).map(|row| row * 7919 % KEYS).collect::<Vec<_>>());
    engine.add("keys", MemoryTable::new(vec![("k".into(), column(KEYS))]));
    engine.add("many", MemoryTable::new(vec![("k".into(), column(3 * KEYS))]));
    let start = Instant::now();
    let result = engine.query("SELECT count(*), sum(n) FROM (SELECT keys.k, count(*) AS n FROM many JOIN keys ON keys.k = many.k GROUP BY keys.k)").unwrap();
    assert_eq!(rows(&result), [[Some(KEYS as i128), Some(3 * KEYS as i128)]]);
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
}

/// The statistics of a single table say that these fit, but rows can be there several times after a join.
#[test]
fn copies_count_for_sums() {
    let large = 1 << 60;
    let keys = |count: usize| MemoryColumn::int64(&vec![7; count]);
    let run = |a: usize, b: usize, sql: &str| run(&[("a", vec![("k", keys(a)), ("v", MemoryColumn::int64(&vec![large; a]))]), ("b", vec![("k", keys(b))])], sql);
    for sql in ["SELECT sum(v) FROM a JOIN b USING (k)", "SELECT sum(v) FROM a JOIN b USING (k) GROUP BY k", "SELECT max(v), sum(v + 1) - 6 FROM a JOIN b USING (k) GROUP BY b.k HAVING count(*) > 0"] {
        assert_eq!(run(2, 3, sql).unwrap().last().unwrap().last(), Some(&Some(6 * large as i128)), "{sql}");
        assert_eq!(run(2, 4, sql).unwrap_err(), "the result of a sum doesn't fit in 64 bits", "{sql}");
        assert_eq!(run(4, 2, sql).unwrap_err(), "the result of a sum doesn't fit in 64 bits", "{sql}");
    }
}

/// Tables that several threads build, with keys that are close together or far apart, repeat or not, and have one or more columns.
#[test]
fn large_tables() {
    const ROWS: usize = 120_000;
    // Spreads the bits of a number, and never returns the same one for two of them.
    let far = |i: i64| (i.wrapping_mul(0x5851_f42d_4c95_7f2d) ^ 0x1234_5678).swap_bytes();
    let shuffled = |i: usize| (i * 7919 % ROWS) as i64;
    let mut random = Random(1);
    let kinds: [(&str, Vec<i64>); 8] = [
        ("every number", (0..ROWS).map(shuffled).collect()),
        ("some numbers", (0..ROWS).map(|i| shuffled(i) * 30 - 1_000_000).collect()),
        ("far apart", (0..ROWS).map(|i| far(shuffled(i))).collect()),
        ("several rows each", (0..ROWS).map(|_| random.below(ROWS / 4) as i64).collect()),
        ("several rows each, far apart", (0..ROWS).map(|_| far(random.below(ROWS / 4) as i64)).collect()),
        // Then the different keys move to a smaller table.
        ("many rows each, far apart", (0..ROWS).map(|_| far(random.below(ROWS / 30) as i64)).collect()),
        ("one with many rows", (0..ROWS).map(|i| far(if i % 3 == 0 { 0 } else { i as i64 })).collect()),
        ("extremes", (0..ROWS as i64 / 3).flat_map(|i| [i64::MIN + i, i64::MAX - i, i]).collect()),
    ];
    let default = JoinOptions::default();
    let mut engines = vec![("default", default.clone())];
    engines.extend(KINDS.map(|(tables, filters)| ("forced", JoinOptions { tables, filters, ..default.clone() })));
    for (name, stored) in kinds {
        let mut values: HashMap<i64, (i128, i128)> = HashMap::new();
        for (i, key) in stored.iter().enumerate() {
            let (count, sum) = values.entry(*key).or_default();
            (*count, *sum) = (*count + 1, *sum + i as i128);
        }
        let most = values.values().map(|(count, _)| *count).max().unwrap();
        // How many rows of the other table have a match, out of 100.
        for hits in [3, 100] {
            // With many matches, few rows are enough.
            let rows = if most > 1000 { 3000 } else if most > 30 { 30_000 } else { 5 * ROWS };
            let looked_up: Vec<i64> = (0..rows).map(|_| if random.below(100) < hits { stored[random.below(ROWS)] } else { far(random.next() as i64 | 1 << 62) }).collect();
            let matches = || looked_up.iter().filter_map(|key| values.get(key));
            let expected = vec![vec![Some(matches().map(|(count, _)| count).sum::<i128>()), Some(matches().map(|(_, sum)| sum).sum::<i128>())]];
            let table = |keys: &[i64]| {
                let columns = [
                    ("k", MemoryColumn::int64(keys)),
                    ("low", MemoryColumn::int64(&keys.iter().map(|key| key & 0xffff).collect::<Vec<_>>())),
                    ("high", MemoryColumn::int64(&keys.iter().map(|key| key >> 16).collect::<Vec<_>>())),
                    ("s", MemoryColumn::text(&keys.iter().map(|key| Some(if key % 2 == 0 { key.to_string() } else { format!("a longer one: {key}") })).collect::<Vec<_>>())),
                    ("v", MemoryColumn::int64(&(0..keys.len() as i64).collect::<Vec<_>>())),
                ];
                columns.map(|(name, column)| (name.to_string(), column)).to_vec()
            };
            let (a, b) = (table(&looked_up), table(&stored));
            for (kind, joins) in &engines {
                let mut engine = make_engine(Options { threads: 4, joins: JoinOptions { rule: with_last(0), ..joins.clone() }, ..Default::default() });
                engine.add("a", MemoryTable::new(a.clone()));
                engine.add("b", MemoryTable::new(b.clone()));
                for keys in ["k", "s", "low, high", "s, k"] {
                    let sql = format!("SELECT count(*), sum(b.v) FROM a JOIN b USING ({keys})");
                    assert_eq!(self::rows(&engine.query(&sql).unwrap()), expected, "{sql} with {name}, {hits}% match, {kind} {:?} {:?}", joins.tables, joins.filters);
                }
            }
        }
    }
}

/// If one key has many matches, there could be more rows than what sums in groups can have. That only matters if there are.
#[test]
fn far_fewer_rows_than_possible() {
    const ROWS: i64 = 100_000;
    let column = |value: fn(i64) -> i64| MemoryColumn::int64(&(0..ROWS).map(value).collect::<Vec<_>>());
    let tables = [("a", vec![("k", column(|i| i)), ("v", column(|i| i << 28))]), ("b", vec![("k", column(|i| i.max(ROWS / 2)))])];
    let rows = run(&tables, "SELECT k, sum(v), count(*) FROM a JOIN b USING (k) GROUP BY k HAVING count(*) > 1").unwrap();
    let count = (ROWS / 2 + 1) as i128;
    assert_eq!(rows, [[Some(ROWS as i128 / 2), Some(count * (ROWS as i128 / 2 << 28)), Some(count)]]);
}

/// More rows than 32 bits can count, all of them from one morsel.
#[test]
fn billions_of_rows() {
    const ROWS: usize = 66_000;
    let column = |value| MemoryColumn::int32(&[value; ROWS]);
    // The sum of the last one, or already of its low halves, doesn't fit in 64 bits.
    let large = (1i64 << 40) - 1;
    let [grouped, all_pairs] = [OptimizerOptions::default(), with_all_pairs()].map(|optimizer| {
        let mut engine = make_engine(Options { threads: 4, optimizer, ..Default::default() });
        let columns = vec![("k".into(), column(1)), ("v".into(), column(2_000_000_000)), ("w".into(), MemoryColumn::int64(&vec![large; ROWS]))];
        engine.add("a", MemoryTable::new(columns));
        engine.add("b", MemoryTable::new(vec![("k".into(), column(1))]));
        engine
    });
    let count = (ROWS * ROWS) as i64;
    let check = |engine: &Engine, sql: &str, expected: &[runtime::Value]| {
        let result = engine.query(sql).unwrap();
        assert_eq!(result.rows.iter().next().unwrap().map(|value| value.unwrap()).collect::<Vec<_>>(), expected);
    };
    for engine in [&grouped, &all_pairs] {
        let expected = [runtime::Value::Integer(count), runtime::Value::Integer(count * 2_000_000_000), runtime::Value::Float64(large as f64)];
        check(engine, "SELECT count(*), sum(v), avg(w) FROM a JOIN b USING (k)", &expected);
    }
    // In groups of all pairs, there's only room for the sums of fewer rows.
    let sql = "SELECT k, avg(w) FROM a JOIN b USING (k) GROUP BY k";
    check(&grouped, sql, &[runtime::Value::Integer(1), runtime::Value::Float64(large as f64)]);
    let error = all_pairs.query(sql).unwrap_err().to_string();
    assert_eq!(error, "not supported: this query if there are more than 4294967295 rows after joining");
}

/// Without groups before the joins, which would do without most of the pairs.
fn with_all_pairs() -> OptimizerOptions {
    OptimizerOptions { without: [Optimization::GroupingFirst].into(), ..Default::default() }
}

/// A single batch has two billion rows, which would take several seconds.
#[test]
fn copying_matches_can_stop() {
    let mut engine = make_engine(Options { threads: 3, optimizer: with_all_pairs(), joins: JoinOptions { rule: with_last(0), ..Default::default() }, ..Default::default() });
    engine.add("a", MemoryTable::new(vec![("k".into(), MemoryColumn::int32(&[1; 2000]))]));
    engine.add("b", MemoryTable::new(vec![("k".into(), MemoryColumn::int32(&[1; 1_000_000])), ("v".into(), MemoryColumn::int32(&[5; 1_000_000]))]));
    let start = Instant::now();
    assert_eq!(rows(&engine.query("SELECT v FROM a JOIN b USING (k) LIMIT 3").unwrap()), [[Some(5)]; 3]);
    let cancel = Cancel::new();
    std::thread::scope(|scope| {
        let query = scope.spawn(|| engine.query_with("SELECT avg(v + a.k) FROM a JOIN b USING (k)", &cancel));
        std::thread::sleep(Duration::from_millis(300));
        cancel.cancel();
        assert!(matches!(query.join().unwrap(), Err(Error::Cancelled)));
    });
    assert!(start.elapsed() < Duration::from_secs(2), "it took {:?}", start.elapsed());
}

/// Each of 25 million pairs compares two texts of 3,000 bytes that are the same, which takes several seconds. A broken file can have such rows, and then somebody has to be able to stop it.
#[test]
fn comparing_long_texts_can_stop() {
    let mut engine = make_engine(Options { threads: 1, query_memory: 64 << 20, optimizer: with_all_pairs(), ..Default::default() });
    engine.add("a", MemoryTable::new(vec![("k".into(), MemoryColumn::int32(&[1; 5000])), ("t".into(), MemoryColumn::text(&vec![Some("x".repeat(3000)); 5000]))]));
    let cancel = Cancel::new();
    std::thread::scope(|scope| {
        let query = scope.spawn(|| engine.query_with("SELECT count(*), min(a.t), max(b.t) FROM a JOIN a AS b USING (k)", &cancel));
        std::thread::sleep(Duration::from_millis(300));
        let start = Instant::now();
        cancel.cancel();
        assert!(matches!(query.join().unwrap(), Err(Error::Cancelled)));
        assert!(start.elapsed() < Duration::from_secs(1), "it took {:?}", start.elapsed());
    });
}

/// If nothing is needed of a table, and duplicates make no difference, each match only counts once, whichever table comes last. There are four billion pairs.
#[test]
fn only_the_first_matches_count() {
    for last in [0, 1] {
        let mut engine = make_engine(Options { threads: 3, joins: JoinOptions { rule: with_last(last), ..Default::default() }, ..Default::default() });
        let keys = |rows: i32| MemoryColumn::int32(&(0..rows).map(|row| row % 2).collect::<Vec<_>>());
        engine.add("a", MemoryTable::new(vec![("k".into(), keys(80_000)), ("v".into(), MemoryColumn::int32(&(0..80_000).map(|row| row / 8).collect::<Vec<_>>()))]));
        engine.add("b", MemoryTable::new(vec![("k".into(), keys(100_000))]));
        let start = Instant::now();
        assert_eq!(rows(&engine.query("SELECT min(v), max(v), count(DISTINCT v) FROM a JOIN b USING (k)").unwrap()), [[Some(0), Some(9_999), Some(10_000)]]);
        assert_eq!(engine.query("SELECT DISTINCT v, a.k FROM a JOIN b USING (k)").unwrap().rows.len(), 20_000);
        assert!(start.elapsed() < Duration::from_secs(2), "it took {:?}", start.elapsed());
    }
}

/// Whatever can fail is only calculated for rows that have a match everywhere.
#[test]
fn rows_without_a_match_never_fail() {
    let ints = |values: &[i32]| MemoryColumn::int32(values);
    // The last row of `a` fails in all of these. It has a match in `b`, but not in `c`.
    let tables = |c: &[i32]| [
        ("a", vec![("k", ints(&[1, 2, 3])), ("x", ints(&[5, 6, i32::MAX]))]),
        ("b", vec![("k", ints(&[1, 2, 3, 3])), ("j", ints(&[10, 20, 30, 30])), ("y", ints(&[1, 1, 0, 0]))]),
        ("c", vec![("j", ints(c))]),
    ];
    let from = "FROM a, b, c WHERE a.k = b.k AND b.j = c.j";
    for (sql, expected) in [
        (format!("SELECT x + 1 {from}"), vec![6, 7]),
        (format!("SELECT x {from} AND x + a.k > 5"), vec![5, 6]),
        // Conditions about several tables use 64 bits, so it takes more than a 32-bit integer can have.
        (format!("SELECT x {from} AND x * 5000000000 > y"), vec![5, 6]),
        (format!("SELECT x // y {from}"), vec![5, 6]),
        (format!("SELECT max(x + a.k * 2) {from} GROUP BY x"), vec![7, 10]),
        (format!("SELECT x {from} AND 100 // y > a.k + c.j ORDER BY x * 3"), vec![5, 6]),
        ("SELECT z FROM (SELECT k, x + 1 AS z FROM a) AS a, b, c WHERE a.k = b.k AND b.j = c.j".into(), vec![6, 7]),
        ("SELECT z FROM (SELECT x // y AS z, j FROM a JOIN b USING (k)) AS s JOIN c USING (j)".into(), vec![5, 6]),
    ] {
        let expected: Vec<Vec<Option<i128>>> = expected.into_iter().map(|number| vec![Some(number)]).collect();
        assert_eq!(run(&tables(&[10, 20]), &sql).unwrap(), expected, "{sql}");
        assert!(run(&tables(&[10, 20, 30]), &sql).is_err(), "{sql}");
    }
}

#[test]
fn null_nan_and_zero_as_keys() {
    let floats = |values: &[Option<f64>]| MemoryColumn::nullable(Type::Float64, &values.iter().map(|value| value.map(|value| value.to_bits() as i64)).collect::<Vec<_>>());
    let small = |values: &[f32]| MemoryColumn::typed(Type::Float32, &values.iter().map(|value| value.to_bits() as i32 as i64).collect::<Vec<_>>());
    let numbers = |count: i64| MemoryColumn::int64(&(0..count).collect::<Vec<_>>());
    let tables = [
        ("a", vec![("k", floats(&[None, Some(f64::NAN), Some(0.0), Some(-0.0), Some(1.5)])), ("n", numbers(5))]),
        ("b", vec![("k", floats(&[Some(-f64::NAN), None, Some(-0.0), Some(2.5)])), ("n", numbers(4))]),
        ("c", vec![("k", small(&[f32::NAN, 0.0, 2.5])), ("n", numbers(3))]),
    ];
    // What's known about the values of a stored table also has to be right if all of them are negative.
    let negative = [-2.5, -8.0, -1.0, -3e300, -1e-300, -7.0].map(Some);
    let tables = tables.into_iter().chain([("d", vec![("k", floats(&negative)), ("n", numbers(6))]), ("e", vec![("n", numbers(6))])]);
    let tables: Vec<_> = tables.collect();
    for (limit, expected) in [(1, vec![3]), (2, vec![1, 3]), (4, vec![0, 1, 3, 5])] {
        let expected: Vec<Vec<Option<i128>>> = expected.into_iter().map(|n| vec![Some(n)]).collect();
        assert_eq!(run(&tables, &format!("SELECT n FROM d JOIN e USING (n) ORDER BY k LIMIT {limit}")).unwrap(), expected);
    }
    let pairs = |pairs: &[[i128; 2]]| pairs.iter().map(|pair| pair.map(Some).to_vec()).collect::<Vec<_>>();
    assert_eq!(run(&tables, "SELECT a.n, b.n FROM a JOIN b USING (k)").unwrap(), pairs(&[[1, 0], [2, 2], [3, 2]]));
    assert_eq!(run(&tables, "SELECT b.n, c.n FROM b JOIN c ON b.k = c.k").unwrap(), pairs(&[[0, 0], [2, 1], [3, 2]]));
    assert_eq!(run(&tables, "SELECT a.n, c.n FROM a, b, c WHERE a.k = b.k AND b.k = c.k").unwrap(), pairs(&[[1, 0], [2, 1], [3, 1]]));
}

/// The same table 25 times, where each one has the next number, and all of them together.
#[test]
fn many_tables() {
    const TABLES: usize = 25;
    let column = |more: i64| MemoryColumn::int64(&(0..100).map(|i| i + more).collect::<Vec<_>>());
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("i".into(), column(0)), ("next".into(), column(1))]));
    let tables: Vec<String> = (0..TABLES).map(|i| format!("t t{i}")).collect();
    let run = |condition: &dyn Fn(usize) -> String| {
        let conditions: Vec<String> = (1..TABLES).map(condition).collect();
        let sql = format!("SELECT count(*), min(t0.i), max(t{}.i) FROM {} WHERE {}", TABLES - 1, tables.join(", "), conditions.join(" AND "));
        rows(&engine.query(&sql).unwrap())
    };
    assert_eq!(run(&|i| format!("t{}.next = t{i}.i", i - 1)), [[Some(101 - TABLES as i128), Some(0), Some(99)]]);
    assert_eq!(run(&|i| format!("t0.next = t{i}.i")), [[Some(99), Some(0), Some(99)]]);
}

/// Each of these is unusual in some way, over tables of a few rows and one without any.
#[test]
fn special_joins() {
    let ints = |values: &[Option<i64>]| values.to_vec();
    let int = |name: &str, values: &[Option<i64>]| TestColumn::new(name, Type::Int32, ints(values), true);
    let long = |name: &str, values: &[Option<i64>]| TestColumn::new(name, Type::Int64, ints(values), true);
    let text = |name: &str, values: &[Option<i64>]| {
        let texts = ["x", "y", "a longer string than the others", "z"].map(String::from).to_vec();
        TestColumn { name: name.into(), ty: Type::Text, values: ints(values), texts, nullable: true }
    };
    let price = |name: &str, values: &[Option<i64>]| TestColumn::new(name, Type::Decimal { digits: 15, scale: 2 }, ints(values), true);
    let tables = [
        ("a", vec![int("i", &[Some(1), Some(2), Some(2), None, Some(i32::MAX as i64)]), long("l", &[Some(10), Some(20), None, Some(40), Some(i64::MAX)]), text("s", &[Some(0), Some(1), Some(2), None, Some(3)]), price("m", &[Some(100), Some(200), Some(250), None, Some(400)])]),
        ("b", vec![int("i", &[Some(2), Some(3), None, Some(2)]), long("k", &[Some(2), Some(3), Some(4), Some(i64::MIN)]), text("s", &[Some(1), None, Some(2), None])]),
        ("c", vec![int("i", &[Some(3), Some(4), Some(2)]), int("z", &[Some(7), None, Some(9)])]),
        ("empty", vec![int("i", &[]), int("e", &[]), text("s", &[])]),
    ];
    let queries = [
        // A key that isn't null without a row of the table that it's from.
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i = b.i LEFT JOIN c ON coalesce(b.i, 3) = c.i",
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i = b.i AND b.k > 0 LEFT JOIN c ON CASE WHEN b.i IS NULL THEN 4 ELSE b.i END = c.i AND a.i < 9",
        // Whether there's a row of a subquery, if its join runs on its own, and an outer join may then have none of all that.
        "SELECT c.z, one, one IS NULL FROM c LEFT JOIN (a LEFT JOIN (SELECT i, 1 AS one FROM b) AS s ON a.i = s.i JOIN c AS d ON coalesce(s.i, 3) = d.i) ON c.i = a.i",
        "SELECT c.z FROM c LEFT JOIN (a LEFT JOIN (SELECT i, 1 AS one FROM b) AS s ON a.i = s.i JOIN c AS d ON coalesce(s.i, 3) = d.i) ON c.i = a.i WHERE one IS NULL",
        "SELECT c.z, a.l, one IS NULL FROM (a LEFT JOIN (SELECT i, 1 AS one FROM b) AS s ON a.i = s.i AND a.l > 10) FULL JOIN c ON c.i = a.i",
        // Only rows without a match are left on the right side of another join, and more conditions are about what's null in there.
        "SELECT a.l FROM a WHERE a.i IN (SELECT b.k FROM b LEFT JOIN c ON b.i = c.i WHERE c.i IS NULL AND coalesce(c.z, 5) < 7)",
        "SELECT a.l FROM a WHERE a.i > 1 OR NOT EXISTS (SELECT * FROM b LEFT JOIN c ON b.i = c.i WHERE a.i = b.k AND c.i IS NULL AND c.z > 7)",
        "SELECT a.l, s.k, s.z FROM a LEFT JOIN (SELECT b.k, c.z FROM b LEFT JOIN c ON b.i = c.i WHERE c.i IS NULL AND c.z IS NULL) AS s ON a.i = s.k",
        "SELECT a.l, s.k, s.z FROM a LEFT JOIN (SELECT b.k, c.z FROM b LEFT JOIN c ON b.i = c.i WHERE c.i IS NULL AND c.z > 7) AS s ON a.i = s.k",
        // Conditions about what an outer join adds. They leave out rows with a match, and not the matches.
        "SELECT c.z, b.k FROM c LEFT JOIN b ON c.i = b.k WHERE b.s IS NULL",
        "SELECT c.z, b.k, a.l FROM c LEFT JOIN b ON c.i = b.k JOIN a ON a.i <= c.i WHERE b.s IS NULL OR b.k * 5 < a.l",
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i = b.k LEFT JOIN c ON a.i = c.i WHERE coalesce(b.i, c.i, 7) = 7 OR upper(b.s) = 'X' OR b.s < a.s",
        "SELECT a.l, s.k, s.z FROM a LEFT JOIN (SELECT b.k, b.s, c.z FROM b LEFT JOIN c ON b.k = c.i) AS s ON a.i = s.k JOIN c AS d ON d.i = a.i WHERE s.z IS NULL OR s.z > d.z - 5 AND length(s.s) IS NULL",
        "SELECT c.z, s.t FROM c LEFT JOIN LATERAL (SELECT sum(b.i) AS t FROM b WHERE b.k = c.i) AS s ON true WHERE s.t IS NULL OR s.t < c.z",
        // Two tables on the left have the key, but the other condition is only about one of them.
        "SELECT a.l, b.k, z FROM a JOIN b ON a.i = b.i LEFT JOIN c ON b.i = c.i AND b.k + 5 < c.z",
        "SELECT a.l, b.k, z FROM a JOIN b ON a.i = b.i LEFT JOIN c ON b.i = c.i AND a.l < c.z",
        "SELECT a.l, b.k, z FROM a JOIN b ON a.i = b.i FULL JOIN c ON b.i = c.i AND b.k < c.z",
        // A condition that's only about the right side is a key of its own there, which only one of the tables on the left gets.
        "SELECT a.l, b.k, c.z, d.z FROM (a JOIN b ON a.i = b.i) FULL JOIN (c JOIN c AS d ON c.i = d.i) ON a.i = c.i AND c.z > 7",
        "SELECT a.l, b.k, c.z, d.z FROM (a JOIN b ON a.i = b.i) FULL JOIN (c JOIN c AS d ON c.i = d.i) ON b.i IS NOT DISTINCT FROM d.i AND c.z IS NOT NULL",
        "SELECT a.l, b.k, z FROM (a JOIN b ON a.i = b.i) FULL JOIN c ON c.z > 7",
        "SELECT a.l, b.k, z FROM (a CROSS JOIN b) FULL JOIN c ON c.z > 7",
        // Whatever a side of a full join needs to check has to be done before rows without a match are added.
        "SELECT a.l, b.k, z FROM a JOIN b ON a.i = b.i AND a.l > b.k FULL JOIN c ON c.i = a.i",
        "SELECT a.l, b.k, z FROM c FULL JOIN (a JOIN b ON a.i = b.i AND a.l > b.k) ON c.i = a.i",
        "SELECT a.l, b.k, z FROM a JOIN b ON a.i = b.i AND a.s = b.s FULL JOIN c ON c.i = a.i",
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i = b.i JOIN c ON coalesce(b.i, 3) = c.i FULL JOIN empty ON a.i = e",
        "SELECT s.l, z FROM (SELECT * FROM a WHERE l - i > 8) AS s FULL JOIN c ON c.i = s.i",
        "SELECT s.l, z FROM c FULL JOIN (SELECT * FROM a WHERE l - i > 8) AS s ON c.i = s.i",
        "SELECT a.l, b.k, z FROM a JOIN b ON a.i = b.i AND a.l - b.i > 5 FULL JOIN c ON c.i = a.i",
        "SELECT a.l, b.k, c.z, d.z FROM a LEFT JOIN b ON a.i = b.i JOIN c ON coalesce(b.i, 3) = c.i FULL JOIN c AS d ON a.i = d.i",
        // Without a match, everything that a subquery calculates is null, also if it's a constant. Here, it's known before the join runs that there's none.
        "SELECT a.l, one, one IS NULL FROM a LEFT JOIN (SELECT i, 1 AS one FROM b) AS s ON a.i = s.i WHERE s.i IS NULL",
        "SELECT a.l, seven, len(two)::INTEGER FROM a LEFT JOIN (SELECT i, coalesce(k, 7) AS seven, [i, 5] AS two FROM b) AS s ON a.i = s.i AND a.l > 10 WHERE s.i IS NULL",
        "SELECT c.z, one, len(two)::INTEGER FROM (SELECT i, 1 AS one, [i, 5] AS two FROM a) AS s RIGHT JOIN c ON c.i = s.i WHERE s.i IS NULL",
        "SELECT a.l, count(one), max(name) FROM a LEFT JOIN (SELECT i, 1 AS one, 'a name that is always there' AS name FROM b) AS s ON a.i = s.i LEFT JOIN c ON c.i = a.i WHERE s.i IS NULL GROUP BY a.l",
        // Rows that a condition leaves out after all joins still count as a match before that.
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i = b.i FULL JOIN c ON c.i = a.i WHERE b.i IS NULL",
        "SELECT a.l, b.k, z FROM c FULL JOIN (a LEFT JOIN b ON a.i = b.i) ON c.i = a.i WHERE b.i IS NULL",
        "SELECT a.l, b.k, c.z, d.z FROM a LEFT JOIN b ON a.i = b.i LEFT JOIN c ON a.i = c.i FULL JOIN c AS d ON d.i = a.i WHERE b.i IS NULL AND (c.i IS NULL OR c.z > 0)",
        // A table that was stored for one of the joins has to be stored again for the last one.
        "SELECT a.l, b.k, c.z, g.k FROM a LEFT JOIN b ON a.l = b.k LEFT JOIN c ON a.i = c.i ANTI JOIN empty ON a.i = empty.i AND a.l < e JOIN c AS d ON a.i = d.i FULL JOIN b AS g ON a.i = g.i",
        // Several joins with the same key. What some of them are sorted by is null in rows that others still have to find.
        "SELECT a.l FROM a ANTI JOIN b ON a.i = b.i AND a.l < b.k ANTI JOIN c ON a.i = c.i",
        "SELECT a.l, z FROM a ANTI JOIN b ON a.i = b.i AND a.l < b.k LEFT JOIN c ON a.i = c.i",
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i = b.i AND a.l BETWEEN b.k AND b.k + 20 LEFT JOIN c ON a.i = c.i AND a.l > c.z",
        // Without any equality, or only one that isn't about two tables.
        "SELECT a.i, b.i FROM a, b",
        "SELECT count(*) FROM a, b, c",
        "SELECT a.i, b.k FROM a JOIN b ON a.i < b.i",
        "SELECT a.i, b.k FROM a, b WHERE a.i = 1 AND b.i = 3",
        "SELECT a.l, b.k FROM a, b WHERE a.i = b.i OR a.s = b.s",
        "SELECT a.l, b.k, z FROM a, b, c WHERE a.i = b.i",
        "SELECT a.l, b.k FROM a LEFT JOIN b ON a.i > b.i",
        "SELECT a.l, b.k FROM a LEFT JOIN b ON false",
        "SELECT a.l, b.k FROM a FULL JOIN b ON a.i > b.i AND a.l < 30",
        "SELECT a.l, b.k FROM a FULL JOIN b ON true",
        "SELECT a.l FROM a SEMI JOIN b ON a.i > b.i",
        "SELECT a.l FROM a ANTI JOIN b ON a.i <> b.i",
        "SELECT a.l FROM a ANTI JOIN empty ON true",
        "SELECT a.l FROM a SEMI JOIN b ON true",
        "SELECT a.l, z FROM a JOIN c ON a.i BETWEEN c.i - 1 AND c.i + 1",
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i <= b.i LEFT JOIN c ON b.i <= c.i AND a.i < c.z",
        // Ranges with two ends around the same column, and ones that need the rows of each other.
        "SELECT a.l, z FROM a JOIN c ON a.i + 1 >= c.i AND a.i < c.i + 2",
        "SELECT a.l, z FROM a LEFT JOIN c ON a.i BETWEEN c.i - 1 AND c.i",
        "SELECT a.l, z FROM a FULL JOIN c ON a.i > c.i - 2 AND a.i <= c.i - 1",
        "SELECT a.l FROM a SEMI JOIN c ON a.i BETWEEN c.i - 2 AND c.i + 1",
        "SELECT z FROM c ANTI JOIN a ON a.i BETWEEN c.i AND c.i + 3",
        "SELECT a.l, b.k, z FROM a, b, c WHERE a.i <= b.i AND b.i <= c.i AND c.i < a.i + 2",
        "SELECT a.l, b.k, z FROM a, b, c WHERE a.i = b.i AND b.k < c.z AND c.i > a.l - 9",
        // What a table is sorted by is null in a row that others look up by its key.
        "SELECT a.l, b.k, z FROM b JOIN a ON a.i = b.i LEFT JOIN c ON a.i = c.i AND a.l < c.z",
        "SELECT a.l, b.k, z FROM b JOIN a ON a.i = b.i FULL JOIN c ON a.i = c.i AND a.l < c.z",
        // Keys that have to be calculated. Those that don't fit have no match.
        "SELECT a.l, b.k FROM a JOIN b ON a.m = b.k",
        "SELECT a.l, b.k FROM a LEFT JOIN b ON a.i + 1 = b.i WHERE a.i IS NULL OR a.i < 100",
        "SELECT a.l, b.k FROM a JOIN b ON a.l - 8 = b.k",
        "SELECT a.l, b.k FROM a JOIN b ON a.i * 2 - 1 = b.i WHERE a.i < 100",
        "SELECT a.l, b.k FROM a JOIN b ON a.s = coalesce(b.s, 'x')",
        "SELECT a.l, c.k FROM a JOIN (SELECT k, coalesce(s, 'x') AS s FROM b) AS c USING (s)",
        "SELECT a.l, b.k FROM a FULL JOIN b ON coalesce(a.s, 'z') = CASE WHEN b.k > 2 THEN b.s ELSE 'y' END",
        // What isn't null in a subquery still is without a match.
        "SELECT a.l, one, y FROM a LEFT JOIN (SELECT i, 1 AS one, coalesce(k, 0) + 1 AS y FROM b WHERE k < 100) AS s ON a.i = s.i",
        "SELECT one, two, a, b FROM (SELECT i AS a, 1 AS one FROM a) FULL JOIN (SELECT i AS b, 'two' AS two FROM b) ON a = b",
        "SELECT a.l, one FROM a LEFT JOIN (SELECT b.i, 1 AS one FROM b LEFT JOIN c USING (i)) AS s ON a.i = s.i WHERE one IS NULL",
        "SELECT count(one), count(*) FROM a LEFT JOIN (SELECT 1 AS one FROM b WHERE k = 3) ON a.i = 2",
        // `USING`, in which the side with a row counts, and `NATURAL`.
        "SELECT * FROM a RIGHT JOIN b USING (i)",
        "SELECT * FROM a FULL JOIN b USING (i)",
        "SELECT * FROM a FULL JOIN b USING (i) FULL JOIN c USING (i)",
        "SELECT i, a.i, b.i, c.i FROM a FULL JOIN b USING (i) LEFT JOIN c USING (i)",
        "SELECT * FROM a NATURAL JOIN b",
        "SELECT * FROM a NATURAL LEFT JOIN c",
        "SELECT * FROM a SEMI JOIN b USING (i, s)",
        // Brackets, and conditions that need others first.
        "SELECT a.l, b.k, z FROM a LEFT JOIN (b JOIN c ON b.i = c.i) ON a.i = b.i",
        "SELECT a.l, b.k, z FROM a LEFT JOIN (b LEFT JOIN c ON b.i = c.i) ON a.i = b.i AND z IS NOT NULL",
        "SELECT a.l, b.k, z FROM a LEFT JOIN b ON a.i = b.i JOIN c ON c.i = coalesce(b.i + 1, a.i + 2) WHERE a.i < 100 OR a.i IS NULL",
        "SELECT a.l, b.k, z FROM (a FULL JOIN b ON a.i = b.i) JOIN c ON c.i = b.i",
        "SELECT a.l, b.k, z FROM (a FULL JOIN b ON a.i = b.i) JOIN c ON c.i = b.i OR a.i = 1",
        "SELECT a.l, z FROM a JOIN c ON a.i < c.i ANTI JOIN b ON b.i = a.i AND b.k < z",
        "SELECT a.l, b.k FROM a LEFT JOIN b ON a.i = b.i ANTI JOIN c ON b.i = c.i",
        // The end of a range that depends on comparing two strings first.
        "SELECT a.l, c.i FROM a JOIN c ON CASE WHEN a.s = CASE WHEN a.i > 1 THEN a.s ELSE 'x' END THEN a.i END < c.i",
        "SELECT a.l, c.i FROM a LEFT JOIN c ON c.i > CASE WHEN a.s = CASE WHEN a.i > 1 THEN a.s ELSE 'x' END THEN a.i END",
        // Text that is put together from several tables, or that is a key.
        "SELECT a.l, b.k FROM a JOIN b ON a.s || '!' = b.s || '!'",
        "SELECT a.l, b.k, a.s || coalesce(b.s, '?') FROM a LEFT JOIN b ON a.i = b.i AND a.s || b.s <> 'yx'",
        "SELECT a.l FROM a SEMI JOIN b ON a.i = b.i AND length(a.s || b.s) < 5",
        "SELECT a.l FROM a ANTI JOIN b ON a.i <= b.i AND upper(a.s) || b.k > 'X'",
        "SELECT a.l, b.k FROM a FULL JOIN b ON a.i = b.i AND a.s || b.s LIKE '%y%' WHERE a.s || 'z' IS NOT NULL OR b.k > 3",
        "SELECT a.l, b.k FROM a JOIN b ON length(a.s || 'xy') >= b.i",
        // The same as anti joins, also if other joins come after them.
        "SELECT a.l, b.k FROM a LEFT JOIN b ON a.i = b.i WHERE b.i IS NULL",
        "SELECT a.l, b.k FROM a LEFT JOIN b ON a.i = b.i WHERE b.k IS NULL",
        "SELECT a.l, b.k, b.s, z FROM a LEFT JOIN b ON a.i = b.i LEFT JOIN c ON coalesce(b.i, a.i) < c.i WHERE b.i IS NULL",
        "SELECT a.l, b.k FROM (a LEFT JOIN b ON a.i = b.i) ANTI JOIN c ON b.i = c.i WHERE b.i IS NULL",
        // Tables without rows, and queries that need no columns.
        "SELECT a.l, e FROM a LEFT JOIN empty ON a.i = empty.i",
        "SELECT a.l, e FROM a FULL JOIN empty ON a.i = empty.i",
        "SELECT a.l, e FROM empty FULL JOIN a ON a.i = empty.i AND e IS NULL",
        "SELECT a.l FROM a ANTI JOIN empty ON a.i = empty.i",
        "SELECT a.l, z FROM a LEFT JOIN (empty JOIN c USING (i)) ON a.i = empty.i",
        "SELECT count(*) FROM a LEFT JOIN b ON a.i = b.i",
        "SELECT count(*) FROM a FULL JOIN b ON a.i = b.i",
        "SELECT count(*), count(b.i) FROM a LEFT JOIN b ON a.i = b.i AND a.l > 10",
        "SELECT sum(z), min(b.s) FROM empty RIGHT JOIN b USING (i) LEFT JOIN c USING (i)",
    ];
    let directory = Directory::new("special-joins-test");
    let setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    let queries: Vec<String> = queries.map(String::from).into();
    let expected = expected(&setup, &queries);
    // What's on disk depends on the order most of all.
    let on_disk = (2..60).flat_map(|seed| joining_engines(seed).into_iter().filter(|(name, _)| name.starts_with("on disk, ")).map(move |(name, engine)| (format!("{name}, seed {seed}"), engine)));
    for (name, mut engine) in joining_engines(1).into_iter().chain(on_disk) {
        tables.iter().for_each(|(name, columns)| engine.add(*name, table(columns)));
        for (sql, expected) in queries.iter().zip(&expected) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// `IS NOT DISTINCT FROM` finds its matches in a table, like `=`. Comparing all pairs of these rows would take minutes.
#[test]
fn null_as_a_key() {
    const ROWS: i64 = 300_000;
    let is_null = |row: i64| row % 100_000 == 7;
    // Each number is there once in `a`, and even ones twice in `b`. Both have three nulls.
    let numbers = |of: &dyn Fn(i64) -> i64| MemoryColumn::nullable(Type::Int64, &(0..ROWS).map(|row| (!is_null(row)).then(|| of(row))).collect::<Vec<_>>());
    let texts = |of: &dyn Fn(i64) -> i64| MemoryColumn::text(&(0..ROWS).map(|row| (!is_null(row)).then(|| format!("the key {}", of(row)))).collect::<Vec<_>>());
    let of_b = |row: i64| row / 2 * 2;
    let mut engine = engine();
    engine.add("a", MemoryTable::new(vec![("k".into(), numbers(&|row| row)), ("s".into(), texts(&|row| row))]));
    engine.add("b", MemoryTable::new(vec![("k".into(), numbers(&of_b)), ("s".into(), texts(&of_b))]));
    // Rows 7, 100,007 and 200,007 have no number, so three of them are only there once in `b`.
    let (pairs, keys) = ((ROWS - 3) + 9, ROWS / 2 + 3);
    for key in ["k", "s"] {
        for (sql, expected) in [
            (format!("SELECT count(*) FROM a JOIN b ON a.{key} IS NOT DISTINCT FROM b.{key}"), pairs),
            (format!("SELECT count(*) FROM a, b WHERE b.{key} IS NOT DISTINCT FROM a.{key}"), pairs),
            (format!("SELECT count(*) FROM a LEFT JOIN b ON a.{key} IS NOT DISTINCT FROM b.{key}"), pairs + ROWS - keys),
            (format!("SELECT count(*) FROM b LEFT JOIN a ON (a.{key} IS NOT DISTINCT FROM b.{key}) IS TRUE"), pairs),
            (format!("SELECT count(*) FROM a FULL JOIN b ON a.{key} IS NOT DISTINCT FROM b.{key}"), pairs + ROWS - keys),
            (format!("SELECT count(*) FROM a SEMI JOIN b ON a.{key} IS NOT DISTINCT FROM b.{key}"), keys),
            (format!("SELECT count(*) FROM a ANTI JOIN b ON a.{key} IS NOT DISTINCT FROM b.{key}"), ROWS - keys),
            (format!("SELECT count(*) FROM a WHERE EXISTS (SELECT * FROM b WHERE a.{key} IS NOT DISTINCT FROM b.{key})"), keys),
            (format!("SELECT sum((SELECT count(*) FROM b WHERE a.{key} IS NOT DISTINCT FROM b.{key})) FROM a"), pairs),
        ] {
            assert_eq!(engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}")).rows.iter().next().unwrap().next().unwrap().unwrap().to_string(), expected.to_string(), "{sql}");
        }
    }
}

/// If a condition is only about one side, rows for which it isn't true have no match, so nobody has to look for one. Checking it for all pairs of these
/// rows would take minutes.
#[test]
fn conditions_about_one_side() {
    const ROWS: i64 = 300_000;
    let numbers = |of: &dyn Fn(i64) -> Option<i64>| MemoryColumn::nullable(Type::Int64, &(0..ROWS).map(of).collect::<Vec<_>>());
    let texts = |bad: i64| MemoryColumn::text(&(0..ROWS).map(|row| Some(if row == bad { "bad".to_string() } else { row.to_string() })).collect::<Vec<_>>());
    let mut engine = engine();
    for name in ["a", "b", "c"] {
        // Three rows have no `x`.
        engine.add(name, MemoryTable::new(vec![
            ("k".into(), numbers(&Some)), ("three".into(), numbers(&|row| Some(row % 3))), ("x".into(), numbers(&|row| (row % 100_000 != 7).then_some(row))), ("s".into(), texts(ROWS)), ("bad".into(), texts(9)),
        ]));
    }
    engine.add("few", MemoryTable::new(vec![("three".into(), MemoryColumn::int64(&[0, 1, 2]))]));
    let all = |matches: i64, unmatched: i64| Ok((matches * ROWS + unmatched).to_string());
    let some = |count: i64| Ok(count.to_string());
    for (sql, expected) in [
        ("a LEFT JOIN b ON a.k < 2", all(2, ROWS - 2)),
        ("a LEFT JOIN b ON a.x IS NULL", all(3, ROWS - 3)),
        ("a LEFT JOIN b ON a.k < 0", some(ROWS)),
        ("a LEFT JOIN b ON a.k < 9 AND a.k % 4 = 1", all(2, ROWS - 2)),
        ("a LEFT JOIN b ON a.x IS NULL AND b.k < 5", some(15 + ROWS - 3)),
        ("a LEFT JOIN b ON a.k < 2 AND b.k <= a.k", some(3 + ROWS - 2)),
        ("a RIGHT JOIN b ON b.k < 2", all(2, ROWS - 2)),
        ("a FULL JOIN b ON a.k < 2", all(2, ROWS - 2)),
        ("a FULL JOIN b ON b.x IS NULL", all(3, ROWS - 3)),
        ("a FULL JOIN b ON a.k < 2 AND b.k < 3", some(6 + ROWS - 2 + ROWS - 3)),
        ("a FULL JOIN b ON a.k < 2 AND b.k < 3 AND a.k <> b.k", some(4 + ROWS - 2 + ROWS - 3)),
        ("a SEMI JOIN b ON a.k < 2", some(2)),
        ("a ANTI JOIN b ON a.k < 2", some(ROWS - 2)),
        ("a ANTI JOIN b ON a.k < 2 AND b.k > a.k + 299998", some(ROWS - 1)),
        ("a WHERE a.k = 7 OR EXISTS (SELECT * FROM b WHERE a.k < 2)", some(3)),
        // These know first what's in a subquery.
        ("a LEFT JOIN b ON a.k IN (SELECT k FROM c WHERE k % 100000 = 3)", all(3, ROWS - 3)),
        ("a LEFT JOIN b ON b.k IN (SELECT k FROM c WHERE k % 100000 = 3)", some(3 * ROWS)),
        ("a LEFT JOIN b ON EXISTS (SELECT * FROM c WHERE c.k = a.x AND c.k < 2)", all(2, ROWS - 2)),
        // Null if there are nulls, unless a value is found.
        ("a WHERE (x IN (SELECT x FROM b WHERE k < 5)) IS NULL", some(3)),
        ("(SELECT k, x FROM a GROUP BY k, x) AS a WHERE (x IN (SELECT x FROM b WHERE k <> 5)) IS NULL", some(4)),
        // The condition is about a table that isn't always there, or about several.
        ("a LEFT JOIN b ON a.k = b.k AND b.k < 5 LEFT JOIN c ON b.k < 2", all(2, ROWS - 2)),
        ("a LEFT JOIN b ON a.k = b.k AND b.k >= 4 LEFT JOIN c ON b.k IS NULL", all(4, ROWS - 4)),
        ("a LEFT JOIN b ON a.k = b.k LEFT JOIN c ON greatest(a.k, b.k) < 2", all(2, ROWS - 2)),
        ("a JOIN b ON a.k = b.k LEFT JOIN c ON a.k < 5 AND b.k > 2", all(2, ROWS - 2)),
        // A third of all rows has the same key.
        ("a LEFT JOIN b ON a.three = b.three AND a.k < 6", all(2, ROWS - 6)),
        ("a LEFT JOIN b ON a.three = b.three AND a.k < 9 AND b.k < a.k", some(9 + ROWS - 6)),
        ("a FULL JOIN b ON a.three = b.three AND a.k < 2 AND b.k < 9", some(6 + ROWS - 2 + ROWS - 6)),
        ("a ANTI JOIN b ON a.three = b.three AND a.k < 2", some(ROWS - 2)),
        ("a WHERE a.k = 7 OR EXISTS (SELECT * FROM b WHERE a.three = b.three AND a.k < 2)", some(3)),
        ("a JOIN few ON a.three = few.three LEFT JOIN b ON a.three = b.three AND a.k < 6", all(2, ROWS - 6)),
        ("(a JOIN few ON a.three = few.three) FULL JOIN b ON a.three = b.three AND a.k < 2 AND b.k < 9", some(6 + ROWS - 2 + ROWS - 6)),
        // Several tables on both sides have this key.
        ("(a JOIN few ON a.three = few.three) FULL JOIN (b JOIN few AS more ON b.three = more.three) ON a.three = b.three AND b.k < 6", all(2, ROWS - 6)),
        ("(a JOIN few ON a.three = few.three) FULL JOIN (b JOIN few AS more ON b.three = more.three) ON few.three = more.three AND b.k < 6", all(2, ROWS - 6)),
        // Without any equality, the condition can be about a side with several tables, or about the other one.
        ("(a JOIN c ON a.k = c.k) FULL JOIN b ON b.k < 2", all(2, ROWS - 2)),
        ("a LEFT JOIN b ON a.three = b.three AND CAST(a.s AS INTEGER) < 6", all(2, ROWS - 6)),
        ("a LEFT JOIN b ON a.three = b.three AND CAST(a.bad AS INTEGER) < 6", Err(())),
        ("a LEFT JOIN b ON a.k = b.k AND b.k <> 9 AND CAST(a.bad AS INTEGER) < 6", some(ROWS)),
        // If it can't be calculated, that only matters if there's something on the other side.
        ("a LEFT JOIN b ON CAST(a.s AS INTEGER) < 2", all(2, ROWS - 2)),
        ("a LEFT JOIN b ON CAST(a.bad AS INTEGER) < 2", Err(())),
        ("a LEFT JOIN b ON CAST(a.bad AS INTEGER) < 2 AND b.k < 0", some(ROWS)),
        ("a ANTI JOIN b ON CAST(a.bad AS INTEGER) < 2", Err(())),
        ("a FULL JOIN b ON CAST(b.s AS INTEGER) < 2", all(2, ROWS - 2)),
        ("a FULL JOIN b ON CAST(b.bad AS INTEGER) < 2", Err(())),
    ] {
        let start = std::time::Instant::now();
        let result = engine.query(&format!("SELECT count(*) FROM {sql}")).map(|result| result.rows.iter().next().unwrap().next().unwrap().unwrap().to_string());
        assert_eq!(result.as_ref().map_err(|_| ()), expected.as_ref().map_err(|_| ()), "{sql}: {:?}", result.as_ref().err());
        assert!(start.elapsed().as_secs() < 20, "{sql} takes {:?}", start.elapsed());
    }
}

const ROWS: i64 = 3000;

/// A row of `a` that can't be calculated, if there is one: its text isn't a number, and adding 1 to `x` or doubling it overflows. The column
/// `k` has what the others should be, and `few` is -1 only there.
fn with_a_bad_row(bad: Option<i64>) -> Vec<(&'static str, Vec<(&'static str, MemoryColumn)>)> {
    let rows = 0..ROWS;
    let is_bad = |row: i64| Some(row) == bad;
    let texts: Vec<String> = rows.clone().map(|row| if is_bad(row) { "bad".into() } else { (row % 90).to_string() }).collect();
    let numbers = |of: &dyn Fn(i64) -> i64| MemoryColumn::int64(&rows.clone().map(of).collect::<Vec<_>>());
    vec![
        ("a", vec![
            ("row", numbers(&|row| row)), ("s", MemoryColumn::text(&texts.iter().map(Some).collect::<Vec<_>>())), ("x", numbers(&|row| if is_bad(row) { i64::MAX } else { row % 90 })),
            ("k", MemoryColumn::nullable(Type::Int64, &rows.clone().map(|row| (!is_bad(row)).then_some(row % 90)).collect::<Vec<_>>())), ("few", numbers(&|row| if is_bad(row) { -1 } else { row % 7 })),
        ]),
        ("b", vec![("id", MemoryColumn::int64(&(0..60).chain(100..120).collect::<Vec<_>>()))]),
        ("c", vec![("few", MemoryColumn::int64(&[0, 1, 2, 5]))]),
        ("empty", vec![("few", MemoryColumn::int64(&[]))]),
        ("bad_too", vec![("few", MemoryColumn::int64(&[-1, 0, 1, 2]))]),
        ("d", vec![("few", MemoryColumn::int64(&[0, 1, 2, 5])), ("z", MemoryColumn::int64(&[1, 0, 1, 1]))]),
    ]
}

fn joining_with(tables: &[(&'static str, Vec<(&'static str, MemoryColumn)>)]) -> Vec<(String, Engine)> {
    let mut engines = joining_engines(5);
    for (_, engine) in &mut engines {
        for (name, columns) in tables {
            engine.add(*name, MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
        }
    }
    engines
}

/// A key that can't be calculated is an error if the query gets to that row. Which rows these are depends on the order of the joins, but never
/// on which thread is faster. And if it doesn't fail, the result is right.
#[test]
fn keys_that_fail() {
    // Nothing but the key says something about these rows, so all of them are needed. A left join only matters if something needs its rows.
    let alone = [
        "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id WHERE MORE", "SELECT count(*), sum(row), sum(id) FROM a LEFT JOIN b ON id = KEY WHERE MORE", "SELECT count(*), sum(row) FROM b LEFT JOIN a ON KEY = id AND MORE",
        "SELECT count(*) FROM a SEMI JOIN b ON KEY = id WHERE MORE", "SELECT count(*) FROM a ANTI JOIN b ON KEY = id WHERE MORE", "SELECT count(*) FROM b ANTI JOIN a ON KEY = id AND MORE",
        "SELECT count(*) FROM a WHERE MORE AND KEY IN (SELECT id FROM b)", "SELECT count(*) FROM a WHERE KEY NOT IN (SELECT id FROM b) AND MORE", "SELECT count(*) FROM a WHERE MORE AND EXISTS (SELECT 1 FROM b WHERE id = KEY)",
        "SELECT count(*) FROM b WHERE id IN (SELECT KEY FROM a WHERE MORE)",
        // Here, the condition doesn't rule out any rows.
        "SELECT count(*), sum(row), sum(id) FROM a LEFT JOIN b ON KEY = id AND MORE", "SELECT count(*), sum(row), sum(id) FROM a FULL JOIN b ON KEY = id AND MORE",
    ];
    // The bad row has no match in these, so an order can rule it out before anybody needs its key.
    let with_others = [
        "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id JOIN c ON a.few = c.few WHERE MORE", "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id JOIN empty ON a.few = empty.few WHERE MORE",
        "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id AND id > 1000 WHERE MORE", "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id WHERE MORE AND a.few IN (SELECT few FROM c)",
        "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id AND id > 5 WHERE MORE", "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id AND KEY < 50 WHERE MORE",
    ];
    for bad in [None, Some(0), Some(ROWS - 1)] {
        for (name, engine) in joining_with(&with_a_bad_row(bad)) {
            for (key, value) in [("s::BIGINT", "k"), ("s::INTEGER", "k"), ("x + 1", "k + 1"), ("x * 2 - 1", "k * 2 - 1"), ("x + x", "k + k"), ("(s::BIGINT)::DOUBLE", "k")] {
                for (sql, is_alone) in alone.iter().map(|sql| (sql, true)).chain(with_others.iter().map(|sql| (sql, false))) {
                    let run = |key: &str, more: &str| engine.query(&sql.replace("KEY", key).replace("MORE", more)).map(|result| rows(&result));
                    let fails = |result: &Result<Vec<Vec<Option<i128>>>, Error>| matches!(result, Err(Error::Compiler(error)) if error.is_about_row());
                    let result = run(key, "row >= 0");
                    let context = format!("{sql} with {key}, {name}, and {bad:?} is bad");
                    if bad.is_none() || !fails(&result) {
                        assert!(bad.is_none() || !is_alone, "{context} should fail");
                        assert_eq!(result.unwrap(), run(value, if bad.is_some() { "a.few >= 0" } else { "row >= 0" }).unwrap(), "{context}");
                    }
                    // Its own table rules it out.
                    let rules_out = !sql.contains("a LEFT JOIN b ON KEY = id AND") && !sql.contains("FULL");
                    if let Some(bad) = bad.filter(|_| rules_out) {
                        for more in [format!("row <> {bad}"), "a.few >= 0".into()] {
                            assert_eq!(run(key, &more).unwrap_or_else(|error| panic!("{context} and {more}: {error}")), run(value, &more).unwrap(), "{context} and {more}");
                        }
                    }
                    if !is_alone && !name.contains("random") {
                        for _ in 0..3 {
                            assert_eq!(fails(&run(key, "row >= 0")), fails(&run(key, "row >= 0")), "{context}");
                        }
                    }
                }
            }
            // Two texts are compared as they are, but both of them have to be JSON.
            for sql in ["SELECT count(*), sum(row) FROM a JOIN b ON KEY", "SELECT count(*), sum(row) FROM a ANTI JOIN b ON KEY"] {
                for key in ["s::JSON = id::VARCHAR::JSON", "id::VARCHAR::JSON = s::JSON"] {
                    let run = |key: &str| engine.query(&sql.replace("KEY", key)).map(|result| rows(&result));
                    match bad {
                        None => assert_eq!(run(key).unwrap(), run("k = id").unwrap(), "{sql} with {key}, {name}"),
                        Some(_) => assert!(matches!(run(key), Err(Error::Compiler(error)) if error.is_about_row()), "{sql} with {key}, {name}"),
                    }
                }
            }
        }
    }
}

/// The same text as the key for two tables, put together from a number that can't be calculated for one row. It's only made once for both of them, but still only has
/// to be there for rows that the query gets to.
#[test]
fn the_same_text_as_two_keys() {
    let names = |numbers: &[i64]| vec![("name", MemoryColumn::text(&numbers.iter().map(|number| Some(format!("key {number}"))).collect::<Vec<_>>())), ("id", MemoryColumn::int64(numbers))];
    let queries = [
        ("SELECT count(*), sum(row), sum(n.id), sum(o.id) FROM a JOIN n ON KEY = n.name JOIN o ON KEY = o.name WHERE MORE", true),
        ("SELECT count(*), sum(row), sum(n.id), sum(o.id) FROM a LEFT JOIN n ON n.name = KEY LEFT JOIN o ON KEY = o.name WHERE MORE", true),
        ("SELECT count(*), sum(row), sum(n.id) FROM a JOIN n ON KEY = n.name WHERE MORE AND KEY NOT IN (SELECT name FROM o)", true),
        ("SELECT count(*), sum(row), max(KEY), min(KEY || n.name) FROM a JOIN n ON KEY = n.name JOIN o ON KEY = o.name WHERE MORE", true),
        ("SELECT count(*), sum(row), sum(o.id) FROM n JOIN o ON n.name = o.name JOIN a ON KEY = n.name AND KEY = o.name WHERE MORE", true),
        // These can rule out the bad row before anybody needs its key.
        ("SELECT count(*), sum(row), sum(n.id), sum(o.id) FROM a JOIN n ON KEY = n.name JOIN o ON KEY = o.name JOIN c ON a.few = c.few WHERE MORE", false),
        ("SELECT count(*), sum(row), sum(n.id), sum(o.id) FROM a JOIN n ON KEY = n.name LEFT JOIN o ON KEY = o.name WHERE MORE AND a.few IN (SELECT few FROM c)", false),
        ("SELECT count(*), sum(row) FROM a JOIN n ON KEY = n.name JOIN o ON KEY = o.name JOIN empty ON a.few = empty.few WHERE MORE", false),
        // The conditions before it are about several tables, or about the same one.
        ("SELECT count(*), sum(row), sum(n.id), sum(o.id) FROM a JOIN c ON a.few = c.few JOIN n ON KEY = n.name JOIN o ON KEY = o.name WHERE MORE", false),
        ("SELECT count(*), sum(row), sum(n.id) FROM a JOIN c ON a.few = c.few AND MORE JOIN n ON KEY = n.name", false),
        ("SELECT count(*), sum(row), sum(n.id) FROM a JOIN c ON MORE JOIN n ON a.few = c.few AND KEY = n.name", false),
    ];
    for bad in [None, Some(0), Some(ROWS - 1)] {
        let mut tables = with_a_bad_row(bad);
        tables.extend([("n", names(&(0..70).collect::<Vec<_>>())), ("o", names(&(30..120).chain(500..550).collect::<Vec<_>>()))]);
        for (name, engine) in joining_with(&tables) {
            for (key, value) in [("'key ' || (x + 1)", "'key ' || (k + 1)"), ("concat('key ', x * 2, '')", "'key ' || (k * 2)"), ("'key ' || s::BIGINT", "'key ' || k")] {
                for (sql, is_alone) in queries {
                    let run = |key: &str, more: &str| engine.query(&sql.replace("KEY", &format!("({key})")).replace("MORE", more)).map(|result| cells(&result));
                    let context = format!("{sql} with {key}, {name}, and {bad:?} is bad");
                    match run(key, "row >= 0") {
                        Err(Error::Compiler(error)) if error.is_about_row() && bad.is_some() => {}
                        result => {
                            assert!(bad.is_none() || !is_alone, "{context} should fail");
                            assert_eq!(result.unwrap(), run(value, "a.few >= 0").unwrap(), "{context}");
                        }
                    }
                    for more in bad.iter().flat_map(|bad| [format!("row <> {bad}"), "a.few >= 0".into()]) {
                        assert_eq!(run(key, &more).unwrap_or_else(|error| panic!("{context} and {more}: {error}")), run(value, &more).unwrap(), "{context} and {more}");
                    }
                }
            }
        }
    }
}

/// Text that can fail is null where the conditions before it aren't true. If that made them a part of it, it couldn't be a key, and this would compare 40 billion pairs.
#[test]
fn a_text_as_the_key_after_another_one() {
    const MANY: i64 = 200_000;
    let numbers: Vec<i64> = (0..MANY).collect();
    let names = MemoryColumn::text(&numbers.iter().map(|number| Some(format!("key {number}"))).collect::<Vec<_>>());
    let mut engine = make_engine(Options::default());
    engine.add("a", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&numbers)), ("x".into(), MemoryColumn::int64(&numbers))]));
    engine.add("n", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&numbers))]));
    engine.add("o", MemoryTable::new(vec![("name".into(), names)]));
    let run = |from: &str| cells(&engine.query(&format!("SELECT count(*), sum(x) FROM (SELECT a.x FROM {from})")).unwrap());
    let expected = run(&format!("a WHERE x + 1 < {MANY}"));
    for from in [
        "a JOIN n ON a.k = n.k JOIN o ON 'key ' || (a.x + 1) = o.name",
        "a JOIN n ON a.k = n.k AND a.x >= 0 JOIN o ON concat('key ', a.x + 1) = o.name",
        "a, n, o WHERE a.k = n.k AND 'key ' || (a.x + 1) = o.name",
        "a, n, o WHERE a.k = n.k AND o.name = 'key ' || (n.k + 1)",
    ] {
        assert_eq!(run(from), expected, "{from}");
    }
}

/// Texts that are cut out of the same one have the same address, and only their length is different. That's the case with a dictionary. They are copied when the rows are
/// stored, but each text only once.
#[test]
fn texts_with_the_same_start() {
    let directory = Directory::new("same-start-test");
    let path = |name: &str| directory.0.join(format!("{name}.parquet")).display().to_string();
    let setup = format!(
        "CREATE TABLE few AS SELECT i AS k, i % 7 AS v, 'a text that is much longer than all of these ' || (i % 3) AS t FROM range(500) AS r(i);\n\
         CREATE TABLE many AS SELECT i % 600 AS k FROM range(5000) AS r(i);\n\
         COPY few TO '{}';\nCOPY many TO '{}';\n",
        path("few"),
        path("many")
    );
    let cut = "SELECT k, CASE WHEN v % 2 = 0 THEN substring(t, 1, 20) ELSE substring(t, 1, 30) END AS s FROM few";
    let queries = [
        format!("SELECT k, s FROM many JOIN ({cut} UNION ALL SELECT k + 500, 'another text' FROM few) AS few USING (k)"),
        format!("SELECT s, count(*) FROM many LEFT JOIN ({cut} UNION ALL SELECT k, t FROM few WHERE v = 3) AS few USING (k) GROUP BY s"),
    ];
    let expected = expected(&setup, &queries);
    for (name, mut engine) in joining_engines(1) {
        for table in ["few", "many"] {
            engine.add(table, engine.open(&[path(table)]).unwrap());
        }
        for (sql, expected) in queries.iter().zip(&expected) {
            check(&format!("{sql} -- {name}"), engine.query(sql), expected);
        }
    }
}

/// If one table fails and another one has no rows, the one that comes first in the usual order decides, also if both are read at the same time.
#[test]
fn a_table_that_fails_next_to_an_empty_one() {
    let numbers = |rows: i32| MemoryColumn::int32(&(0..rows).collect::<Vec<_>>());
    let texts = |rows: i32, bad: i32| MemoryColumn::text(&(0..rows).map(|i| Some(if i == bad { "bad".into() } else { i.to_string() })).collect::<Vec<Option<String>>>());
    // The smaller one of `few` and `many` is the first one.
    for (few, many, fails) in [(10, 20_000, true), (20_000, 10, false)] {
        for at_once in [AtOnce::Never, AtOnce::Small, AtOnce::Always] {
            let mut engine = make_engine(Options { threads: 3, joins: JoinOptions { at_once, ..Default::default() }, ..Default::default() });
            engine.add("large", MemoryTable::new(vec![("x".into(), numbers(200_000)), ("y".into(), numbers(200_000))]));
            engine.add("fails", MemoryTable::new(vec![("s".into(), texts(few, few - 1))]));
            engine.add("empty", MemoryTable::new(vec![("id".into(), numbers(many)), ("z".into(), numbers(many))]));
            for _ in 0..20 {
                let result = engine.query("SELECT count(*) FROM large, fails, empty WHERE large.x = CAST(fails.s AS INTEGER) AND large.y = empty.id AND empty.z < 0");
                assert_eq!(result.is_err(), fails, "{few} {many} {at_once:?}");
            }
        }
    }
}

/// Keys that aren't needed for all rows, and numbers that only have to be changed to compare them.
#[test]
fn keys_that_never_fail() {
    for bad in [0, ROWS - 1] {
        let mut tables = with_a_bad_row(Some(bad));
        let numbers = |by: i64| (0..70).map(|i| Some(i * by)).collect::<Vec<_>>();
        // With 32 bits, this would be too large for some calculations.
        let small: Vec<Option<i64>> = (0..ROWS).map(|row| Some(if row == bad { i32::MAX as i64 } else { row % 90 })).collect();
        tables[0].1.push(("i", MemoryColumn::nullable(Type::Int32, &small)));
        let columns = [("id", Type::Int64, 1), ("amount", Type::Decimal { digits: 9, scale: 2 }, 100)];
        tables.push(("e", columns.map(|(name, ty, by)| (name, MemoryColumn::nullable(ty, &numbers(by)))).into()));
        for (name, engine) in joining_with(&tables) {
            for (condition, same) in [
                ("CASE WHEN a.few >= 0 THEN s::BIGINT = id ELSE false END", "k = id"), ("CASE WHEN a.few = -1 THEN NULL ELSE s = id::VARCHAR END", "k = id"), ("CASE WHEN a.few >= 0 THEN s::BIGINT END = id", "k = id"),
                ("TRY_CAST(s AS BIGINT) = id", "k = id"), ("x = amount", "k = amount"), ("x = id AND x + 1 > 5", "k = id AND k > 4"), ("i + 1 = id", "k + 1 = id"), ("i * 3 - 2 = id", "k * 3 - 2 = id"),
            ] {
                for sql in ["SELECT count(*), sum(row) FROM a JOIN e ON CONDITION", "SELECT count(*), sum(row), sum(id) FROM a LEFT JOIN e ON CONDITION", "SELECT count(*), sum(row) FROM a ANTI JOIN e ON CONDITION", "SELECT count(*) FROM e SEMI JOIN a ON CONDITION"] {
                    let run = |condition: &str| engine.query(&sql.replace("CONDITION", condition)).map(|result| rows(&result));
                    assert_eq!(run(condition).unwrap_or_else(|error| panic!("{sql} with {condition}, {name}: {error}")), run(same).unwrap(), "{sql} with {condition}, {name}");
                }
            }
            // The subquery rules out the bad row, but only once it's grouped. So it can't be filtered by the other table before that.
            let run = |column: &str, key: &str| {
                let sql = format!("SELECT count(*), sum(n) FROM (SELECT {column} AS v, count(*) AS n FROM a GROUP BY {column} HAVING count(*) > 5) AS q JOIN e ON {key} = id AND id = 7");
                rows(&engine.query(&sql).unwrap_or_else(|error| panic!("{sql} with {name}: {error}")))
            };
            assert_eq!(run("s", "v::BIGINT"), run("k", "v"), "{name}");
        }
    }
}

/// Many rows whose key can't be calculated, which only another table rules out. Text is only read for some of the rows of a batch, and then
/// again for fewer.
#[test]
fn keys_that_fail_in_files() {
    let directory = Directory::new("keys-that-fail");
    let path = directory.0.join("a.parquet");
    let path = path.display();
    duckdb(&format!(
        "COPY (SELECT i AS row, CASE WHEN hash(i, 1) % 10 = 0 THEN NULL WHEN hash(i, 2) % 50 = 0 THEN 'bad' ELSE (hash(i, 3) % 300)::VARCHAR END AS s, (hash(i, 2) % 50)::BIGINT AS kind, (hash(i, 4) % 100)::BIGINT AS y, (hash(i, 5) % 7)::BIGINT AS z
            FROM range(200000) t(i)) TO '{path}' (ROW_GROUP_SIZE 30000);\n"
    ));
    let numbers = |values: std::ops::Range<i64>| MemoryColumn::int64(&values.collect::<Vec<_>>());
    let tables = [("b", vec![("id", numbers(0..90))]), ("kinds", vec![("kind", numbers(1..50))]), ("few", vec![("y", numbers(0..5))]), ("thirds", vec![("z", numbers(0..3))])];
    for (name, mut engine) in joining_engines(3) {
        for (name, columns) in &tables {
            engine.add(*name, MemoryTable::new(columns.iter().map(|(name, column)| (name.to_string(), column.clone())).collect()));
        }
        for sql in [
            "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id JOIN kinds ON a.kind = kinds.kind", "SELECT count(*), sum(row), sum(id) FROM a JOIN b ON KEY = id JOIN kinds ON a.kind = kinds.kind JOIN few ON a.y = few.y",
            "SELECT count(*), sum(row) FROM a JOIN thirds ON a.z = thirds.z JOIN b ON KEY = id JOIN kinds ON a.kind = kinds.kind", "SELECT count(*), sum(row), sum(length(s)) FROM a JOIN b ON KEY = id JOIN kinds ON a.kind = kinds.kind JOIN few ON a.y = few.y WHERE a.row % 3 = 1",
            "SELECT count(*), sum(row) FROM a JOIN b ON KEY = b.id JOIN b AS c ON KEY + 1 = c.id JOIN kinds ON a.kind = kinds.kind JOIN few ON a.y = few.y", "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id WHERE a.kind > 0", "SELECT count(*), sum(row) FROM a JOIN b ON KEY = id JOIN few ON a.y = few.y WHERE s <> 'bad'",
        ] {
            let run = |key: &str| engine.query(&sql.replace("a JOIN", &format!("'{path}' a JOIN")).replace("KEY", key)).map(|result| rows(&result));
            let expected = run("TRY_CAST(s AS BIGINT)").unwrap();
            match run("s::BIGINT") {
                // Another order looks it up in fewer tables at first.
                Err(Error::Compiler(error)) if error.is_about_row() && sql.contains("kinds") && !["default", "table 0 comes last"].contains(&&name[..]) => {}
                result => assert_eq!(result.unwrap_or_else(|error| panic!("{sql} with {name}: {error}")), expected, "{sql} with {name}"),
            }
        }
    }
}

/// Conditions of a single table only fail for rows that have a match everywhere, although they usually run first.
#[test]
fn conditions_that_fail() {
    for bad in [None, Some(0), Some(ROWS - 1)] {
        for (name, engine) in joining_with(&with_a_bad_row(bad)) {
            // With only one column, such as in `x + 1 > 10`, nothing is calculated, so that can't fail.
            for (condition, value) in [
                ("s::BIGINT >= 10", "k >= 10"), ("x * (a.few + 3) > 30", "k * (a.few + 3) > 30"), ("NOT x * (a.few + 3) < 60 OR row = 5", "NOT k * (a.few + 3) < 60 OR row = 5"),
                ("x // (a.few + 1) > 2", "k // (a.few + 1) > 2"), ("s::BIGINT + x + 1 > 50", "k + k + 1 > 50"),
            ] {
                for sql in [
                    "SELECT count(*), sum(row) FROM a JOIN OTHER o ON a.few = o.few WHERE CONDITION", "SELECT count(*), sum(row) FROM OTHER o LEFT JOIN a ON a.few = o.few AND CONDITION",
                    "SELECT count(*), sum(row) FROM a SEMI JOIN OTHER o ON a.few = o.few WHERE CONDITION", "SELECT count(*) FROM a WHERE CONDITION AND a.few IN (SELECT few FROM OTHER)",
                    "SELECT count(*), sum(row) FROM a JOIN OTHER o ON a.few = o.few JOIN b ON row % 90 = id WHERE CONDITION", "SELECT count(*), sum(row) FROM a JOIN OTHER o USING (few) JOIN c USING (few) WHERE CONDITION",
                    "SELECT row FROM a JOIN OTHER o ON a.few = o.few WHERE CONDITION ORDER BY row LIMIT 10",
                    // There's a subquery that fails for a value that no row has if the other table doesn't.
                    "SELECT count(*) FROM a JOIN OTHER o ON a.few = o.few WHERE CONDITION AND a.few <> 1 AND a.row >= (SELECT max(1 // z) FROM d WHERE d.few = a.few)",
                ] {
                    for (other, has_match) in [("c", false), ("empty", false), ("bad_too", true)] {
                        let run = |condition: &str| engine.query(&sql.replace("OTHER", other).replace("CONDITION", &format!("({condition})"))).map(|result| rows(&result));
                        let context = || format!("{sql} with {condition} and {other}, {name}, and {bad:?} is bad");
                        // The last join rules it out in one of them. The rows before a subquery can be stored first, so then it's either.
                        let (is_ruled_out, has_subquery) = (sql.contains("JOIN c"), sql.contains("FROM d"));
                        match run(condition) {
                            Ok(result) => {
                                assert!(bad.is_none() || !has_match || is_ruled_out || has_subquery, "{} should fail", context());
                                assert_eq!(result, run(value).unwrap(), "{}", context());
                            }
                            Err(Error::Compiler(error)) if error.is_about_row() => assert!(bad.is_some() && has_match && !is_ruled_out, "{}: {error}", context()),
                            Err(error) => panic!("{}: {error}", context()),
                        }
                    }
                }
            }
        }
    }
}

/// Conditions about just one side that fail. They become a part of the key, and still only matter if the row has a match otherwise.
#[test]
fn conditions_about_one_side_that_fail() {
    for bad in [None, Some(0), Some(ROWS - 1)] {
        for (name, engine) in joining_with(&with_a_bad_row(bad)) {
            for (condition, value) in [
                ("x * x - 5 > 30", "k * k - 5 > 30"), ("s::BIGINT >= 10 AND row % 3 > 0", "k >= 10 AND row % 3 > 0"),
                // We can't tell for which rows the first part fails.
                ("x * (a.few + 3) > 30 AND s::BIGINT > 50", "k * (a.few + 3) > 30 AND k > 50"),
            ] {
                for sql in [
                    "SELECT count(*), sum(row), sum(o.few) FROM a LEFT JOIN OTHER o ON ON_KEY AND CONDITION", "SELECT count(*), sum(row), sum(o.few) FROM OTHER o RIGHT JOIN a ON ON_KEY AND CONDITION",
                    "SELECT count(*), sum(row), sum(o.few) FROM a FULL JOIN OTHER o ON ON_KEY AND CONDITION", "SELECT count(*), sum(row), sum(o.few) FROM OTHER o FULL JOIN a ON ON_KEY AND CONDITION",
                    "SELECT count(*), sum(row) FROM a ANTI JOIN OTHER o ON ON_KEY AND CONDITION", "SELECT count(*), sum(row) FROM a SEMI JOIN OTHER o ON ON_KEY AND CONDITION",
                    "SELECT count(*), sum(row) FROM a WHERE row = 77 OR EXISTS (SELECT * FROM OTHER o WHERE ON_KEY AND CONDITION)",
                ] {
                    // The last one has no equality, so everything is a match.
                    for (key, is_equality) in [("a.few = o.few", true), ("nullif(a.few, 3) IS NOT DISTINCT FROM nullif(o.few, 0)", true), ("o.few < 100", false)] {
                        for (other, has_bad) in [("c", false), ("empty", false), ("bad_too", true)] {
                            let run = |condition: &str| engine.query(&sql.replace("OTHER", other).replace("ON_KEY", key).replace("CONDITION", condition)).map(|result| rows(&result));
                            let context = || format!("{sql} with {key}, {condition} and {other}, {name}, and {bad:?} is bad");
                            let fails = bad.is_some() && if is_equality { has_bad } else { other != "empty" };
                            // Another part of the condition can rule out the row before that.
                            let can_be_fine = condition.contains("row %") && bad == Some(0);
                            match run(condition) {
                                Ok(result) => {
                                    assert!(!fails || can_be_fine, "{} should fail", context());
                                    assert_eq!(result, run(value).unwrap(), "{}", context());
                                }
                                Err(Error::Compiler(error)) if error.is_about_row() => assert!(fails, "{}: {error}", context()),
                                Err(error) => panic!("{}: {error}", context()),
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Both at once: a condition rules out a row whose key can't be calculated, and fails for another row, which has no match.
#[test]
fn keys_and_conditions_that_fail() {
    for (first, second) in [(0, ROWS - 1), (ROWS - 1, 0), (10, 20)] {
        // Whether the key fails for the second one as well. Then nobody knows whether it has a match.
        for fails in [false, true] {
            let mut tables = with_a_bad_row(None);
            let text = |row: i64| if row == first { "bad".into() } else if row == second { if fails { "bad too".into() } else { "7777".into() } } else { (row % 90).to_string() };
            let texts: Vec<String> = (0..ROWS).map(text).collect();
            let others: Vec<String> = (0..ROWS).map(|row| if row == first { "0".into() } else if row == second { "bad".into() } else { (row % 90).to_string() }).collect();
            tables[0].1[1] = ("s", MemoryColumn::text(&texts.iter().map(Some).collect::<Vec<_>>()));
            tables[0].1.push(("t", MemoryColumn::text(&others.iter().map(Some).collect::<Vec<_>>())));
            for (name, engine) in joining_with(&tables) {
                for (sql, same) in [
                    ("SELECT count(*), sum(row) FROM a JOIN b ON s::BIGINT = id WHERE t::BIGINT > 4", "SELECT count(*), sum(row) FROM a JOIN b ON k = id WHERE k > 4 AND row <> BAD"),
                    ("SELECT count(*) FROM a SEMI JOIN b ON s::BIGINT = id WHERE t::BIGINT > 4", "SELECT count(*) FROM a SEMI JOIN b ON k = id WHERE k > 4 AND row <> BAD"),
                    ("SELECT count(*), sum(row) FROM b LEFT JOIN a ON s::BIGINT = id AND t::BIGINT > 4", "SELECT count(*), sum(row) FROM b LEFT JOIN a ON k = id AND k > 4 AND row <> BAD"),
                ] {
                    let result = engine.query(sql).map(|result| rows(&result));
                    match result {
                        Err(Error::Compiler(error)) if error.is_about_row() => assert!(fails, "{sql} with {name}, {first} and {second}: {error}"),
                        other => {
                            assert!(!fails, "{sql} with {name}, {first} and {second} should fail");
                            // The first one has a small `k` as well, or it's ruled out like this.
                            let same = same.replace("row <> BAD", &format!("row <> {first} AND row <> {second}"));
                            assert_eq!(other.unwrap(), rows(&engine.query(&same).unwrap()), "{sql} with {name}, {first} and {second}");
                        }
                    }
                }
            }
        }
    }
}

/// Text that a `CASE` picks can also be a key.
#[test]
fn keys_with_a_case() {
    let column = |values: &[Option<&str>]| MemoryColumn::text(values);
    let tables = [
        ("a", vec![("i", MemoryColumn::int64(&[1, 2, 3, 4])), ("s", column(&[Some("x"), Some("a string that's longer"), None, Some("1")]))]),
        ("b", vec![("i", MemoryColumn::int64(&[10, 20, 30, 40])), ("s", column(&[None, Some("1"), Some("a string that's longer"), Some("y")]))]),
    ];
    for sql in ["SELECT a.i, b.i FROM a JOIN b ON a.s = coalesce(b.s, 'x')", "SELECT a.i, c.i FROM a JOIN (SELECT i, coalesce(s, 'x') AS s FROM b) AS c USING (s)"] {
        let numbers = |a, b| vec![Some(a), Some(b)];
        assert_eq!(run(&tables, sql).unwrap(), [numbers(1, 10), numbers(2, 30), numbers(4, 20)], "{sql}");
    }
}

#[test]
fn unsupported_joins() {
    let tables = [("a", vec![("i", MemoryColumn::int64(&[1])), ("s", MemoryColumn::text(&[Some("1")]))]), ("b", vec![("i", MemoryColumn::int64(&[1])), ("x", MemoryColumn::int64(&[1]))])];
    for (sql, expected) in [
        ("SELECT a.i FROM a JOIN b ON a.s = b.i", "comparing VARCHAR with BIGINT"),
        ("SELECT a.i FROM a LEFT JOIN b", "LEFT JOIN b"),
        ("SELECT a.i FROM a NATURAL JOIN (SELECT x FROM b)", "`NATURAL JOIN` of tables without a column that has the same name in both"),
    ] {
        assert_eq!(run(&tables, sql).unwrap_err(), format!("not supported: {expected}"), "{sql}");
    }
}

#[test]
fn stored_tables_need_memory() {
    const ROWS: usize = 300_000;
    let numbers: Vec<i64> = (0..ROWS as i64).collect();
    let far: Vec<i64> = numbers.iter().map(|i| i << 30).collect();
    let texts: Vec<Option<String>> = numbers.iter().map(|i| Some(format!("{i:050}"))).collect();
    let run = |megabytes: usize, sql: &str| {
        let mut engine = make_engine(Options { threads: 3, query_memory: megabytes << 20, ..Default::default() });
        for name in ["a", "b"] {
            let columns = [("k", MemoryColumn::int64(&numbers)), ("far", MemoryColumn::int64(&far)), ("s", MemoryColumn::text(&texts))];
            engine.add(name, MemoryTable::new(columns.map(|(name, column)| (name.to_string(), column)).into()));
        }
        engine.query(sql).map(|result| rows(&result)).map_err(|error| error.to_string())
    };
    // If all numbers from the first to the last one exist, the finished table takes nearly nothing, but the rows that it's made of do.
    // The hash table for numbers that are far apart needs 8 MB on its own.
    for (sql, too_little) in [
        ("SELECT count(*) FROM a JOIN b USING (k)", 2),
        ("SELECT count(*) FROM a JOIN b USING (far)", 7),
        ("SELECT count(*) FROM a JOIN b USING (s)", 20),
        ("SELECT count(*) FROM a JOIN b USING (k) WHERE a.s = b.s", 20),
    ] {
        assert_eq!(run(200, sql).unwrap(), [[Some(ROWS as i128)]], "{sql}");
        assert_eq!(run(too_little, sql).unwrap_err(), format!("the query needs more than the limit of {too_little} MB of memory"), "{sql}");
    }
    // Only a few rows are stored.
    assert_eq!(run(5, "SELECT count(*) FROM a JOIN b USING (s) WHERE a.k < 100 AND b.k < 1000").unwrap(), [[Some(100)]]);
}

// ---- Real data ----

fn data() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().unwrap()
}

/// Runs queries with every table as the last one, or only in the usual order. A random one can leave out keys, and then have billions of
/// rows.
pub fn compare_real(queries: &[(String, String)], in_all_orders: bool) {
    let sql: Vec<String> = queries.iter().map(|(_, sql)| sql.clone()).collect();
    let expected = expected("", &sql);
    let engines: Vec<(String, Engine)> = joining_engines(1).into_iter().filter(|(name, _)| name == "default" || in_all_orders && name.starts_with("table")).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                while let i = next.fetch_add(1, Relaxed)
                    && i < queries.len()
                {
                    for (order, engine) in &engines {
                        check(&format!("{} -- {order}", queries[i].0), engine.query(&queries[i].1), &expected[i]);
                    }
                }
            });
        }
    });
}

/// A query of TPC-H with its name. The benchmark uses the same files.
pub fn tpch_query(number: usize) -> (String, String) {
    let folder = data().join("tpch/tables");
    let mut sql = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("../cli/benches/tpch/q{number:02}.sql"))).unwrap();
    for table in ["customer", "lineitem", "nation", "orders", "part", "partsupp", "region", "supplier"] {
        sql = sql.replace(&format!("{{{table}}}"), &format!("'{}/{table}.parquet'", folder.display()));
    }
    (format!("Q{number}"), sql)
}

#[test]
fn tpch_joins() {
    compare_real(&[3, 5, 7, 8, 9, 10, 12, 14, 19].map(tpch_query), true);
}

/// Queries of TPC-H that need other kinds of joins, written by hand.
#[test]
fn tpch_joins_of_other_kinds() {
    let query = |(name, sql): &(&str, &str)| {
        let tables = ["customer", "lineitem", "nation", "orders", "partsupp", "part", "supplier"];
        let path = |table: &str| format!("'{}'", data().join(format!("tpch/tables/{table}.parquet")).display());
        (name.to_string(), tables.iter().fold(sql.to_string(), |sql, table| sql.replace(&format!("{{{table}}}"), &path(table))))
    };
    let queries = [
        ("Q4", "SELECT o_orderpriority, count(*) FROM {orders} AS orders SEMI JOIN {lineitem} AS lineitem ON l_orderkey = o_orderkey AND l_commitdate < l_receiptdate
            WHERE o_orderdate >= DATE '1993-07-01' AND o_orderdate < DATE '1993-10-01' GROUP BY o_orderpriority"),
        ("Q13", "SELECT c_custkey, count(o_orderkey) FROM {customer} AS customer LEFT JOIN {orders} AS orders ON c_custkey = o_custkey AND o_comment NOT LIKE '%special%requests%' GROUP BY c_custkey"),
        ("Q16", "SELECT p_brand, p_type, p_size, count(DISTINCT ps_suppkey) FROM {partsupp} AS partsupp JOIN {part} AS part ON p_partkey = ps_partkey
            ANTI JOIN {supplier} AS supplier ON ps_suppkey = s_suppkey AND s_comment LIKE '%Customer%Complaints%'
            WHERE p_brand <> 'Brand#45' AND p_type NOT LIKE 'MEDIUM POLISHED%' AND p_size IN (49, 14, 23, 45, 19, 3, 36, 9) GROUP BY p_brand, p_type, p_size"),
        ("Q21", "SELECT s_name, count(*) FROM {supplier} AS supplier JOIN {lineitem} AS l1 ON s_suppkey = l1.l_suppkey JOIN {orders} AS orders ON o_orderkey = l1.l_orderkey
            JOIN {nation} AS nation ON s_nationkey = n_nationkey
            SEMI JOIN {lineitem} AS l2 ON l2.l_orderkey = l1.l_orderkey AND l2.l_suppkey <> l1.l_suppkey
            ANTI JOIN {lineitem} AS l3 ON l3.l_orderkey = l1.l_orderkey AND l3.l_suppkey <> l1.l_suppkey AND l3.l_receiptdate > l3.l_commitdate
            WHERE o_orderstatus = 'F' AND l1.l_receiptdate > l1.l_commitdate AND n_name = 'SAUDI ARABIA' GROUP BY s_name"),
        ("Q22", "SELECT substring(c_phone, 1, 2), count(*), sum(c_acctbal) FROM {customer} AS customer ANTI JOIN {orders} AS orders ON o_custkey = c_custkey
            WHERE substring(c_phone, 1, 2) IN ('13', '31', '23', '29', '30', '18', '17') AND c_acctbal > 5004.27 GROUP BY substring(c_phone, 1, 2)"),
        ("full", "SELECT count(*), count(c_custkey), count(o_orderkey), sum(o_totalprice) FROM {customer} AS customer FULL JOIN {orders} AS orders ON c_custkey = o_custkey AND o_orderpriority = '1-URGENT'"),
    ];
    compare_real(&queries.each_ref().map(query), true);
}

/// Up to 17 tables, with columns that depend on each other.
#[test]
fn join_order_benchmark() {
    let folder = data().join("job");
    let query = |name: &str| {
        let sql = std::fs::read_to_string(folder.join(format!("queries/{name}.sql"))).unwrap();
        // This name is reserved in DuckDB.
        let sql = sql.replace("AS at,", "AS akat,").replace("AS at\n", "AS akat\n").replace(" at.", " akat.").replace("(at.", "(akat.");
        // Each table comes as `name AS alias`.
        let mut words: Vec<String> = sql.trim().trim_end_matches(';').split(' ').map(String::from).collect();
        for i in 1..words.len() {
            let table = words[i - 1].rsplit('\n').next().unwrap();
            let file = folder.join(format!("{table}.parquet"));
            if words[i] == "AS" && !table.is_empty() && file.exists() {
                let before = words[i - 1].len() - table.len();
                words[i - 1] = format!("{}'{}'", &words[i - 1][..before], file.display());
            }
        }
        (name.to_string(), words.join(" "))
    };
    compare_real(&["1a", "1d", "4c"].map(query), true);
    compare_real(&["2b", "3c", "6d", "8c", "11a", "12c", "13d", "15d", "18a", "21c", "22d", "24a", "27c", "28c", "29a", "30c", "32b", "33c"].map(query), false);
}

/// Keys with two or three parts, where the id would be enough to find the row, or nearly.
#[test]
fn keys_with_a_part_that_decides() {
    let directory = Directory::new("parts-of-keys");
    let path = |name: &str| directory.0.join(format!("{name}.parquet")).display().to_string();
    let of_id = |id: &str| {
        let float = format!("CASE {id} % 6 WHEN 0 THEN '-0'::DOUBLE WHEN 1 THEN 'nan'::DOUBLE WHEN 2 THEN NULL WHEN 3 THEN 0 ELSE {id} / 4 END");
        let name = format!("CASE {id} % 9 WHEN 0 THEN NULL WHEN 1 THEN '' WHEN 2 THEN 'a name that is longer, ' || {id} ELSE 'n' || {id} % 50 END");
        format!("{id}::INTEGER AS id, (hash({id}) % 40)::INTEGER AS tenant, {name} AS name, {float} AS f")
    };
    let sessions = format!("SELECT {}, range::INTEGER AS y FROM range(6000)", of_id("(range * 7 % 6000 - 1000)"));
    // For some events, one of the other parts is a different one. For others, there's no such id.
    let other = |column: &str, number: u32, otherwise: &str| format!("CASE WHEN i % 8 = {number} THEN {otherwise} ELSE {column} END AS {column}");
    let events = format!(
        "SELECT id, {}, {}, {}, i::INTEGER AS x FROM (SELECT {}, range AS i FROM range(40000))",
        other("tenant", 1, "tenant + 1"), other("name", 2, "'n' || i % 50"), other("f", 3, "0"), of_id("((hash(range, 3) % 7000)::BIGINT - 1500)"),
    );
    let tables = [
        ("events", events),
        ("unique", sessions.clone()),
        // The same keys several times, with rows of their own.
        ("repeated", format!("SELECT * REPLACE ((y + 10000 * n)::INTEGER AS y) FROM ({sessions}), range(3) t(n)")),
        // An id that has something else in another part, right at the start or only in the last row.
        ("early", format!("SELECT id + 5000 AS id, tenant + 1 AS tenant, name, f, 1 AS y FROM ({sessions} LIMIT 1) UNION ALL FROM ({sessions})")),
        ("late", format!("FROM ({sessions}) UNION ALL SELECT id, tenant + 1, 'n7', 0, 1 FROM ({sessions}) WHERE id = 77")),
        ("none", format!("FROM ({sessions}) WHERE id > 10000")),
    ];
    let setup: String = tables.iter().map(|(name, select)| format!("CREATE TABLE \"{name}\" AS {select};\nCOPY \"{name}\" TO '{}' (ROW_GROUP_SIZE 4096);\n", path(name))).collect();
    let mut queries = vec![];
    for (name, _) in &tables[1..] {
        for on in ["e.id = s.id AND e.tenant = s.tenant", "e.tenant = s.tenant AND e.id = s.id", "e.id = s.id AND e.name = s.name", "e.f = s.f AND e.id = s.id", "e.name = s.name AND e.id = s.id AND e.f = s.f AND e.tenant = s.tenant"] {
            queries.push(format!("SELECT count(*), sum(x), sum(y) FROM events AS e JOIN \"{name}\" AS s ON {on}"));
            queries.push(format!("SELECT count(*), sum(x), sum(y), count(y) FROM events AS e LEFT JOIN \"{name}\" AS s ON {on}"));
            queries.push(format!("SELECT count(*), sum(x), sum(y), count(x) FROM events AS e FULL JOIN \"{name}\" AS s ON {on}"));
            queries.push(format!("SELECT count(*), sum(x) FROM events AS e WHERE NOT EXISTS (SELECT 1 FROM \"{name}\" AS s WHERE {on})"));
        }
        // Null is the same as null here.
        queries.push(format!("SELECT count(*), sum(id) FROM (SELECT id, name, f FROM events INTERSECT SELECT id, name, f FROM \"{name}\")"));
    }
    let expected = expected(&setup, &queries);
    let kinds = [(Tables::Adaptive, None, 1), (Tables::Adaptive, None, 3), (Tables::Bitmaps, Some(4), 3), (Tables::Adaptive, Some(9), 2), (Tables::Hashes, None, 3)];
    for (kind, rule, threads) in kinds {
        let joins = JoinOptions { tables: kind, ..Default::default() };
        let joins = if let Some(seed) = rule { JoinOptions { rule: random_rule(seed), ..joins } } else { joins };
        let mut engine = make_engine(Options { threads, joins, ..Default::default() });
        tables.iter().for_each(|(name, _)| engine.add(*name, engine.open(&[path(name)]).unwrap()));
        for (query, expected) in queries.iter().zip(&expected) {
            check(&format!("{query} -- {kind:?}, {rule:?}, {threads}"), engine.query(query), expected);
        }
    }
}
