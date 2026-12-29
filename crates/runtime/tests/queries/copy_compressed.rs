//! `COPY ... TO` CSV and JSON files that are compressed with gzip and zstd. Their own tools have to get the same lines from them that a file without compression has.

use crate::{common::*, conveniences::check_errors_of, memory::table, random_columns::random_small_column};
use runtime::{CopyOptions, Engine, MemoryColumn, MemoryTable, Options, Type};
use std::{fs, path::Path, process::Command};

/// What the usual tool for it gets from a file.
fn decompressed(path: &Path) -> Vec<u8> {
    let tool = if path.extension().unwrap() == "gz" { "gzip" } else { "zstd" };
    let output = Command::new(tool).arg("-dc").arg(path).output().unwrap();
    assert!(output.status.success() && output.stderr.is_empty(), "{}: {}", path.display(), String::from_utf8_lossy(&output.stderr));
    output.stdout
}

#[test]
fn endings_and_options() {
    let (mut engine, directory) = (engine(), Directory::new("copy-compressed"));
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&[1, 2, 3]))]));
    let copy = |sql: &str, file: &str, options: &str| engine.query(&format!("COPY ({sql}) TO '{}' {options}", directory.0.join(file).display())).map(|result| rows(&result)[0][0].unwrap());
    let (csv, json) = ("a\n1\n2\n3\n", "{\"a\":1}\n{\"a\":2}\n{\"a\":3}\n");
    for (file, options, expected) in [
        ("x.csv.gz", "", csv),
        ("x.csv.zst", "", csv),
        ("x.json.gz", "", json),
        ("x.ndjson.zst", "", json),
        // An option comes before the name.
        ("y.gz", "(FORMAT csv, HEADER false)", "1\n2\n3\n"),
        ("z.csv.zst", "(COMPRESSION zstd)", csv),
    ] {
        assert_eq!(copy("SELECT * FROM t", file, options).unwrap(), 3);
        assert_eq!(String::from_utf8(decompressed(&directory.0.join(file))).unwrap(), expected, "{file} {options}");
    }
    copy("SELECT * FROM t", "plain.csv.gz", "(COMPRESSION none)").unwrap();
    assert_eq!(fs::read_to_string(directory.0.join("plain.csv.gz")).unwrap(), csv);
    // Even without any rows, it's a compressed file.
    for (file, expected) in [("e.csv.gz", "a\n"), ("e.json.gz", ""), ("e.csv.zst", "a\n"), ("e.json.zst", "")] {
        for sql in ["SELECT * FROM t WHERE a > 5", "SELECT * FROM t LIMIT 0"] {
            assert_eq!(copy(sql, file, "").unwrap(), 0);
            assert_eq!(String::from_utf8(decompressed(&directory.0.join(file))).unwrap(), expected, "{file}");
        }
    }
    copy("SELECT a, a + 1 AS b FROM t", "folder", "(FORMAT json, COMPRESSION gzip, PARTITION_BY (a))").unwrap();
    assert_eq!(decompressed(&directory.0.join("folder/a=2/data_0.json.gz")), b"{\"b\":3}\n");
    let folder = directory.0.display();
    let check = |sql: &str, error: &str| check_errors_of(&engine, &[(&sql.replace("{}", &folder.to_string()), error)]);
    check("COPY t TO '{}/x.gz'", "its ending doesn't say which format");
    check("COPY t TO '{}/x.csv' (COMPRESSION snappy)", "can be `gzip`, `zstd` or `none` for CSV");
    check("COPY t TO '{}/x.parquet' (COMPRESSION gzip)", "can be `snappy`, `zstd` or `none` for Parquet");
    check("COPY t TO '{}/x.csv.zst' (COMPRESSION_LEVEL 19)", "the option `COMPRESSION_LEVEL` for CSV files");
}

#[test]
fn random_compressed_files() {
    let directory = Directory::new("copy-compressed-random");
    for seed in random::seeds("COPY_SEED", "COPY_TABLES", 30) {
        let random = &mut Random(seed);
        let rows = *random.pick(&[1, 100, 5000, 30_000, 150_000]);
        let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false)];
        columns.extend((0..1 + random.below(5)).map(|number| random_small_column(number, rows, random)));
        let copy = CopyOptions { block: *random.pick(&[1, 1000, 1 << 20]), compressed: *random.pick(&[1, 1000, 100_000, 1 << 20]), waiting: *random.pick(&[0, 10_000, 64 << 20]), ..Default::default() };
        // Thousands of tiny parts are slow, and aren't different from hundreds.
        let copy = if rows > 5000 { CopyOptions { compressed: copy.compressed.max(1000), ..copy } } else { copy };
        let mut engine = Engine::new(Options { threads: 1 + random.below(6), copy, ..options() });
        engine.add("t", table(&columns));
        let some = random.below(rows + 1);
        for sql in ["SELECT * FROM t".to_string(), format!("SELECT * FROM t WHERE id % 3 = 1 LIMIT {some} OFFSET {}", some / 5), format!("SELECT id, {} FROM t ORDER BY id DESC", columns[1].name)] {
            let format = *random.pick(&["csv", "json"]);
            let plain = directory.0.join(format!("file.{format}"));
            engine.query(&format!("COPY ({sql}) TO '{}'", plain.display())).unwrap();
            for ending in ["gz", "zst"] {
                let path = directory.0.join(format!("file.{format}.{ending}"));
                engine.query(&format!("COPY ({sql}) TO '{}'", path.display())).unwrap();
                assert!(decompressed(&path) == fs::read(&plain).unwrap(), "COPY_SEED={seed}: {sql} as {format}.{ending}");
                // DuckDB has decompressors of its own.
                let count = |path: &Path| duckdb(&format!(".mode csv\n.headers off\nSELECT count(*), sum(hash(json::VARCHAR)) FROM read_ndjson_objects('{}');\n", path.display()));
                if format == "json" {
                    assert_eq!(count(&path), count(&plain), "COPY_SEED={seed}: {sql} as {format}.{ending}");
                }
            }
        }
    }
}
