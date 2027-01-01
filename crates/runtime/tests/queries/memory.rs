//! Whole queries over tables in memory, compared with DuckDB.

use crate::common::*;
use compiler::DAY;
use runtime::{Cancel, Error, MemoryColumn, MemoryTable, Options, SortOptions, Type};
use std::{
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Instant,
};

pub fn table(columns: &[TestColumn]) -> MemoryTable {
    let columns = columns.iter().map(|c| {
        let column = if c.ty.is_text() {
            MemoryColumn::text_as(c.ty, &(0..c.values.len()).map(|row| c.values[row].map(|number| &c.texts[number as usize])).collect::<Vec<_>>())
        } else if c.nullable {
            MemoryColumn::nullable(c.ty, &c.values)
        } else {
            MemoryColumn::typed(c.ty, &c.values.iter().copied().flatten().collect::<Vec<_>>())
        };
        (c.name.clone(), column)
    });
    MemoryTable::new(columns.collect())
}

fn compare(rows: usize) {
    let columns = columns(rows, rows as u64);
    let queries = queries(&columns, "t", 6, rows as u64);
    let directory = Directory::new(&format!("memory-test-{rows}"));
    let expected = expected(&create_table(&columns, &directory.0), &queries);
    let mut engines = filtering_engines();
    engines.iter_mut().for_each(|engine| engine.add("t", table(&columns)));
    for ((query, expected), engine) in queries.iter().zip(&expected).zip(engines.iter().cycle()) {
        check(query, engine.query(query), expected);
    }
    let overflows = expected.iter().flatten().flatten().flatten().filter(|cell| !cell.fits()).count();
    println!("{} queries over {rows} rows, {overflows} sums that don't fit", queries.len());
}

#[test]
fn no_rows() {
    compare(0);
}

#[test]
fn few_rows() {
    [1, 7, 8, 9].into_iter().for_each(compare);
}

#[test]
fn around_one_batch() {
    [2047, 2048, 2049].into_iter().for_each(compare);
}

#[test]
fn many_batches() {
    compare(50_001);
}

fn compare_groups(rows: usize, per_column: usize) {
    let columns = columns(rows, rows as u64);
    let queries = grouping_queries(&columns, "t", per_column, rows as u64);
    let directory = Directory::new(&format!("groups-test-{rows}"));
    let expected = expected(&create_table(&columns, &directory.0), &queries);
    let next = AtomicUsize::new(0);
    let mut engines = grouping_engines();
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                while let i = next.fetch_add(1, Relaxed)
                    && i < queries.len()
                {
                    for (name, engine) in &engines {
                        // Bad hashes make this very slow if there are many groups.
                        if name.starts_with("bad") && expected[i].len() > 5000 {
                            continue;
                        }
                        check(&format!("{} -- {name}, {rows} rows", queries[i]), engine.query(&queries[i]), &expected[i]);
                    }
                }
            });
        }
    });
    let groups = expected.iter().map(|rows| rows.len()).sum::<usize>();
    println!("{} queries over {rows} rows with {groups} groups", queries.len());
}

#[test]
fn groups_of_few_rows() {
    [0, 1, 9, 2049].into_iter().for_each(|rows| compare_groups(rows, 2));
}

#[test]
fn groups_of_many_rows() {
    compare_groups(100_003, 2);
}

fn compare_rows(rows: usize, count: usize) {
    let columns = columns(rows, rows as u64);
    let queries = row_queries(&columns, "t", count, rows as u64);
    let directory = Directory::new(&format!("rows-test-{rows}"));
    let expected = expected_in_order(&create_table(&columns, &directory.0), &queries);
    let next = AtomicUsize::new(0);
    let mut engines = sorting_engines();
    engines.iter_mut().for_each(|(_, engine)| engine.add("t", table(&columns)));
    std::thread::scope(|scope| {
        for _ in 0..6 {
            scope.spawn(|| {
                while let i = next.fetch_add(1, Relaxed)
                    && i < queries.len()
                {
                    for (name, engine) in &engines {
                        check_rows(&format!("{name}, {rows} rows"), &queries[i], engine.query(&queries[i].sql), &expected[i]);
                    }
                }
            });
        }
    });
}

#[test]
fn few_sorted_rows() {
    [0, 1, 9, 100].into_iter().for_each(|rows| compare_rows(rows, 500));
}

#[test]
fn many_sorted_rows() {
    compare_rows(2049, 300);
    compare_rows(20_003, 100);
}

/// Compares with sorting in the standard library, because DuckDB would take a while to print these.
#[test]
fn large_sorts() {
    const ROWS: usize = 100_000;
    let mut random = Random(1);
    let mut values = |value: fn(usize, &mut Random) -> i64| (0..ROWS).map(|i| value(i, &mut random)).collect::<Vec<i64>>();
    let kinds = [
        ("random", values(|_, random| random.next() as i64)),
        ("sorted", values(|i, _| i as i64)),
        ("reversed", values(|i, _| -(i as i64) << 32)),
        ("few", values(|_, random| (random.below(3) as i64 - 1) * i64::MAX)),
        ("others", values(|_, random| (random.below(5) as i64 - 2) * (i64::MAX / 2))),
        ("same", values(|_, _| 5)),
        ("skewed", values(|_, random| random.next() as i64 >> random.below(64))),
        // They only differ in their first and last bits.
        ("clusters", values(|_, random| (random.below(50) as i64) << 56 | random.below(1 << 12) as i64)),
    ];
    let numbers = values(|i, _| i as i64);
    // With tiny parts, there are some where all rows have the same first two words. There are also more than it makes
    // at once, so they are split again.
    let engines = [SortOptions::default(), SortOptions { part_size: 64, ..Default::default() }].map(|sort| {
        let mut columns: Vec<(String, MemoryColumn)> = kinds.iter().map(|(name, values)| (name.to_string(), MemoryColumn::int64(values))).collect();
        columns.push(("n".into(), MemoryColumn::int64(&numbers)));
        let mut engine = make_engine(Options { sort, ..Default::default() });
        engine.add("t", MemoryTable::new(columns));
        engine
    });
    let check = |sql: String, expected: &[Vec<i64>]| {
        let number = |value: Option<runtime::Value>| if let Some(runtime::Value::Integer(value)) = value { value } else { panic!("{sql}") };
        for engine in &engines {
            let result = engine.query(&sql).unwrap();
            let rows: Vec<Vec<i64>> = result.rows.iter().map(|row| row.map(number).collect()).collect();
            assert!(rows == expected, "{sql}");
        }
    };
    for (first, a) in &kinds {
        let mut expected: Vec<Vec<i64>> = a.iter().map(|a| vec![*a]).collect();
        expected.sort();
        check(format!("SELECT {first} FROM t ORDER BY 1"), &expected);
        for (second, b) in kinds.iter().filter(|(name, _)| ["random", "few", "others", "clusters"].contains(name)) {
            let mut expected: Vec<Vec<i64>> = (0..ROWS).map(|i| vec![a[i], b[i], i as i64]).collect();
            expected.sort_by_key(|row| (row[0], std::cmp::Reverse(row[1]), row[2]));
            check(format!("SELECT {first}, {second}, n FROM t ORDER BY {first}, {second} DESC, n"), &expected);
            // The rows of this one are small enough to be moved, but the key doesn't fit into 64 bits.
            expected.iter_mut().for_each(|row| row.truncate(2));
            check(format!("SELECT {first}, {second} FROM t ORDER BY 1, 2 DESC"), &expected);
            // Here, the first two words are often not enough.
            let c = &kinds[0].1;
            let mut expected: Vec<Vec<i64>> = (0..ROWS).map(|i| vec![a[i], b[i], c[i]]).collect();
            expected.sort();
            check(format!("SELECT {first}, {second}, random FROM t ORDER BY {first}, {second}, random"), &expected);
        }
    }
}

/// The same for strings.
#[test]
fn large_sorts_of_strings() {
    const ROWS: usize = 40_000;
    let mut random = Random(1);
    let mut values = |value: fn(usize, &mut Random) -> String| (0..ROWS).map(|i| value(i, &mut random)).collect::<Vec<String>>();
    let kinds = [
        ("random", values(|_, random| format!("{:x}", random.next() >> random.below(64)))),
        ("sorted", values(|i, _| format!("https://example.com/{i:08}"))),
        ("reversed", values(|i, _| format!("{:08}", ROWS - i))),
        ("few", values(|_, random| ["", "a", "b", "the same start 1", "the same start 2", "the same start 22"][random.below(6)].into())),
        ("same", values(|_, _| "always the same string".into())),
        ("nested", values(|_, random| "ab".repeat(random.below(400)))),
        ("urls", values(|_, random| format!("https://{}.com/{}?id={}", ["a", "example", "example1"][random.below(3)], random.below(9), random.below(20_000)))),
    ];
    let numbers: Vec<i64> = (0..ROWS as i64).map(|i| i * 7919 % ROWS as i64).collect();
    // The second one often splits parts again, and the third one never does.
    let options = [SortOptions::default(), SortOptions { part_size: 64, ..Default::default() }, SortOptions { part_size: 1 << 30, ..Default::default() }];
    let engines = options.map(|sort| {
        let text = |values: &Vec<String>| MemoryColumn::text(&values.iter().map(Some).collect::<Vec<_>>());
        let mut columns: Vec<(String, MemoryColumn)> = kinds.iter().map(|(name, values)| (name.to_string(), text(values))).collect();
        columns.push(("n".into(), MemoryColumn::int64(&numbers)));
        let mut engine = make_engine(Options { threads: 3, sort, ..Default::default() });
        engine.add("t", MemoryTable::new(columns));
        engine
    });
    let check = |sql: String, order: &dyn Fn(usize, usize) -> std::cmp::Ordering| {
        let mut expected: Vec<usize> = (0..ROWS).collect();
        expected.sort_by(|a, b| order(*a, *b).then(numbers[*a].cmp(&numbers[*b])));
        for engine in &engines {
            let result = engine.query(&sql).unwrap();
            let ours = result.rows.iter().map(|mut row| row.next().unwrap().unwrap());
            assert!(ours.eq(expected.iter().map(|row| runtime::Value::Integer(numbers[*row]))), "{sql}");
        }
    };
    for (first, a) in &kinds {
        check(format!("SELECT n FROM t ORDER BY {first}, n"), &|i, j| a[i].cmp(&a[j]));
        for (second, b) in kinds.iter().filter(|(name, _)| ["few", "nested", "urls"].contains(name)) {
            check(format!("SELECT n FROM t ORDER BY {first} DESC, {second}, n"), &|i, j| a[j].cmp(&a[i]).then_with(|| b[i].cmp(&b[j])));
        }
    }
    let few = &kinds[3].1;
    check("SELECT n FROM t ORDER BY n < 100, few DESC, n".into(), &|i, j| (numbers[i] < 100).cmp(&(numbers[j] < 100)).then_with(|| few[j].cmp(&few[i])));
}

/// Threads tell each other the first word of the best key that they still need. A thread that gets a better one
/// doesn't know anything about the other words.
#[test]
fn best_rows_with_large_keys() {
    let random = &mut Random(1);
    let half = 600_000;
    let first: Vec<i64> = (0..2 * half).map(|i| if i < half { i64::MAX } else { i64::MIN }).collect();
    // All of those in the first half are smaller, but they come last.
    let second: Vec<i64> = first.iter().map(|first| (random.next() >> 1) as i64 | if *first < 0 { 1 << 62 } else { i64::MIN }).collect();
    let mut expected = second[half..].to_vec();
    expected.sort();
    let mut engine = make_engine(Options { threads: 6, ..Default::default() });
    let columns = vec![("a".into(), MemoryColumn::int64(&first)), ("b".into(), MemoryColumn::int64(&second))];
    engine.add("t", MemoryTable::new(columns));
    for limit in [1000, 500, 100_000].into_iter().cycle().take(30) {
        let result = engine.query(&format!("SELECT b FROM t ORDER BY a, b LIMIT {limit}")).unwrap();
        let ours = result.rows.iter().map(|mut row| row.next().unwrap().unwrap());
        assert!(ours.eq(expected[..limit].iter().map(|b| runtime::Value::Integer(*b))), "the first {limit} rows");
    }
}

fn query(columns: Vec<(&str, MemoryColumn)>, options: Options, sql: &str) -> runtime::Result<runtime::QueryResult> {
    let mut engine = make_engine(options);
    engine.add("t", MemoryTable::new(columns.into_iter().map(|(name, column)| (name.into(), column)).collect()));
    engine.query(sql)
}

/// Whether a sum fits doesn't depend on `HAVING`, on other groups, or on parts of the sum. Only if the first groups by their keys are needed, others don't matter,
/// because their rows may be skipped.
#[test]
fn sums_of_groups_that_overflow() {
    let run = |values: &[(i32, i64)], having: &str| {
        let (k, v): (Vec<i32>, Vec<i64>) = values.iter().copied().unzip();
        let columns = vec![("k", MemoryColumn::int32(&k)), ("v", MemoryColumn::int64(&v))];
        query(columns, Options::default(), &format!("SELECT k, sum(v) FROM t GROUP BY k {having}")).map(|result| rows(&result))
    };
    let (max, min) = (i64::MAX, i64::MIN);
    let row = |k, sum: i64| vec![Some(k), Some(sum as i128)];
    assert_eq!(run(&[(1, max), (1, max), (1, min), (1, min), (2, min), (3, max), (3, 1), (3, -1)], "").unwrap(), [row(1, -2), row(2, min), row(3, max)]);
    // What's said about keys is checked before.
    assert_eq!(run(&[(1, 5), (2, max), (2, 1)], "HAVING k = 1").unwrap(), [row(1, 5)]);
    for rest in ["", "HAVING min(k) = 1", "HAVING count(*) > 5", "ORDER BY count(*) LIMIT 1"] {
        let error = run(&[(1, 5), (2, max), (2, 1)], rest).unwrap_err();
        assert!(matches!(error, Error::Compiler(compiler::Error::SumOverflow)));
        // It also has to be found if there are enough other groups long before.
        let mut many: Vec<(i32, i64)> = (0..50_000).map(|k| (k, 5)).collect();
        many.extend([(40_000, max), (1000, 7)]);
        let error = run(&many, rest).unwrap_err();
        assert!(matches!(error, Error::Compiler(compiler::Error::SumOverflow)), "{rest}");
    }
}

/// The same with distinct values. The sums of the rows with one value are only parts of a sum, so they may not fit.
#[test]
fn sums_with_distinct_values_that_overflow() {
    let (max, min) = (i64::MAX, i64::MIN);
    let run = |rows: &[(i32, i64, i64)], sql: &str| {
        let columns = || {
            let (k, d): (Vec<i32>, Vec<i64>) = rows.iter().map(|row| (row.0, row.1)).unzip();
            let v: Vec<i64> = rows.iter().map(|row| row.2).collect();
            vec![("k", MemoryColumn::int32(&k)), ("d", MemoryColumn::int64(&d)), ("v", MemoryColumn::int64(&v))]
        };
        query(columns(), Options::default(), sql).map(|result| self::rows(&result))
    };
    let both = ["SELECT k, count(DISTINCT d), sum(v) FROM t GROUP BY k", "SELECT min(k), count(DISTINCT d), sum(v) FROM t"];
    for sql in both {
        assert_eq!(run(&[(1, 1, max), (1, 1, max), (1, 2, min), (1, 2, min)], sql).unwrap(), [[Some(1), Some(2), Some(-2)]]);
        let overflow = run(&[(1, 1, max), (1, 2, 1)], sql).unwrap_err();
        assert!(matches!(overflow, Error::Compiler(compiler::Error::SumOverflow)));
    }
    // These only fit because each value counts once, and some don't fit then.
    for sql in ["SELECT k, sum(DISTINCT v) FROM t GROUP BY k", "SELECT min(k), sum(DISTINCT v) FROM t"] {
        assert_eq!(run(&[(1, 0, max), (1, 0, max), (1, 0, -5)], sql).unwrap(), [[Some(1), Some(max as i128 - 5)]]);
        let rows = [(1, 0, max), (1, 0, 1), (1, 0, -1), (1, 0, -1)];
        assert_eq!(run(&rows, &sql.replace("DISTINCT ", "")).unwrap(), [[Some(1), Some(max as i128 - 1)]]);
        assert_eq!(run(&rows, sql).unwrap(), [[Some(1), Some(max as i128)]]);
        assert!(run(&rows[..2], sql).is_err());
    }
    // Every group has to fit, whatever is left of them in the end.
    let sql = "SELECT DISTINCT k % 2 FROM t GROUP BY k HAVING sum(v) < 5";
    assert_eq!(run(&[(1, 0, 1), (2, 0, 7), (3, 0, 1), (4, 0, 7)], sql).unwrap(), [[Some(1)]]);
    for sql in [sql, "SELECT DISTINCT sum(v) FROM t GROUP BY k HAVING min(k) = 1", "SELECT DISTINCT count(DISTINCT d), sum(v) FROM t GROUP BY k HAVING min(k) = 1"] {
        assert!(run(&[(1, 0, 1), (2, 0, max), (2, 0, 1)], sql).is_err(), "{sql}");
    }
    // Values that a filter removes don't have to exist.
    let sql = "SELECT count(DISTINCT v + 1), count(DISTINCT v) FROM t WHERE k = 1";
    assert_eq!(run(&[(1, 0, 7), (2, 0, max), (1, 0, 7)], sql).unwrap(), [[Some(1), Some(1)]]);
    assert!(run(&[(1, 0, 7), (1, 0, max)], sql).is_err());
    // A row without a value doesn't count, but the filter can still fail for it.
    let sql = "SELECT count(DISTINCT CASE WHEN v < 5 THEN d END) FROM t WHERE v + k > 0";
    assert_eq!(run(&[(1, 3, 1), (1, 4, 2), (1, 5, 7)], sql).unwrap(), [[Some(2)]]);
    assert!(run(&[(1, 3, 1), (1, 4, 2), (1, 5, max)], sql).is_err());
}

/// Nulls are no values, but they are rows and keys.
#[test]
fn distinct_values_and_nulls() {
    let columns = || {
        let (k, v) = ([Some(1), Some(1), None, None, Some(2), Some(1)], [Some(5), Some(5), Some(5), None, None, Some(6)]);
        let s = ["a", "b", "a longer string", "a", "a longer string", "b"].map(Some);
        let floats = [0.0, -0.0, f64::NAN, -f64::NAN, 1.5, 1.5].map(|float| Some(float.to_bits() as i64));
        vec![("k", MemoryColumn::nullable(Type::Int32, &k)), ("v", MemoryColumn::nullable(Type::Int64, &v)), ("s", MemoryColumn::text(&s)), ("f", MemoryColumn::nullable(Type::Float64, &floats))]
    };
    let run = |sql: &str| {
        let mut rows: Vec<Vec<String>> = vec![];
        for (name, mut engine) in grouping_engines() {
            engine.add("t", MemoryTable::new(columns().into_iter().map(|(name, column)| (name.into(), column)).collect()));
            let result = engine.query(sql).unwrap();
            let mut ours: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect();
            ours.sort();
            assert!(rows.is_empty() || rows == ours, "{sql} -- {name}");
            rows = ours;
        }
        rows.iter().map(|row| row.join(" ")).collect::<Vec<_>>()
    };
    assert_eq!(run("SELECT k, count(DISTINCT v), sum(DISTINCT v), count(*) FROM t GROUP BY k"), ["1 2 11 3", "2 0 NULL 1", "NULL 1 5 2"]);
    assert_eq!(run("SELECT count(DISTINCT v), count(DISTINCT k), count(DISTINCT s), count(DISTINCT f), avg(DISTINCT f) FROM t WHERE f <= 1.5"), ["2 2 3 2 0.75"]);
    assert_eq!(run("SELECT count(DISTINCT v), sum(DISTINCT v) FROM t"), ["2 11"]);
    assert_eq!(run("SELECT count(DISTINCT v), avg(DISTINCT v) FROM t WHERE k = 2"), ["0 NULL"]);
    assert_eq!(run("SELECT count(DISTINCT s), min(v) FROM t WHERE k = 7"), ["0 NULL"]);
    assert_eq!(run("SELECT count(DISTINCT s) FROM t WHERE k = 7"), ["0"]);
    assert_eq!(run("SELECT count(DISTINCT 7), sum(DISTINCT 7), count(DISTINCT f) FROM t"), ["1 7 3"]);
    assert_eq!(run("SELECT DISTINCT k, v IS NULL FROM t"), ["1 false", "2 true", "NULL false", "NULL true"]);
    assert_eq!(run("SELECT DISTINCT f FROM t"), ["0.0", "1.5", "nan"]);
    assert_eq!(run("SELECT DISTINCT 7, 'text' FROM t"), ["7 text"]);
    assert_eq!(run("SELECT DISTINCT k FROM t WHERE k = 7"), [""; 0]);
    assert_eq!(run("SELECT DISTINCT count(DISTINCT v) FROM t GROUP BY k"), ["0", "1", "2"]);
}

/// First only new groups, then a single one, and then new ones again.
#[test]
fn groups_that_change_along_the_way() {
    let keys: Vec<i64> = (0..900_000).map(|i| if (300_000..600_000).contains(&i) { 7 } else { i }).collect();
    let values: Vec<i64> = keys.iter().map(|k| k * 3).collect();
    for (name, mut engine) in grouping_engines() {
        if name.starts_with("bad") || name.starts_with("large") {
            continue;
        }
        engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&keys)), ("v".into(), MemoryColumn::int64(&values))]));
        let rows = rows(&engine.query("SELECT k, sum(v), count(*) FROM t GROUP BY k").unwrap());
        assert_eq!(rows.len(), 600_000, "{name}");
        for row in rows {
            let (k, count) = (row[0].unwrap(), if row[0] == Some(7) { 300_001 } else { 1 });
            assert_eq!(row[1..], [Some(k * 3 * count), Some(count)], "{name}, group {k}");
        }
    }
}

#[test]
fn groups_need_memory() {
    let columns = || vec![("k", MemoryColumn::int64(&(0..1_000_000).collect::<Vec<_>>()))];
    let run = |megabytes: usize, sql| query(columns(), Options { query_memory: megabytes << 20, ..Default::default() }, sql);
    let sql = "SELECT k, count(*) FROM t GROUP BY k";
    assert_eq!(run(1000, sql).unwrap().rows.len(), 1_000_000);
    let error = run(12, sql).unwrap_err();
    assert_eq!(error.to_string(), "the query needs more than the limit of 12 MB of memory");
    // Only the groups count, not the rows.
    assert_eq!(run(12, "SELECT count(*) FROM t WHERE k < 1000 GROUP BY k").unwrap().rows.len(), 1000);
    assert_eq!(run(12, "SELECT count(DISTINCT k % 1000), sum(k) FROM t").unwrap().rows.len(), 1);
    // Those of all stages do.
    for sql in ["SELECT count(DISTINCT k) FROM t", "SELECT k % 10, count(DISTINCT k) FROM t GROUP BY k % 10", "SELECT DISTINCT k FROM t"] {
        assert!(run(1000, sql).is_ok());
        assert_eq!(run(12, sql).unwrap_err().to_string(), "the query needs more than the limit of 12 MB of memory", "{sql}");
    }
    let sql = "SELECT k, count(DISTINCT k % 7) FROM t GROUP BY k HAVING count(DISTINCT k % 7) > 1";
    // How much it takes depends on how many groups of the first stage are gone before the next one grows.
    assert!(run(8, sql).is_err() && run(1000, sql).unwrap().rows.is_empty());
}

/// Wherever a query is when it's cancelled, it ends without a wrong result.
#[test]
fn cancelling_between_stages() {
    let numbers: Vec<i64> = (0..300_000).collect();
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&numbers))]));
    let sql = "SELECT count(DISTINCT k // 3), count(DISTINCT k % 1000), sum(k) FROM t";
    let start = Instant::now();
    let expected = [[Some(100_000), Some(1000), Some(299_999 * 150_000)]];
    assert_eq!(rows(&engine.query(sql).unwrap()), expected);
    let (duration, mut cancelled) = (start.elapsed(), 0);
    for i in 0..60 {
        let cancel = Cancel::new();
        let result = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(duration * i / 50);
                cancel.cancel();
            });
            engine.query_with(sql, &cancel)
        });
        match result {
            Ok(result) => assert_eq!(rows(&result), expected),
            Err(error) => {
                assert!(matches!(error, Error::Cancelled), "{error}");
                cancelled += 1;
            }
        }
    }
    assert!(cancelled > 0);
}

/// The strings of groups count as well, but not those of all rows.
#[test]
fn texts_of_groups_need_memory() {
    const ROWS: usize = 200_000;
    let text = |i: usize| Some(format!("{i:0100}"));
    let columns = || {
        vec![
            ("all", MemoryColumn::text(&(0..ROWS).map(text).collect::<Vec<_>>())),
            ("few", MemoryColumn::text(&(0..ROWS).map(|i| text(i % 100)).collect::<Vec<_>>())),
            ("k", MemoryColumn::int64(&(0..ROWS as i64).map(|i| i % 100).collect::<Vec<_>>())),
        ]
    };
    let run = |megabytes: usize, sql| query(columns(), Options { query_memory: megabytes << 20, ..Default::default() }, sql);
    let sql = "SELECT \"all\", count(*) FROM t GROUP BY \"all\" HAVING count(*) > 1";
    assert_eq!(run(1000, sql).unwrap().rows.len(), 0);
    assert_eq!(run(20, sql).unwrap_err().to_string(), "the query needs more than the limit of 20 MB of memory");
    for sql in [
        "SELECT few, count(*) FROM t GROUP BY few",
        // Every row has the best text of its group so far.
        "SELECT k, max(\"all\") FROM t GROUP BY k",
        "SELECT few, max(\"all\"), min(\"all\") FROM t GROUP BY few",
        "SELECT few, max(\"all\"), count(DISTINCT k) FROM t GROUP BY few",
    ] {
        assert_eq!(run(10, sql).unwrap().rows.len(), 100, "{sql}");
    }
    assert_eq!(run(1, "SELECT max(\"all\"), min(\"all\") FROM t").unwrap().rows.len(), 1);
}

#[test]
fn unsupported_with_texts() {
    let columns = || vec![("s", MemoryColumn::text(&[Some("a"), None])), ("k", MemoryColumn::int64(&[1, 2]))];
    for sql in [
        "SELECT sum(s) FROM t",
        "SELECT s + 1 FROM t",
        "SELECT k FROM t ORDER BY k + s",
    ] {
        let error = query(columns(), Options::default(), sql).unwrap_err();
        assert!(matches!(error, Error::Compiler(compiler::Error::Unsupported(_))), "{sql}: {error}");
    }
}

/// Rows count towards the same limit as groups, while they are sorted and as a result. With a limit, there are
/// never many of them.
#[test]
fn rows_need_memory() {
    let columns = || vec![("k", MemoryColumn::int64(&(0..1_000_000).collect::<Vec<_>>()))];
    let run = |megabytes: usize, sql| query(columns(), Options { query_memory: megabytes << 20, ..Default::default() }, sql);
    for sql in ["SELECT k FROM t", "SELECT k FROM t ORDER BY k"] {
        assert_eq!(run(1000, sql).unwrap().rows.len(), 1_000_000);
        assert_eq!(run(5, sql).unwrap_err().to_string(), "the query needs more than the limit of 5 MB of memory");
    }
    assert_eq!(run(5, "SELECT k FROM t ORDER BY k DESC LIMIT 1000").unwrap().rows.len(), 1000);
    assert_eq!(run(5, "SELECT k FROM t WHERE k > 5 LIMIT 1000").unwrap().rows.len(), 1000);
}

/// Before rows are sorted, they move to parts. Small pieces with many parts need much more memory for that than the rows themselves.
#[test]
fn parts_of_rows_need_memory() {
    let run = |part_size: usize, megabytes: usize| {
        let column = |factor: i64| MemoryColumn::int64(&(0..200_000).map(|row: i64| row * factor % 1_000_003).collect::<Vec<_>>());
        let sort = SortOptions { part_size, ..Default::default() };
        let mut engine = make_engine(Options { query_memory: megabytes << 20, threads: 2, sort, ..Default::default() });
        engine.add("t", MemoryTable::new(vec![("x".into(), column(7919)), ("y".into(), column(104_729))]));
        engine.query("SELECT x, y FROM t ORDER BY x, y").map(|result| result.rows.len())
    };
    let usual = SortOptions::default().part_size;
    assert_eq!(run(usual, 100).unwrap(), 200_000);
    assert!(matches!(run(20, 100), Err(Error::QueryMemory(_))));
    assert_eq!(run(20, 1000).unwrap(), 200_000);
}

/// If the first bytes of the best string so far are the best ones that there are, others can still be better.
#[test]
fn strings_after_the_first_bytes() {
    let (zeros, ones) = ([0; 8], [0xff; 8]);
    let longer = |start: [u8; 8]| [&start[..], b"x"].concat();
    for (first, last, order) in [(longer(zeros), zeros.to_vec(), ""), (ones.to_vec(), longer(ones), "DESC")] {
        // The best ones come last.
        let texts: Vec<Option<&Vec<u8>>> = (0..50_000).map(|i| Some(if i < 49_990 { &first } else { &last })).collect();
        let options = Options { threads: 1, ..Default::default() };
        let result = query(vec![("s", MemoryColumn::text(&texts))], options, &format!("SELECT s FROM t ORDER BY s {order} LIMIT 10")).unwrap();
        assert_eq!(result.rows.iter().map(|mut row| row.next().unwrap().unwrap()).collect::<Vec<_>>(), vec![runtime::Value::Text(&last); 10]);
    }
}

/// So do the copies of strings, but not those of rows that aren't among the best ones anymore.
#[test]
fn strings_need_memory() {
    const ROWS: usize = 200_000;
    // Every row is better than all before it.
    let texts: Vec<Option<String>> = (0..ROWS).map(|i| Some(format!("{:08}{}", ROWS - i, "x".repeat(200)))).collect();
    let columns = || vec![("s", MemoryColumn::text(&texts)), ("k", MemoryColumn::int64(&(0..ROWS as i64).rev().collect::<Vec<_>>()))];
    let run = |megabytes: usize, sql| query(columns(), Options { query_memory: megabytes << 20, threads: 2, ..Default::default() }, sql);
    for sql in ["SELECT s FROM t ORDER BY s", "SELECT s, k FROM t ORDER BY k", "SELECT s FROM t"] {
        assert_eq!(run(1000, sql).unwrap().rows.len(), ROWS);
        assert_eq!(run(30, sql).unwrap_err().to_string(), "the query needs more than the limit of 30 MB of memory");
    }
    for sql in ["SELECT s FROM t ORDER BY s LIMIT 1000", "SELECT s, k FROM t ORDER BY k LIMIT 1000", "SELECT s FROM t LIMIT 1000"] {
        assert_eq!(run(10, sql).unwrap().rows.len(), 1000, "{sql}");
    }
}

#[test]
fn only_the_final_sum_can_overflow() {
    let sum = |values: &[i64]| {
        let mut engine = engine();
        engine.add("t", MemoryTable::new(vec![("v".into(), MemoryColumn::int64(values))]));
        engine.query("SELECT sum(v) FROM t").map(|result| rows(&result))
    };
    let (max, min) = (i64::MAX, i64::MIN);
    assert_eq!(sum(&[max, max, min, min]).unwrap(), [[Some(-2)]]);
    assert_eq!(sum(&[max, 1, -1]).unwrap(), [[Some(max as i128)]]);
    assert_eq!(sum(&[min]).unwrap(), [[Some(min as i128)]]);
    for values in [&[max, 1][..], &[min, -1]] {
        assert!(matches!(sum(values), Err(Error::Compiler(compiler::Error::SumOverflow))));
    }
}

/// Sorts by columns of all types.
#[test]
fn types_and_orders() {
    let random = &mut Random(3);
    let mut column = |ty, values: &[i64]| {
        let values = (0..100).map(|_| (random.below(8) > 0).then(|| *random.pick(values))).collect();
        TestColumn::new(format!("c{}", ty_name(ty)), ty, values, true)
    };
    let floats = [0.0, -0.0, 1.5, 1e300, 1e-300, -1e-300, -2.0, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, f64::MIN_POSITIVE / 2.0];
    let columns = [
        column(Type::Int32, &[i32::MIN as i64, -1, 0, 50, i32::MAX as i64]),
        column(Type::Boolean, &[0, 1]),
        column(Type::Date, &[-700_000, -1, 0, 1, 20_000]),
        column(Type::Timestamp, &[-700_000 * DAY, -1, 0, 1_000_000, 1_600_000_000_123_456]),
        column(Type::TimestampNs, &[2 - i64::MAX, -1, 0, 1_000_000_000, 1_600_000_000_123_456_789, i64::MAX - 1]),
        column(Type::Decimal { digits: 9, scale: 3 }, &[-999_999_999, -1, 0, 5000, 999_999_999]),
        column(Type::Decimal { digits: 18, scale: 0 }, &[-999_999_999_999_999_999, 7, 999_999_999_999_999_999]),
        column(Type::Float64, &floats.map(|float: f64| float.to_bits() as i64)),
    ];
    let queries = [row_queries(&columns, "t", 300, 5), row_queries(&columns[..columns.len() - 1], "t", 300, 6)].concat();
    let directory = Directory::new("types-and-orders-test");
    let expected = expected_in_order(&create_table(&columns, &directory.0), &queries);
    let mut engine = engine();
    engine.add("t", table(&columns));
    for (query, expected) in queries.iter().zip(&expected) {
        check_rows("types", query, engine.query(&query.sql), expected);
    }
}

fn ty_name(ty: Type) -> String {
    format!("{ty:?}").to_lowercase().replace(|c: char| !c.is_alphanumeric(), "")
}

/// Runs queries over a small table with columns of all types.
#[test]
fn types_and_outputs() {
    let column = |name: &str, ty, values: &[Option<i64>]| TestColumn::new(name, ty, values.to_vec(), true);
    let columns = [
        column("i", Type::Int32, &[Some(1), Some(2), None, Some(1)]),
        column("d", Type::Date, &[Some(15_887), Some(-1), None, Some(15_887)]),
        column("ts", Type::Timestamp, &[Some(1_373_885_254_000_120), Some(-1), None, Some(0)]),
        column("small", Type::Decimal { digits: 9, scale: 2 }, &[Some(-5), None, Some(999_999_999), Some(-5)]),
        column("large", Type::Decimal { digits: 18, scale: 4 }, &[Some(1_234_567), Some(-10_000), None, Some(1_234_567)]),
        column("b", Type::Boolean, &[Some(1), Some(0), None, Some(0)]),
    ];
    let queries = [
        "SELECT sum(i), count(*) FROM t HAVING count(*) > 4",
        "SELECT sum(i), count(*) FROM t HAVING sum(i) = 4",
        "SELECT sum(i) FROM t WHERE i > 5 HAVING count(*) = 0",
        "SELECT count(*) > 3, sum(i) < 3, 7, -5000000000 FROM t",
        "SELECT sum(i) = 0 FROM t WHERE i > 5",
        "SELECT sum(i), count(*) FROM t ORDER BY sum(i) DESC, 2 LIMIT 5",
        "SELECT sum(i) FROM t OFFSET 1",
        "SELECT sum(i) FROM t LIMIT 0",
        "SELECT i, i, * FROM t",
        "SELECT i, 'a longer string that has an address', CASE WHEN count(*) > 1 THEN 'another string with an address' ELSE 'short' END FROM t GROUP BY i",
        "SELECT CASE WHEN sum(i) > 3 THEN 'another string with an address' END, coalesce(min(d), '2000-01-01'), nullif(sum(i), 4) FROM t",
        "SELECT i, CASE i WHEN 1 THEN d WHEN 2 THEN ts END, coalesce(small, large, i), CASE WHEN b THEN 1.5 ELSE i END FROM t",
        "SELECT i, count(*) > 1, sum(i) = 2, 7 FROM t GROUP BY i",
        "SELECT d, small, large, i, count(*) FROM t GROUP BY i, d, small, large, ts",
        "SELECT ts, min(ts), max(ts), count(ts) FROM t GROUP BY ts",
        "SELECT min(ts), max(ts) FROM t WHERE ts < '2013-07-15 10:47:34.00012'",
        // Names for some of the numbers that a boolean can become. All others are the same group.
        "SELECT CASE (NOT b)::INTEGER WHEN 0 THEN 'no' END AS x, count(*) FROM t GROUP BY x",
        "SELECT CASE WHEN (b AND i > 0) = false THEN 'no' END AS x, count(*) FROM t GROUP BY x",
        "SELECT CASE (b OR i > 1)::INTEGER WHEN 1 THEN 'yes' END AS x, count(*) FROM t GROUP BY x",
        "SELECT CASE (NOT b)::INTEGER WHEN 0 THEN 'no' WHEN 1 THEN 'yes' END AS x, count(*) FROM t GROUP BY x",
        "SELECT CASE (small IS NULL)::INTEGER + b::INTEGER * 0 WHEN 0 THEN 'there' END AS x, count(*) FROM t GROUP BY x",
    ];
    let queries = queries.map(String::from);
    let directory = Directory::new("types-test");
    let expected = expected(&create_table(&columns, &directory.0), &queries);
    let mut engine = engine();
    engine.add("t", table(&columns));
    for (query, expected) in queries.iter().zip(&expected) {
        check(query, engine.query(query), expected);
    }
}

/// Several threads each take a part of the table.
#[test]
fn rows_come_in_the_order_of_the_table() {
    const ROWS: i64 = 1_000_000;
    let mut engine = make_engine(Options { threads: 4, ..Default::default() });
    engine.add("t", MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&(0..ROWS).collect::<Vec<_>>()))]));
    for (filter, step) in [("", 1), ("WHERE k % 7 = 0", 7), ("WHERE k % 100000 = 0", 100_000)] {
        for (limit, offset) in [(ROWS, 0), (1, 0), (10, 5), (5000, 0), (3, 140_000), (100_000, 100)] {
            let rows = engine.query(&format!("SELECT k FROM t {filter} LIMIT {limit} OFFSET {offset}")).unwrap().rows;
            let expected = (0..ROWS).step_by(step).skip(offset).take(limit as usize).map(runtime::Value::Integer);
            assert!(rows.iter().map(|mut row| row.next().unwrap().unwrap()).eq(expected), "{filter} LIMIT {limit} OFFSET {offset}");
        }
        let rows = engine.query(&format!("SELECT k FROM t {filter}")).unwrap().rows;
        assert!(rows.iter().map(|mut row| row.next().unwrap().unwrap()).eq((0..ROWS).step_by(step).map(runtime::Value::Integer)), "{filter}");
    }
}

/// Each thread has freed memory of its own that others don't use. So without a limit, the process would keep several times of what a query needs.
#[test]
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn freed_memory_is_given_back() {
    const NAME: &str = "memory::freed_memory_is_given_back";
    // The settings are for a whole process, so this needs one of its own.
    if std::env::var("OWN_PROCESS").is_err() {
        let status = std::process::Command::new(std::env::current_exe().unwrap()).args(["--exact", NAME]).env("OWN_PROCESS", "1").status().unwrap();
        assert!(status.success());
        return;
    }
    runtime::use_large_regions();
    let taken = || std::fs::read_to_string("/proc/self/statm").unwrap().split(' ').nth(1).unwrap().parse::<usize>().unwrap() * 4096 >> 20;
    let (threads, all_have_it) = (8, std::sync::Barrier::new(8));
    // Something always stays, so that the rest isn't at the end of what a thread has.
    let last: Vec<Vec<u8>> = std::thread::scope(|scope| {
        let waste = || {
            let mut own: Vec<Vec<u8>> = (0..50).map(|number| vec![number; 1 << 20]).collect();
            all_have_it.wait();
            own.pop().unwrap()
        };
        let threads: Vec<_> = (0..threads).map(|_| scope.spawn(waste)).collect();
        threads.into_iter().map(|thread| thread.join().unwrap()).collect()
    });
    let after = |kept_memory: usize| {
        make_engine(Options { threads: 2, kept_memory, ..Default::default() }).query("SELECT 7").unwrap();
        taken()
    };
    let kept = after(1 << 30);
    assert!(kept > 350, "{kept} MB");
    let kept = after(100 << 20);
    assert!(kept < 200, "{kept} MB");
    drop(last);
}
