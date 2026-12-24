//! Queries over several tables, compared with DuckDB. The tables are read in all kinds of orders, which mustn't make a difference.

use crate::{common::*, memory::table};
use compiler::DAY;
use runtime::{Engine, Filtering, Finished, JoinOptions, JoinRule, Joins, Options, Stage, Type};
use std::{
    collections::BTreeSet,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

// ---- Orders ----

fn with_last(last: usize) -> JoinRule {
    Arc::new(move |joins, finished| joins.smallest_first(finished, Some(last % joins.tables.len())))
}

/// Any stages that are possible, and other ones each time that it's asked.
fn random_rule(seed: u64) -> JoinRule {
    let random = Mutex::new(Random(seed));
    Arc::new(move |joins, finished| random_stages(joins, finished, &mut random.lock().unwrap()))
}

fn random_stages(joins: &Joins, finished: &[Finished], random: &mut Random) -> Vec<Stage> {
    let mut left: Vec<usize> = (0..joins.tables.len()).filter(|table| finished.iter().all(|finished| finished.stage.table != *table)).collect();
    let is_looked_up = |table: usize| finished.iter().any(|finished| finished.stage.lookups.contains(&table));
    let waiting = finished.iter().map(|finished| &finished.stage).filter(|stage| !is_looked_up(stage.table));
    let mut waiting: Vec<(usize, BTreeSet<usize>)> = waiting.map(|stage| (stage.table, stage.keys.clone())).collect();
    let mut stages = vec![];
    let shared = |a: usize, b: usize| &joins.keys_of(a) & &joins.keys_of(b);
    let are_connected = |tables: &[usize]| {
        let mut reached = vec![tables[0]];
        while let Some(next) = tables.iter().find(|table| !reached.contains(table) && reached.iter().any(|other| !shared(**table, *other).is_empty())) {
            reached.push(*next);
        }
        reached.len() == tables.len()
    };
    while left.len() > 1 {
        let table = *random.pick(&left);
        let others: Vec<usize> = left.iter().copied().filter(|other| *other != table).collect();
        if !are_connected(&others) {
            continue;
        }
        let parents: Vec<usize> = others.iter().copied().filter(|other| !shared(table, *other).is_empty()).collect();
        let all: Vec<usize> = shared(table, *random.pick(&parents)).into_iter().collect();
        // Leaves out some of the keys now and then, which have to be compared at the end.
        let first = *random.pick(&all);
        let keys: BTreeSet<usize> = all.iter().copied().filter(|key| *key == first || random.below(4) > 0).collect();
        let lookups = waiting.extract_if(.., |(_, keys)| {
            let has_others = others.iter().any(|other| keys.is_subset(&joins.keys_of(*other)));
            keys.is_subset(&joins.keys_of(table)) && (!has_others || random.below(2) == 0)
        });
        let lookups = lookups.map(|(table, _)| table).collect();
        stages.push(Stage { table, lookups, keys: keys.clone() });
        waiting.push((table, keys));
        left = others;
    }
    stages.push(Stage { table: left[0], lookups: waiting.into_iter().map(|(table, _)| table).collect(), keys: BTreeSet::new() });
    stages
}

/// Engines that go through the tables in different orders. Rare cases happen all the time in some of them.
fn joining_engines(seed: u64) -> Vec<(String, Engine)> {
    let default = JoinOptions::default();
    let mut options = vec![("default".to_string(), default.clone(), Filtering::Adaptive)];
    let filtering = [Filtering::AnyOrder, Filtering::First, Filtering::Together];
    options.extend((0..5).map(|last| (format!("table {last} comes last"), JoinOptions { rule: with_last(last), ..default.clone() }, filtering[last % 3])));
    options.extend((0..3).map(|i| (format!("random order {i}"), JoinOptions { rule: random_rule(seed + i), ..default.clone() }, filtering[i as usize])));
    // Few different slots, and hardly anything to tell keys apart by.
    options.push(("bad hashes".into(), JoinOptions { hash_mask: 0xc000_0000_0000_0003, ..default }, Filtering::AnyOrder));
    let engine = |joins, filtering| Engine::new(Options { threads: 3, joins, filtering, ..Default::default() });
    options.into_iter().map(|(name, joins, filtering)| (name, engine(joins, filtering))).collect()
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
    /// Columns that rows can be compared by, and those with integers.
    columns: Vec<String>,
    numbers: Vec<String>,
}

fn join_query(sizes: &[Size], random: &mut Random) -> JoinQuery {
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
    filters.extend(match random.below(8) {
        0 => Some(format!("{first}.v < {second}.v")),
        1 => Some(format!("({first}.i < 5 OR {second}.i > 7)")),
        2 => Some(format!("{first}.s <= {second}.t")),
        3 => Some(format!("{first}.l + {second}.l <> 7")),
        _ => None,
    });
    let mut from = String::new();
    let uses_on = random.below(2) == 0;
    for (i, table) in tables.iter().enumerate() {
        let table = format!("{} AS {}", NAMES[*table], names[i]);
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
    let of = |columns: &[&str]| names.iter().flat_map(|name| columns.iter().map(move |column| format!("{name}.{column}"))).collect();
    JoinQuery { from, columns: of(&["i", "l", "s", "t", "day", "time", "money", "n", "v"]), numbers: of(&["i", "l", "m", "n", "v"]) }
}

/// What to check: all rows in any order, rows in order, or that some rows are among all of them.
enum Asked {
    AnyOrder(String),
    Sorted(Box<RowQuery>),
    Some { sql: String, all: String, limit: usize, offset: usize },
}

fn ask(JoinQuery { from, columns, numbers }: &JoinQuery, random: &mut Random) -> Asked {
    let some = |from: &[String], random: &mut Random| (0..1 + random.below(4)).map(|_| random.pick(from).clone()).collect::<Vec<_>>();
    let mut aggregates = vec!["count(*)".to_string()];
    for _ in 0..random.below(4) {
        aggregates.push(match random.below(4) {
            0 => format!("{}({})", random.pick(&["min", "max"]), random.pick(columns)),
            1 => format!("count({})", random.pick(columns)),
            2 => format!("avg({})", random.pick(numbers)),
            _ => format!("sum({})", random.pick(numbers)),
        });
    }
    let aggregates = aggregates.join(", ");
    match random.below(6) {
        0 => Asked::AnyOrder(format!("SELECT {aggregates} FROM {from}")),
        1 | 2 => {
            let keys = some(columns, random).join(", ");
            let having = random.pick(&["", "", " HAVING count(*) > 1"]);
            Asked::AnyOrder(format!("SELECT {keys}, {aggregates} FROM {from} GROUP BY {keys}{having}"))
        }
        3 => Asked::AnyOrder(format!("SELECT {} FROM {from}", some(columns, random).join(", "))),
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
            let all = format!("SELECT {} FROM {from}", some(columns, random).join(", "));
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

    fn check(&self, name: &str, engine: &Engine, expected: &[Row]) {
        match self {
            Asked::AnyOrder(sql) => check(&format!("{sql} -- {name}"), engine.query(sql), expected),
            Asked::Sorted(query) => check_rows(name, query, engine.query(&query.sql), &Ok(expected.to_vec())),
            Asked::Some { sql, limit, offset, .. } => {
                let context = format!("{sql} -- {name}");
                let mut ours = cells(&engine.query(sql).unwrap_or_else(|error| panic!("{context}: {error}")));
                assert_eq!(ours.len(), expected.len().saturating_sub(*offset).min(*limit), "{context}: the number of rows");
                ours.sort();
                let mut all = expected.to_vec();
                all.sort();
                let mut possible = all.iter();
                assert!(ours.iter().all(|row| possible.any(|other| other == row)), "{context}: there's a row that doesn't exist");
            }
        }
    }
}

/// Runs queries on all engines, each of them on one of several threads.
fn check_all(engines: &[(String, Engine)], asked: &[Asked], expected: &[Vec<Row>]) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let i = next.fetch_add(1, Relaxed)
                    && i < asked.len()
                {
                    engines.iter().for_each(|(name, engine)| asked[i].check(name, engine, &expected[i]));
                }
            });
        }
    });
}

/// `JOIN_SEED` and `JOIN_SETS` are for longer hunts.
#[test]
fn random_joins() {
    let number = |name: &str, usual: u64| std::env::var(name).map_or(usual, |value| value.parse().unwrap());
    let (seed, sets) = (number("JOIN_SEED", 1), number("JOIN_SETS", 12));
    let (mut rows, mut empty) = (0, 0);
    for seed in seed..seed + sets {
        let mut random = Random(seed);
        let different = *random.pick(&[4, 40, 400, 4000]);
        let mut sizes: Vec<Size> = NAMES.iter().map(|_| Size::random(different, &mut random)).collect();
        if seed % 4 == 0 {
            sizes[random.below(NAMES.len())].rows = 0;
        }
        let tables: Vec<Vec<TestColumn>> = sizes.iter().map(|size| random_table(*size, &mut random)).collect();
        let directory = Directory::new(&format!("joins-test-{seed}"));
        let setup: String = NAMES.iter().zip(&tables).map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
        let asked: Vec<Asked> = (0..60).map(|_| {
            let query = join_query(&sizes, &mut random);
            ask(&query, &mut random)
        }).collect();
        // The others take too long.
        let counts = expected(&setup, &asked.iter().map(|asked| format!("SELECT count(*) FROM ({})", asked.all())).collect::<Vec<_>>());
        let is_small = |count: &[Row]| matches!(count[0][0], Some(Cell::Number(..=100_000)));
        let asked: Vec<Asked> = asked.into_iter().zip(&counts).filter(|(_, count)| is_small(count)).map(|(asked, _)| asked).collect();
        let results = results(&setup, &asked.iter().map(|asked| asked.all().clone()).collect::<Vec<_>>());
        let expected: Vec<Vec<Row>> = results.into_iter().zip(&asked).map(|(rows, asked)| rows.unwrap_or_else(|error| panic!("{}: {error}", asked.all()))).collect();
        rows += expected.iter().map(|rows| rows.len()).sum::<usize>();
        empty += expected.iter().filter(|rows| rows.is_empty()).count();
        let mut engines = joining_engines(seed);
        for (_, engine) in &mut engines {
            NAMES.iter().zip(&tables).for_each(|(name, columns)| engine.add(*name, table(columns)));
        }
        println!("seed {seed}: {} queries over {:?}", asked.len(), sizes.iter().map(|size| (size.rows, size.different)).collect::<Vec<_>>());
        check_all(&engines, &asked, &expected);
    }
    println!("{rows} rows, and {empty} queries without any");
}
