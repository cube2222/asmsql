//! Integer columns of ClickBench and TPC-H files. See `poc/README.md` for how to get them.

use crate::common::*;
use runtime::{ParquetTable, Tables};
use std::path::Path;

/// Runs queries on every integer column of a table, with constants that occur in the data.
fn compare(files: &[&str], per_column: usize) {
    let data = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data");
    let paths: Vec<_> = files.iter().map(|f| data.join(f)).collect();
    let table = ParquetTable::open(&paths).unwrap();
    let schema = table.schema();
    let names: Vec<String> = schema.columns.iter().map(|c| c.name.clone()).collect();

    let list: Vec<String> = paths.iter().map(|p| format!("'{}'", p.display())).collect();
    let view = format!("CREATE VIEW t AS SELECT * FROM read_parquet([{}]);\n", list.join(", "));
    let row = |n| format!("SELECT {} FROM t LIMIT 1 OFFSET {}", names.join(", "), n * 7919);
    let sample = expected(&view, &(0..20).map(row).collect::<Vec<_>>());
    let columns: Vec<TestColumn> = schema
        .columns
        .into_iter()
        .enumerate()
        .map(|(i, c)| {
            let values = sample.iter().map(|row| row[i].map(|v| v as i64)).collect();
            TestColumn { name: c.name, ty: c.ty, values, nullable: c.nullable }
        })
        .collect();
    let queries = queries(&columns, "t", per_column, 1);
    let expected = expected(&view, &queries);
    let mut tables = Tables::new();
    tables.add("t", table);
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                    && i < queries.len()
                {
                    check(&queries[i], tables.query(&queries[i]), &expected[i]);
                }
            });
        }
    });
    println!("{} queries over {} columns of {files:?}", queries.len(), columns.len());
}

#[test]
fn clickbench() {
    compare(&["hits/hits_0.parquet", "hits/hits_50.parquet"], 2);
}

#[test]
fn tpch() {
    for writer in ["duckdb", "pyarrow"] {
        compare(&[&format!("tpch/lineitem_{writer}.parquet")], 4);
        compare(&[&format!("tpch/orders_{writer}.parquet")], 4);
    }
}
