//! Whole queries over Parquet files from different writers, compared with DuckDB.

use crate::common::*;
use runtime::{ParquetTable, Tables};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

/// Writes the same rows in many ways.
fn write_files(columns: &[TestColumn], directory: &Path) -> Vec<PathBuf> {
    let mut script = create_table(columns, directory);
    for version in ["v1", "v2"] {
        for compression in ["snappy", "uncompressed"] {
            for row_group_size in [2048, 122_880] {
                let path = directory.join(format!("duckdb_{version}_{compression}_{row_group_size}.parquet"));
                let options = format!("PARQUET_VERSION {version}, COMPRESSION {compression}, ROW_GROUP_SIZE {row_group_size}");
                script += &format!("COPY t TO '{}' (FORMAT parquet, {options});\n", path.display());
            }
        }
    }
    duckdb(&script);
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/queries/pyarrow_variants.py");
    let source = directory.join("duckdb_v1_snappy_122880.parquet");
    let mut command = Command::new("uv");
    command.args(["run", "--quiet", "--no-project", "--with", "pyarrow", "python"]).arg(python).args([&source, directory]);
    assert!(command.status().unwrap().success());

    let files = std::fs::read_dir(directory).unwrap().map(|f| f.unwrap().path());
    let mut files: Vec<PathBuf> = files.filter(|f| f.extension().is_some_and(|e| e == "parquet")).collect();
    files.sort();
    assert_eq!(files.len(), 8 + 7);
    files
}

fn compare(rows: usize, per_column: usize) {
    let columns = columns(rows, rows as u64);
    let queries = queries(&columns, "t", per_column, rows as u64);
    let directory = Directory::new(&format!("parquet-test-{rows}"));
    let files = write_files(&columns, &directory.0);
    let expected = expected(&create_table(&columns, &directory.0), &queries);
    std::thread::scope(|scope| {
        for file in &files {
            let (queries, expected) = (&queries, &expected);
            scope.spawn(move || {
                let mut tables = Tables::new();
                tables.add("t", ParquetTable::open(&[file]).unwrap());
                for (query, expected) in queries.iter().zip(expected) {
                    check(&format!("{query} -- {}", file.display()), tables.query(query), expected);
                }
            });
        }
    });
}

#[test]
fn few_rows() {
    [0, 1, 9].into_iter().for_each(|rows| compare(rows, 2));
}

#[test]
fn many_rows() {
    compare(40_000, 3);
}
