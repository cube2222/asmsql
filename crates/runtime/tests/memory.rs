//! Whole queries over tables in memory, compared with DuckDB.

mod common;

use common::*;
use runtime::{ColumnType, Error, MemoryColumn, MemoryTable, Tables};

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
    let mut tables = Tables::new();
    tables.add("t", table(&columns));
    for (query, expected) in queries.iter().zip(&expected) {
        check(query, tables.query(query), expected);
    }
    let overflows = expected.iter().flatten().flatten().filter(|v| i64::try_from(**v).is_err()).count();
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

#[test]
fn only_the_final_sum_can_overflow() {
    let sum = |values: &[i64]| {
        let mut tables = Tables::new();
        tables.add("t", MemoryTable::new(vec![("v".into(), MemoryColumn::int64(values))]));
        tables.query("SELECT sum(v) FROM t")
    };
    let (max, min) = (i64::MAX, i64::MIN);
    assert_eq!(sum(&[max, max, min, min]).unwrap().rows, [[Some(-2)]]);
    assert_eq!(sum(&[max, 1, -1]).unwrap().rows, [[Some(max)]]);
    assert_eq!(sum(&[min]).unwrap().rows, [[Some(min)]]);
    for values in [&[max, 1][..], &[min, -1]] {
        assert!(matches!(sum(values), Err(Error::Compiler(compiler::Error::SumOverflow))));
    }
}
