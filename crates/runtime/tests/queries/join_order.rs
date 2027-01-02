//! How the order of a join is chosen: what it's based on, and what comes out of it. How fast these orders are is up to the benchmark
//! for orders.

use crate::{common::*, memory::table, orders::with_last};
use runtime::{Engine, Estimates, Finished, JoinOptions, JoinRule, Joins, Left, LocalFile, MemoryColumn, MemoryTable, Options, Stage, Storage, Table, Type};
use std::{
    collections::BTreeSet,
    path::Path,
    sync::{Arc, Mutex},
};

/// The stages of a query.
type Order = Arc<Mutex<Vec<Stage>>>;

/// Remembers the last order that a rule has chosen.
fn remembered(rule: JoinRule) -> (JoinRule, Order) {
    let order = Order::default();
    let to = order.clone();
    let rule: JoinRule = Arc::new(move |joins, finished, estimates| {
        let next = rule(joins, finished, estimates);
        *to.lock().unwrap() = finished.iter().map(|finished| finished.stage.clone()).chain(next.clone()).collect();
        next
    });
    (rule, order)
}

fn engine_with(rule: JoinRule, sample_price: usize) -> Engine {
    make_engine(Options { threads: 3, joins: JoinOptions { rule, sample_price, ..Default::default() }, ..Default::default() })
}

/// An engine with the usual rule, and the orders that it chooses.
fn usual(sample_price: usize) -> (Engine, Order) {
    let (rule, order) = remembered(JoinOptions::default().rule);
    (engine_with(rule, sample_price), order)
}

// ---- Real data ----

/// Which tables of TPC-H are stored, in which order, and which one comes last. The numbers after them are the tables that filter them,
/// although others look them up.
#[test]
fn tpch() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let folder = manifest.join("../../local/data/tpch/tables").canonicalize().unwrap();
    let (engine, order) = usual(JoinOptions::default().sample_price);
    let orders: Vec<(usize, String)> = [3, 5, 7, 8, 9, 10, 12, 14, 19].map(|number| {
        let sql = std::fs::read_to_string(manifest.join(format!("../cli/benches/tpch/q{number:02}.sql"))).unwrap();
        let mut parts = sql.split('{');
        let mut query = parts.next().unwrap().to_string();
        let mut names = vec![];
        for part in parts {
            let (name, rest) = part.split_once('}').unwrap();
            names.push(name);
            query += &format!("'{}'{rest}", folder.join(format!("{name}.parquet")).display());
        }
        engine.query(&query).unwrap();
        let stages = order.lock().unwrap().clone();
        let stage = |stage: &Stage| {
            let filters: String = stage.filters.iter().map(|table| format!(" ~{}", names[*table])).collect();
            names[stage.table].to_string() + &filters
        };
        (number, stages.iter().map(stage).collect::<Vec<_>>().join(", "))
    }).into();
    let last = |number: usize| orders.iter().find(|order| order.0 == number).unwrap().1.rsplit(", ").next().unwrap().split(' ').next().unwrap();
    assert_eq!([3, 5, 7, 10, 19].map(last), ["lineitem"; 5], "{orders:#?}");
    // Here, a filter or a small table leaves less of it than of another one.
    assert_eq!([8, 9, 12].map(last), ["orders"; 3], "{orders:#?}");
    assert_eq!(last(14), "part");
    // In Q5, customers and suppliers only share a country. They aren't joined by that, but it still rules out most customers.
    assert_eq!(orders[1].1, "region, nation, supplier, customer ~nation, orders, lineitem");
}

// ---- Estimates ----

const ROWS: usize = 300_000;

/// A large table where some values are close together, some are far more common than others, and some depend on each other. And two
/// small ones, whose rows match those.
fn tables() -> [(&'static str, Vec<TestColumn>); 3] {
    let mut random = Random(7);
    let numbers: Vec<usize> = (0..ROWS).map(|_| random.below(1 << 30)).collect();
    let column = |name: &str, value: &dyn Fn(usize, usize) -> Option<i64>| {
        TestColumn::new(name, Type::Int64, numbers.iter().enumerate().map(|(row, number)| value(row, *number)).collect(), true)
    };
    let kinds: Vec<Option<i64>> = numbers.iter().map(|number| Some((number / 7 % 50) as i64)).collect();
    let kind = TestColumn { name: "kind".into(), ty: Type::Text, values: kinds, texts: (0..50).map(|i| format!("this is kind {i}")).collect(), nullable: false };
    let days = (0..ROWS).map(|row| Some(row as i64 / 1000)).collect();
    let day_text = TestColumn { name: "day_text".into(), ty: Type::Text, values: days, texts: (0..300).map(|i| format!("day {i}")).collect(), nullable: false };
    let large = vec![
        column("day", &|row, _| Some(row as i64 / 1000)),
        column("a", &|_, number| Some(number as i64 % 1000)),
        // One in ten is null, and half of the others are 7.
        column("b", &|_, number| (number % 10 > 0).then(|| if number % 20 < 10 { 7 } else { number as i64 / 20 % 1000 })),
        column("v", &|_, number| Some(number as i64 / 1000 % 100)),
        column("w", &|_, number| Some(number as i64 / 1000 % 100 / 10)),
        kind,
        day_text,
    ];
    let small = |name: &str| {
        let numbers = |divisor: i64| (0..1000).map(|i| Some(i / divisor)).collect();
        vec![TestColumn::new(name, Type::Int64, numbers(1), true), TestColumn::new("part", Type::Int64, numbers(100), true)]
    };
    [("large", large), ("small_a", small("a")), ("small_b", small("b"))]
}

/// What the estimates say about the large table before all others are finished, and after that.
type Said = Arc<Mutex<Vec<f64>>>;

fn asking() -> (JoinRule, Said) {
    let said: Said = Default::default();
    let to = said.clone();
    let rule = move |joins: &Joins, finished: &[Finished], estimates: &dyn Estimates| {
        let checked: Vec<usize> = finished.iter().map(|finished| finished.stage.table).collect();
        if checked.is_empty() || checked.len() + 1 == joins.tables.len() {
            to.lock().unwrap().push(estimates.about(&[Left { table: 0, checked }])[0]);
        }
        joins.smallest_first(finished, Some(0), estimates)
    };
    (Arc::new(rule), said)
}

#[test]
fn estimates_are_close() {
    let tables = tables();
    let directory = Directory::new("estimates-test");
    let path = |name: &str, ending: &str| directory.0.join(format!("{name}.{ending}")).display().to_string();
    let mut setup: String = tables.iter().map(|(name, columns)| create_named_table(name, columns, &directory.0)).collect();
    for (name, _) in &tables {
        setup += &format!("COPY {name} TO '{}' (ROW_GROUP_SIZE 20480);\n", path(name, "parquet"));
        setup += &format!("COPY {name} TO '{}';\nCOPY {name} TO '{}';\n", path(name, "csv"), path(name, "json"));
    }
    // The second one has its columns in another order.
    setup += &format!("COPY (FROM large WHERE day < 120) TO '{}';\n", path("large_1", "csv"));
    setup += &format!("COPY (SELECT kind, w, v, b, a, day_text, day FROM large WHERE day >= 120) TO '{}';\n", path("large_2", "csv"));
    let conditions = [
        ("large.v < 30", "small_a.part = 3"),
        ("large.v < 30 AND large.w < 3", "small_a.part < 5"),
        ("large.v = 5", "small_a.part < 9"),
        ("large.kind = 'this is kind 3'", "small_a.part = 3"),
        ("large.kind LIKE '%kind 1%' AND large.v > 10", "small_a.part > 3"),
        // All of these are close together.
        ("large.day BETWEEN 100 AND 119", "small_a.part < 5"),
        // The second column is only read where the first one is right.
        ("large.day BETWEEN 100 AND 139 AND large.day_text LIKE 'day 11_'", "small_a.part < 5"),
        // The same rows are left in both tables.
        ("large.a < 300", "small_a.part < 3 AND small_b.part = 0"),
        ("large.v < 50", "small_b.part = 0"),
        ("large.v < 50", "small_b.part = 5"),
    ];
    let from = "FROM large, small_a, small_b WHERE large.a = small_a.a AND large.b = small_b.b";
    let mut counts = vec![];
    for (of_large, of_small) in conditions {
        counts.push(format!("SELECT count(*) FROM large WHERE {of_large}"));
        counts.push(format!("SELECT count(*) {from} AND {of_large} AND {of_small}"));
    }
    let counts: Vec<f64> = results(&setup, &counts).into_iter().map(|rows| rows.unwrap()[0][0].as_ref().unwrap().number() as f64).collect();
    for ending in ["memory", "parquet", "csv", "json", "two of csv"] {
        let (rule, said) = asking();
        let mut engine = engine_with(rule, 0);
        for (name, columns) in &tables {
            let file = |path: String| Arc::new(LocalFile::open(path).unwrap()) as Arc<dyn Storage>;
            let csv = |files| open_lines(&engine, LineFormat::Csv { delimiter: None }, files).unwrap();
            let table: Table = match ending {
                "memory" => table(columns).into(),
                "parquet" => engine.open(&[path(name, ending)]).unwrap().into(),
                "json" => open_lines(&engine, LineFormat::Json, vec![file(path(name, ending))]).unwrap().into(),
                "two of csv" if *name == "large" => csv(vec![file(path("large_1", "csv")), file(path("large_2", "csv"))]).into(),
                _ => csv(vec![file(path(name, "csv"))]).into(),
            };
            engine.add(*name, table);
        }
        for ((of_large, of_small), counts) in conditions.iter().zip(counts.chunks(2)) {
            let mut before = vec![];
            for _ in 0..3 {
                engine.query(&format!("SELECT count(*), sum(v) {from} AND {of_large} AND {of_small}")).unwrap();
                let said = std::mem::take(&mut *said.lock().unwrap());
                for (said, count) in said.iter().zip(counts) {
                    // A few hundred rows more or less don't matter.
                    let ratio = (said + 1000.0) / (count + 1000.0);
                    assert!((0.6..1.7).contains(&ratio), "{said} instead of {count} rows in {ending}, for {of_large} and {of_small}");
                }
                // The same query always gets the same order.
                assert!(before.is_empty() || before == said, "{before:?}, and then {said:?}");
                before = said;
            }
        }
    }
}

/// Files with few or many row groups of any size, which also decides where the rows of a sample are.
#[test]
fn samples_of_all_kinds_of_files() {
    let directory = Directory::new("samples-test");
    let path = |rows: usize, group: usize| directory.0.join(format!("{rows}_{group}.parquet")).display().to_string();
    let mut files = vec![];
    for group in [2048, 4096, 6144, 10_240, 20_480, 61_440] {
        for groups in [1, 2, 3, 5, 6, 7, 9, 20] {
            // The last row group is smaller.
            files.push((group * groups - 700, group));
        }
    }
    let copy = |(rows, group): &(usize, usize)| {
        let select = format!("SELECT range::INTEGER i, (hash(range) % 100)::INTEGER v, CASE WHEN range % 3 > 0 THEN 'text ' || range % 1000 END s FROM range({rows})");
        // Both of them can be decompressed in steps.
        let codec = if rows / 1000 % 2 == 0 { "snappy" } else { "zstd" };
        format!("COPY ({select}) TO '{}' (ROW_GROUP_SIZE {group}, COMPRESSION {codec});\n", path(*rows, *group))
    };
    duckdb(&files.iter().map(copy).collect::<String>());
    let (rule, said) = asking();
    let mut engine = engine_with(rule, 0);
    engine.add("small", MemoryTable::new(vec![("k".into(), MemoryColumn::int32(&(0..100_000).map(|i| i * 2).collect::<Vec<_>>()))]));
    for (rows, group) in files {
        // Half of the rows have a match, two thirds of those have a string, and of these, about 40% pass.
        let sql = format!("SELECT count(*), max(s) FROM '{}' JOIN small ON i = k WHERE v < 40 AND s IS NOT NULL", path(rows, group));
        let counted = engine.query(&sql).unwrap().rows.iter().next().unwrap().next().unwrap().unwrap().to_string();
        let said = std::mem::take(&mut *said.lock().unwrap());
        let possible = rows.min(200_000) as f64;
        // Row groups with only larger numbers than the keys are never read.
        let read = rows.min(200_000usize.next_multiple_of(group)) as f64;
        for (said, expected) in said.into_iter().zip([read * 0.4 * 2.0 / 3.0, possible * 0.2 * 2.0 / 3.0]) {
            let ratio = (said + 200.0) / (expected + 200.0);
            assert!((0.6..1.7).contains(&ratio), "{said} instead of {expected} of {rows} rows, in row groups of {group}. It has {counted}");
        }
    }
}

/// How many rows have the same key, which decides how to deal with cycles.
#[test]
fn rows_per_key() {
    let mut random = Random(3);
    let numbers: Vec<usize> = (0..ROWS).map(|_| random.below(1 << 40)).collect();
    let column = |name: &str, value: &dyn Fn(usize, usize) -> usize| {
        TestColumn::new(name, Type::Int64, numbers.iter().enumerate().map(|(row, number)| Some(value(row, *number) as i64)).collect(), false)
    };
    let wide = |number: usize| number * 1_000_003;
    let columns = [
        column("id", &|row, _| row),
        column("wide_id", &|row, _| wide(row)),
        column("few", &|_, number| number % 25),
        column("wide_few", &|_, number| wide(number % 25)),
        column("several", &|_, number| wide(number % 30_000)),
        // Rows with the same one come right after each other.
        column("sorted", &|row, _| wide(row / 5)),
        // Half of the rows have the same one.
        column("skewed", &|row, number| if number % 2 == 0 { 0 } else { wide(row) }),
    ];
    let names: Vec<String> = columns.iter().map(|column| column.name.clone()).collect();
    let expected = [1.0, 1.0, 12_000.0, 12_000.0, 10.0, 5.0, 75_000.0];
    let said = Arc::new(Mutex::new(vec![]));
    let rule: JoinRule = {
        let said = said.clone();
        Arc::new(move |joins, finished, estimates| {
            if finished.is_empty() {
                let keys = 0..joins.keys.len();
                *said.lock().unwrap() = keys.map(|key| (joins.keys[key].of[&0].column_number(), estimates.rows_per_key(0, &BTreeSet::from([key])))).collect();
            }
            joins.smallest_first(finished, None, estimates)
        })
    };
    let directory = Directory::new("rows-per-key-test");
    let path = directory.0.join("a.parquet");
    duckdb(&format!("{}COPY a TO '{}' (ROW_GROUP_SIZE 20480);\n", create_named_table("a", &columns, &directory.0), path.display()));
    let mut engine = engine_with(rule, 0);
    engine.add("memory", table(&columns));
    engine.add("file", engine.open(&[path]).unwrap());
    // With the first and the last key, so that no row group can be skipped.
    let some = |column: &TestColumn| [&column.values[..100], &column.values[ROWS - 1..]].concat();
    engine.add("b", table(&columns.each_ref().map(|column| TestColumn::new(column.name.clone(), Type::Int64, some(column), false))));
    let equalities: Vec<String> = names.iter().map(|name| format!("a.{name} = b.{name}")).collect();
    for from in ["memory", "file"] {
        let ask = || {
            engine.query(&format!("SELECT count(*) FROM {from} AS a, b WHERE {}", equalities.join(" AND "))).unwrap();
            said.lock().unwrap().clone()
        };
        let first = ask();
        assert_eq!(first.len(), names.len());
        for (column, rows) in &first {
            let ratio = rows / expected[*column];
            assert!((0.4..2.5).contains(&ratio), "{rows} rows instead of {} for each {} in {from}", expected[*column], names[*column]);
        }
        // However many threads have read it, and in whatever order.
        assert!((0..5).all(|_| ask() == first));
    }
}

// ---- Small cases with a clear answer ----

/// Tables with these names and numbers of rows. All of them have `id`, which is unique, `a`, `b` and `c` with a tenth as many different
/// values as the table has rows, and `v` with numbers up to 100.
fn small_tables(engine: &mut Engine, sizes: &[(&str, usize)]) {
    let mut random = Random(5);
    for (name, rows) in sizes {
        let mut numbers = |name: &str, most: usize| TestColumn::new(name, Type::Int64, (0..*rows).map(|_| Some(random.below(most.max(1)) as i64)).collect(), false);
        let mut columns = vec![numbers("a", rows / 10), numbers("b", rows / 10), numbers("c", rows / 10), numbers("v", 100)];
        columns.push(TestColumn::new("id", Type::Int64, (0..*rows as i64).map(Some).collect(), false));
        engine.add(*name, table(&columns));
    }
}

/// The order of the tables, by the numbers that they have in the query, with the tables that each one looks up and is filtered by.
fn order(sizes: &[(&str, usize)], sample_price: usize, sql: &str) -> String {
    let (mut engine, order) = usual(sample_price);
    small_tables(&mut engine, sizes);
    engine.query(sql).unwrap();
    let stages = order.lock().unwrap().clone();
    let list = |tables: &[usize], before: &str| tables.iter().map(|table| format!("{before}{table}")).collect::<String>();
    stages.iter().map(|stage| format!("{}{}{}", stage.table, list(&stage.lookups, "+"), list(&stage.filters, "~"))).collect::<Vec<_>>().join(" ")
}

#[test]
fn the_fewest_rows_come_first() {
    let sizes = [("x", 100_000), ("y", 200_000), ("z", 1000)];
    // By their size, or if a filter leaves less of the larger one.
    assert_eq!(order(&sizes, 0, "SELECT count(*) FROM x, y WHERE x.id = y.id"), "0 1+0");
    assert_eq!(order(&sizes, 0, "SELECT count(*) FROM x, y WHERE x.id = y.id AND y.v < 10"), "1 0+1");
    assert_eq!(order(&sizes, 0, "SELECT count(*) FROM x, y WHERE x.id = y.id AND y.v < 90"), "0 1+0");
    // A small table can do the same.
    assert_eq!(order(&sizes, 0, "SELECT count(*) FROM x, y, z WHERE x.id = y.id AND y.a = z.id"), "2 1+2 0+1");
    // Nothing passes in the first side of a union, and everything in the second one, or the other way around.
    let union = |sides: &str| order(&sizes, 0, &format!("SELECT count(*) FROM x, ({sides}) AS u WHERE x.id = u.id AND u.v >= 1000"));
    assert_eq!(union("SELECT id, v FROM z UNION ALL SELECT id, v + 1000 FROM y"), "0 1+0");
    assert_eq!(union("SELECT id, v + 1000 AS v FROM z UNION ALL SELECT id, v FROM y"), "1 0+1");
    // If finding out would take longer than what it could save, the sizes are enough.
    assert_eq!(order(&sizes, 100_000, "SELECT count(*) FROM x, y WHERE x.id = y.id AND y.v < 10"), "0 1+0");
    assert_eq!(order(&sizes, 99_999, "SELECT count(*) FROM x, y WHERE x.id = y.id AND y.v < 10"), "1 0+1");
}

/// The trap in TPC-H's Q5: two tables only share a key that repeats a lot.
#[test]
fn cycles_avoid_keys_that_repeat() {
    let sizes = [("customers", 30_000), ("orders", 100_000), ("items", 200_000), ("suppliers", 20_000)];
    let sql = "SELECT count(*) FROM customers, orders, items, suppliers
        WHERE customers.id = orders.a AND orders.id = items.b AND items.c = suppliers.id AND customers.v = suppliers.v";
    // Joining the suppliers with the customers would make 6 million rows.
    for price in [0, 1000, 50_000] {
        assert_eq!(order(&sizes, price, sql), "3 0 1+0 2+3+1", "{price}");
    }
}

/// A key that would be left out can come from the only match in a table that's looked up before.
#[test]
fn keys_from_other_tables() {
    let keys = |sizes: &[(&str, usize)], sql: &str| {
        let (mut engine, order) = usual(0);
        small_tables(&mut engine, sizes);
        engine.query(sql).unwrap();
        let stages = order.lock().unwrap().clone();
        stages.iter().map(|stage| format!("{}:{}", stage.table, stage.keys.len())).collect::<Vec<_>>().join(" ")
    };
    // Of `a`, 10 rows are left for each one of `s`, and of `b`, as many for each one of `t`. So there are always more of `a`.
    let sizes = [("s", 300), ("t", 200), ("a", 20_000), ("b", 10_000)];
    // Each `v` is in 100 rows of `b`, and each `id` once in `s` and `t`.
    let from = "SELECT count(*) FROM a, b, s, t WHERE a.v = b.v AND a.a = s.id AND b.a = t.id";
    assert_eq!(keys(&sizes, &format!("{from} AND s.a = t.a")), "3:1 2:1 1:2 0:0");
    // Two of them, or one that comes through two tables.
    assert_eq!(keys(&sizes, &format!("{from} AND s.a = t.a AND s.b + 1 = t.b")), "3:1 2:1 1:3 0:0");
    let chain = "SELECT count(*) FROM a, b, s, t, u WHERE a.v = b.v AND a.a = s.id AND b.a = t.id AND t.c = u.id AND s.a = u.a";
    assert_eq!(keys(&[("s", 300), ("t", 250), ("u", 200), ("a", 20_000), ("b", 10_000)], chain), "4:1 3:1 2:1 1:2 0:0");
    // Also if `b` was stored before to find the few rows of `r` that it needs, and is then read again.
    let left_join = "SELECT count(*), count(r.v) FROM a JOIN b ON a.v = b.v LEFT JOIN r ON r.id = b.id JOIN s ON a.a = s.id JOIN t ON b.a = t.id WHERE s.a = t.a";
    assert_eq!(keys(&[("s", 20_000), ("t", 200), ("a", 200_000), ("b", 10_000), ("r", 50_000)], left_join), "4:1 3:1 1:1 2:1 1:2 0:0");
    // Only one of the two gets it from another table.
    assert_eq!(keys(&sizes[1..], "SELECT count(*) FROM a, b, t WHERE a.v = b.v AND a.a = t.id AND t.b = b.b"), "2:1 0:2 1:0");
    // Without the key, there are only two rows for each one already.
    assert_eq!(keys(&sizes, "SELECT count(*) FROM a, b, s, t WHERE a.id = b.id AND a.a = s.id AND b.a = t.id AND s.a = t.a"), "3:1 2:1 1:1 0:0");
    // Several rows of `t` can have the same `a`, so it's compared at the end.
    assert_eq!(keys(&sizes, "SELECT count(*) FROM a, b, s, t WHERE a.v = b.v AND a.a = s.id AND b.a = t.a AND s.b = t.b"), "2:1 3:1 1:1 0:0");
}

#[test]
fn finished_tables_filter_others() {
    let sizes = [("small", 50), ("large", 100_000), ("other", 120_000), ("last", 300_000)];
    // The one in front is looked up by the first of the two others, and also filters the second one.
    let from = "FROM small, large, other, last WHERE large.v = small.id AND other.v = small.id AND large.id = last.a AND other.id = last.b";
    assert_eq!(order(&sizes, 0, &format!("SELECT count(*) {from} AND small.v < 50")), "0 1+0 2~0 3+1+2");
    // Even without samples, a filter on the small one says that it could help.
    assert_eq!(order(&sizes, 1_000_000, &format!("SELECT count(*) {from} AND small.v < 50")), "0 1+0 2~0 3+1+2");
    // It wouldn't remove anything here.
    let sizes = [("small", 100), ("large", 100_000), ("other", 120_000), ("last", 300_000)];
    assert_eq!(order(&sizes, 0, &format!("SELECT count(*) {from}")), "0 1+0 2 3+1+2");
}

/// The first table can be stored by any key, but every order that's possible has to give the same result.
#[test]
fn every_table_can_come_last() {
    let sizes = [("customers", 300), ("orders", 1000), ("items", 2000), ("suppliers", 200)];
    let sql = "SELECT count(*), sum(items.id) FROM customers, orders, items, suppliers
        WHERE customers.id = orders.a AND orders.id = items.b AND items.c = suppliers.id AND customers.v = suppliers.v AND items.v < orders.v";
    let results: Vec<_> = (0..4).map(|last| {
        let (rule, order) = remembered(with_last(last));
        let mut engine = engine_with(rule, 0);
        small_tables(&mut engine, &sizes);
        let rows = rows(&engine.query(sql).unwrap());
        assert_eq!(order.lock().unwrap().last().unwrap().table, last);
        rows
    }).collect();
    assert!(results[0][0][0] > Some(0) && results.iter().all(|rows| *rows == results[0]), "{results:?}");
}
