//! Whole queries over tables in memory, compared with DuckDB.

use crate::common::*;
use runtime::{ColumnType, Engine, Error, MemoryColumn, MemoryTable, Options};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

fn table(columns: &[TestColumn]) -> MemoryTable {
    let columns = columns.iter().map(|c| {
        let present = || c.values.iter().flatten();
        let column = match c.ty {
            _ if c.nullable => MemoryColumn::nullable(c.ty, &c.values),
            ColumnType::Int32 => MemoryColumn::int32(&present().map(|v| *v as i32).collect::<Vec<_>>()),
            ColumnType::Int64 => MemoryColumn::int64(&present().copied().collect::<Vec<_>>()),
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
    let mut engine = engine();
    engine.add("t", table(&columns));
    for (query, expected) in queries.iter().zip(&expected) {
        check(query, engine.query(query), expected);
    }
    let overflows = expected.iter().flatten().flatten().flatten().filter(|v| i64::try_from(**v).is_err()).count();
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

fn query(columns: Vec<(&str, MemoryColumn)>, options: Options, sql: &str) -> runtime::Result<runtime::QueryResult> {
    let mut engine = Engine::new(options);
    engine.add("t", MemoryTable::new(columns.into_iter().map(|(name, column)| (name.into(), column)).collect()));
    engine.query(sql)
}

/// Whether a sum fits doesn't depend on `HAVING`, on other groups, or on parts of the sum.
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
    for having in ["", "HAVING k = 1", "HAVING count(*) > 5"] {
        let error = run(&[(1, 5), (2, max), (2, 1)], having).unwrap_err();
        assert!(matches!(error, Error::Compiler(compiler::Error::SumOverflow)));
    }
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
    let run = |megabytes: usize, sql| query(columns(), Options { group_memory: megabytes << 20, ..Default::default() }, sql);
    let sql = "SELECT k, count(*) FROM t GROUP BY k";
    assert_eq!(run(1000, sql).unwrap().rows.len(), 1_000_000);
    let error = run(30, sql).unwrap_err();
    assert_eq!(error.to_string(), "the groups need more than the limit of 30 MB of memory");
    // Only the groups count, not the rows.
    assert_eq!(run(30, "SELECT count(*) FROM t WHERE k < 1000 GROUP BY k").unwrap().rows.len(), 1000);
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
