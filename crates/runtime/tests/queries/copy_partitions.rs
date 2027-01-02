//! `COPY ... TO 'folder' (PARTITION_BY (a, b))`: which files there are, and what's in each of them.

use crate::{common::*, conveniences::check_errors_of, memory::table, random_columns::random_small_column};
use runtime::{Cancel, CopyOptions, Engine, MemoryColumn, MemoryTable, Options, Type};
use std::{collections::BTreeMap, fs, path::Path};

/// All files in a folder with their paths in there.
fn files_in(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut folders = vec![folder.to_path_buf()];
    while let Some(next) = folders.pop() {
        for entry in fs::read_dir(next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() { folders.push(path) } else { _ = files.insert(path.strip_prefix(folder).unwrap().to_str().unwrap().to_string(), fs::read(&path).unwrap()) }
        }
    }
    files
}

fn small_engine() -> Engine {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![
        ("a".into(), MemoryColumn::int64(&[1, 2, 1, 1, 2])),
        ("s".into(), MemoryColumn::text(&[Some("x"), None, Some(""), Some("x"), Some("São /=%")])),
        ("v".into(), MemoryColumn::int64(&[10, 20, 30, 40, 50])),
    ]));
    engine
}

#[test]
fn folders() {
    let (engine, directory) = (small_engine(), Directory::new("copy-partitions"));
    let folder = directory.0.join("out");
    let copy = |from: &str, options: &str| engine.query(&format!("COPY {from} TO '{}' ({options})", folder.display())).map(|result| rows(&result)[0][0].unwrap());
    let check = |from: &str, options: &str, expected: &[(&str, &str)]| {
        let _ = fs::remove_dir_all(&folder);
        let count = copy(from, options).unwrap();
        let found: Vec<(String, String)> = files_in(&folder).into_iter().map(|(path, file)| (path, String::from_utf8(file).unwrap())).collect();
        let expected: Vec<(String, String)> = expected.iter().map(|(path, file)| (path.to_string(), file.to_string())).collect();
        assert_eq!(found, expected, "{from} {options}");
        let has_header = options.contains("csv") && !options.contains("HEADER false");
        assert_eq!(count as usize, expected.iter().map(|(_, file)| file.lines().count() - has_header as usize).sum::<usize>());
    };
    check("t", "FORMAT csv, PARTITION_BY (a)", &[("a=1/data_0.csv", "s,v\nx,10\n\"\",30\nx,40\n"), ("a=2/data_0.csv", "s,v\n,20\nSão /=%,50\n")]);
    check("t", "FORMAT json, PARTITION_BY a, WRITE_PARTITION_COLUMNS", &[
        ("a=1/data_0.json", "{\"a\":1,\"s\":\"x\",\"v\":10}\n{\"a\":1,\"s\":\"\",\"v\":30}\n{\"a\":1,\"s\":\"x\",\"v\":40}\n"),
        ("a=2/data_0.json", "{\"a\":2,\"s\":null,\"v\":20}\n{\"a\":2,\"s\":\"São /=%\",\"v\":50}\n"),
    ]);
    // As in DuckDB, Hive and Spark.
    check("t", "PARTITION_BY (S, a), FORMAT csv", &[
        ("s=/a=1/data_0.csv", "v\n30\n"),
        ("s=S%C3%A3o%20%2F%3D%25/a=2/data_0.csv", "v\n50\n"),
        ("s=__HIVE_DEFAULT_PARTITION__/a=2/data_0.csv", "v\n20\n"),
        ("s=x/a=1/data_0.csv", "v\n10\n40\n"),
    ]);
    check("(SELECT v, TIMESTAMP '2024-01-02 03:04:05' AS \"the time\", v > 20 AS b, 1.50 AS d, NULL AS n FROM t WHERE a = 2)", "PARTITION_BY (\"the time\", b, d, n), FORMAT csv", &[
        ("the%20time=2024-01-02%2003%3A04%3A05/b=false/d=1.50/n=__HIVE_DEFAULT_PARTITION__/data_0.csv", "v\n20\n"),
        ("the%20time=2024-01-02%2003%3A04%3A05/b=true/d=1.50/n=__HIVE_DEFAULT_PARTITION__/data_0.csv", "v\n50\n"),
    ]);
    // Orders, limits, groups, and names that come twice.
    check("(SELECT a, v FROM t ORDER BY v DESC)", "PARTITION_BY (a), FORMAT csv, HEADER false", &[("a=1/data_0.csv", "40\n30\n10\n"), ("a=2/data_0.csv", "50\n20\n")]);
    check("(SELECT a, v FROM t LIMIT 2 OFFSET 1)", "PARTITION_BY (a), FORMAT csv", &[("a=1/data_0.csv", "v\n30\n"), ("a=2/data_0.csv", "v\n20\n")]);
    check("(SELECT a, count(*) AS n FROM t GROUP BY a)", "PARTITION_BY (n), FORMAT csv", &[("n=2/data_0.csv", "a\n2\n"), ("n=3/data_0.csv", "a\n1\n")]);
    check("(SELECT 1 AS a, 2 AS a, 3 AS v)", "PARTITION_BY (a_1), FORMAT csv", &[("a_1=2/data_0.csv", "a,v\n1,3\n")]);
    check("(SELECT * FROM t WHERE false)", "PARTITION_BY (a), FORMAT csv", &[]);
    assert!(folder.is_dir());

    // What's there already.
    check("t", "FORMAT csv, PARTITION_BY (a)", &[("a=1/data_0.csv", "s,v\nx,10\n\"\",30\nx,40\n"), ("a=2/data_0.csv", "s,v\n,20\nSão /=%,50\n")]);
    fs::write(folder.join("notes.txt"), "mine").unwrap();
    let before = files_in(&folder);
    let error = copy("t", "FORMAT csv, PARTITION_BY (a)").unwrap_err().to_string();
    assert!(error.contains("the folder isn't empty") && files_in(&folder) == before, "{error}");
    assert!(copy("(SELECT a, 1 // (v - 50) AS x FROM t)", "FORMAT csv, PARTITION_BY (a), OVERWRITE_OR_IGNORE").is_err() && files_in(&folder) == before);
    copy("(SELECT a + 1 AS a, v FROM t)", "FORMAT csv, PARTITION_BY (a), OVERWRITE_OR_IGNORE").unwrap();
    let found: Vec<(String, String)> = files_in(&folder).into_iter().map(|(path, file)| (path, String::from_utf8(file).unwrap())).collect();
    let expected = [("a=1/data_0.csv", "s,v\nx,10\n\"\",30\nx,40\n"), ("a=2/data_0.csv", "v\n10\n30\n40\n"), ("a=3/data_0.csv", "v\n20\n50\n"), ("notes.txt", "mine")];
    assert_eq!(found, expected.map(|(path, file)| (path.to_string(), file.to_string())));
    // A folder that's there, but empty, and a file.
    fs::remove_dir_all(&folder).unwrap();
    fs::create_dir(&folder).unwrap();
    copy("t", "FORMAT csv, PARTITION_BY (a)").unwrap();
    assert_eq!(files_in(&folder).len(), 2);
    fs::remove_dir_all(&folder).unwrap();
    fs::write(&folder, "a file").unwrap();
    assert!(copy("t", "FORMAT csv, PARTITION_BY (a), OVERWRITE_OR_IGNORE").is_err());
    assert_eq!(files_in(&directory.0).len(), 1);

    let result = engine.query(&format!("EXPLAIN COPY t TO '{}' (FORMAT csv, PARTITION_BY (a, s))", folder.display())).unwrap();
    assert!(result.rows.iter().any(|mut row| row.next().unwrap().unwrap().to_string().ends_with("(CSV, delimiter ',', header, partitioned by a, s)")));
}

#[test]
fn mistakes() {
    let directory = Directory::new("copy-partitions-mistakes");
    let folder = directory.0.display().to_string();
    let mistakes = [
        ("COPY t TO '{}/x' (PARTITION_BY (a))", "its ending doesn't say which format"),
        ("COPY t TO '{}/x' (FORMAT csv, PARTITION_BY)", "the option `PARTITION_BY` without a column"),
        ("COPY t TO '{}/x' (FORMAT csv, PARTITION_BY ())", "in place of a name"),
        ("COPY t TO '{}/x' (FORMAT csv, PARTITION_BY (a, b))", "`b`"),
        ("COPY t TO '{}/x' (FORMAT csv, PARTITION_BY (a, A))", "the column `A` twice"),
        ("COPY t TO '{}/x' (FORMAT csv, PARTITION_BY (a, s, v))", "all columns"),
        ("COPY t TO '{}/x' (FORMAT csv, OVERWRITE_OR_IGNORE)", "without `PARTITION_BY`"),
        ("COPY t TO '{}/x' (FORMAT csv, PARTITION_BY (a), HEADER (a))", "for the option `HEADER`"),
        ("COPY t TO '{}/x/y' (FORMAT csv, PARTITION_BY (a))", "No such file or directory"),
        ("COPY t TO '/dev/null' (FORMAT csv, PARTITION_BY (a))", "not a directory"),
        ("COPY (SELECT a, 1 // (v - 50) AS x FROM t) TO '{}/x' (FORMAT csv, PARTITION_BY (a))", "divided by 0"),
        ("COPY (SELECT a, 1 // (v - 50) AS x FROM t) TO '{}/x' (FORMAT parquet, PARTITION_BY (a))", "divided by 0"),
        // Names of folders can't be longer than 255 bytes.
        ("COPY (SELECT repeat('x', 300) AS a, v FROM t) TO '{}/x' (FORMAT csv, PARTITION_BY (a))", "File name too long"),
    ];
    let mistakes: Vec<(String, &str)> = mistakes.iter().map(|(sql, error)| (sql.replace("{}", &folder), *error)).collect();
    check_errors_of(&small_engine(), &mistakes.iter().map(|(sql, error)| (&sql[..], *error)).collect::<Vec<_>>());
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0);
}

#[test]
fn cancelling() {
    let directory = Directory::new("copy-partitions-cancelling");
    let mut engine = make_engine(Options { copy: CopyOptions { block: 100, piece: 10, waiting: 1000, ..Default::default() }, ..options() });
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&(0..1_000_000).collect::<Vec<_>>()))]));
    for (micros, format) in [(0, "csv"), (1000, "parquet"), (5000, "csv"), (20_000, "parquet"), (50_000, "csv")] {
        let cancel = Cancel::new();
        std::thread::scope(|scope| {
            let running = scope.spawn(|| engine.query_with(&format!("COPY (SELECT x.a % 500 AS a, y.a AS b FROM t x, t y) TO '{}/x' (FORMAT {format}, PARTITION_BY (a))", directory.0.display()), &cancel));
            std::thread::sleep(std::time::Duration::from_micros(micros));
            cancel.cancel();
            assert!(matches!(running.join().unwrap(), Err(runtime::Error::Cancelled)));
        });
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 0);
    }
}

/// Every row is in the right file, and those of a file have the order of the table.
#[test]
fn random_partitions() {
    let directory = Directory::new("copy-partitions-random");
    for seed in random::seeds("COPY_SEED", "COPY_TABLES", 30) {
        let random = &mut Random(seed);
        let rows = *random.pick(&[1, 100, 5000, 30_000, 150_000]);
        // With more than 256, not all files can be open at once.
        let different = *random.pick(&[1, 3, 12, 300, 1500]).min(&rows);
        let (is_sorted, seed_of_keys) = (random.below(3) == 0, random.next());
        let mut key = Random(seed_of_keys);
        let keys = (0..rows).map(|row| (row % 50 != 7).then(|| if is_sorted { row * different / rows } else { key.below(different) } as i64)).collect();
        let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false), TestColumn::new("k", Type::Int64, keys, true)];
        columns.extend((0..1 + random.below(4)).map(|number| random_small_column(number, rows, random)));
        let copy = CopyOptions { block: *random.pick(&[1, 1000, 1 << 20]), piece: *random.pick(&[1, 1000, 1 << 14]), waiting: *random.pick(&[0, 10_000, 64 << 20]), ..Default::default() };
        let query_memory = *random.pick(&[200 << 20, 16 << 30]);
        // The files are also read one by one, and then only what's really in them counts.
        let mut engine = make_engine(Options { threads: 1 + random.below(6), copy, query_memory, folders: false, ..options() });
        engine.add("t", table(&columns));
        let names: Vec<&str> = columns[2..].iter().map(|column| &column.name[..]).collect();
        let some = random.below(rows + 1);
        for (sql, is_in_order) in [
            (format!("SELECT id, k, {} FROM t", names.join(", ")), true),
            (format!("SELECT k, {}, id FROM t WHERE id > {some}", names[0]), true),
            (format!("SELECT id, k, {} FROM t ORDER BY id DESC LIMIT {}", names[0], random.below(rows) + 1), true),
            (format!("SELECT id, k FROM t LIMIT {} OFFSET {}", random.below(rows) + 1, some / 2), true),
            ("SELECT k, count(*) AS id FROM t GROUP BY k".into(), false),
        ] {
            let folder = directory.0.join("out");
            let _ = fs::remove_dir_all(&folder);
            let format = *random.pick(&["csv", "parquet", "parquet"]);
            let options = if format == "parquet" { format!(", PARQUET_VERSION {}, ROW_GROUP_SIZE {}", random.pick(&["v1", "v2"]), if rows > 1000 { *random.pick(&[1000, 7001, 122_880]) } else { *random.pick(&[1, 7, 1000]) }) } else { String::new() };
            let statement = format!("COPY ({sql}) TO '{}' (FORMAT {format}, PARTITION_BY (k){options})", folder.display());
            let context = format!("COPY_SEED={seed}: {statement}");
            let count = engine.query(&statement).unwrap_or_else(|error| panic!("{context}: {error}"));
            let expected = engine.query(&sql).unwrap();
            assert_eq!(crate::common::rows(&count)[0][0].unwrap() as usize, expected.rows.len(), "{context}");
            let of_key = expected.names.iter().position(|name| name == "k").unwrap();
            let mut parts: BTreeMap<String, Vec<Row>> = BTreeMap::new();
            for mut row in cells(&expected) {
                let folder = row.remove(of_key).map_or("__HIVE_DEFAULT_PARTITION__".into(), |key| key.number().to_string());
                parts.entry(format!("k={folder}/data_0.{format}")).or_default().push(row);
            }
            let found: Vec<String> = files_in(&folder).into_keys().collect();
            assert!(found.iter().eq(parts.keys()), "{context}: {found:?}");
            if expected.rows.is_empty() {
                continue;
            }
            // Reading each of thousands of files takes too long, and DuckDB looks at all of them.
            for (path, rows) in parts.iter().step_by(1 + parts.len() / 20) {
                let list = if format == "csv" { "id".to_string() } else { "*".into() };
                let found = cells(&engine.query(&format!("SELECT {list} FROM '{}'", folder.join(path).display())).unwrap());
                let at = expected.names.iter().filter(|name| *name != "k").position(|name| name == "id").unwrap();
                let expected: Vec<Row> = if format == "csv" { rows.iter().map(|row| vec![row[at].clone()]).collect() } else { rows.clone() };
                assert!(found == expected || !is_in_order && found.len() == expected.len(), "{context}: {path}");
            }
            if format == "parquet" {
                let list = expected.names.join(", ");
                let theirs = format!("SELECT {list} FROM read_parquet('{}/*/*.parquet', hive_partitioning = true, hive_types = {{'k': 'BIGINT'}})", folder.display());
                check(&context, Ok(expected), &crate::common::expected("SET TimeZone = 'UTC';\n", &[theirs])[0]);
            }
        }
    }
}
