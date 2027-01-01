//! The column `filename` of tables that are made of files, also for filters that keep some files closed.

use crate::{
    common::{Cell, Directory, LineFormat, cells, check, duckdb, expected, make_engine, query_in_time},
    lines::{engine_with, open},
};
use runtime::{Cancel, Engine, Filtering, Options};

/// Four files in each format, with 3,000 rows each. The last one isn't any of these formats, whatever its name says.
fn files(name: &str) -> Directory {
    let directory = Directory::new(name);
    let copies = |year: usize| {
        let rows = format!("SELECT range::INTEGER AS id, (range * 7 + {year}) % 100 AS x, 'text ' || (range % 13) AS s FROM range({}, {})", year * 3000, (year + 1) * 3000);
        ["parquet", "csv", "json"].map(|format| format!("COPY ({rows}) TO '{}/{format}_202{year}.{format}';\n", directory.0.display())).concat()
    };
    duckdb(&(0..4).map(copies).collect::<String>());
    ["parquet", "csv", "json"].into_iter().for_each(|format| std::fs::write(directory.0.join(format!("{format}_broken.{format}")), "{\"[broken").unwrap());
    directory
}

fn engine() -> Engine {
    make_engine(Options { threads: 3, record: true, ..Options::default() })
}

/// How many files were opened, according to the record.
fn opened(engine: &Engine, sql: &str) -> Option<String> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    let note = result.record.iter().find(|note| note.text.contains("going by their names"))?;
    Some(note.text.split(" files of").next().unwrap().trim_start_matches("only ").to_string())
}

#[test]
fn as_a_column() {
    let directory = files("file-names");
    let engine = engine();
    for format in ["parquet", "csv", "json"] {
        let path = |name: &str| format!("'{}/{format}_{name}.{format}'", directory.0.display());
        let (all, one) = (path("202?"), path("2021"));
        let queries = [
            format!("SELECT filename, id, s FROM {all}"),
            format!("SELECT filename FROM {all}"),
            format!("SELECT filename, count(*), sum(x), min(s) FROM {all} GROUP BY filename"),
            format!("SELECT DISTINCT split_part(split_part(filename, '_', -1), '.', 1) AS year, upper(filename) FROM {all}"),
            format!("SELECT count(DISTINCT filename), min(filename), max(filename), max(length(filename)) FROM {all}"),
            format!("SELECT t.filename, t.* FROM {all} AS t WHERE id % 1000 = 3"),
            format!("SELECT right(filename, 12) || s FROM {all} WHERE x = 5"),
            format!("SELECT id, filename FROM {all} ORDER BY filename DESC, id LIMIT 5"),
            format!("SELECT id FROM {all} WHERE filename LIKE '%2_2%' AND x < 3 OR id = 7"),
            format!("SELECT a.id, b.id, a.filename = b.filename FROM {all} a JOIN {all} b ON a.id = b.id + 2500 WHERE a.x < 4"),
            format!("SELECT count(*) FROM (SELECT DISTINCT filename FROM {all}) a JOIN {one} b ON a.filename = b.filename"),
            format!("SELECT filename, row_number() OVER (PARTITION BY filename ORDER BY id) AS n FROM {all} QUALIFY n = 2"),
            // Only some of the files.
            format!("SELECT count(*), sum(x) FROM {all} WHERE filename LIKE '%2021.%'"),
            format!("SELECT id FROM {all} WHERE filename = (SELECT max(filename) FROM {all}) AND x = 9"),
            format!("SELECT count(*) FROM {all} WHERE filename IN (SELECT filename FROM {one})"),
            format!("SELECT count(*) FROM {all} WHERE filename > {one}"),
            format!("SELECT * FROM {all} WHERE filename = 'nothing'"),
        ];
        let expected = expected("", &queries);
        for (query, expected) in queries.iter().zip(expected) {
            check(query, engine.query(query), &expected);
        }
        // It isn't in `*`.
        let result = engine.query(&format!("SELECT * FROM {all} LIMIT 1")).unwrap();
        assert_eq!(result.names, ["id", "x", "s"]);
        let error = engine.query(&format!("SELECT filename FROM (SELECT * FROM {all})")).unwrap_err().to_string();
        assert!(error.contains("no column `filename`"), "{error}");
    }
}

/// Nobody knows whether a piece of a file starts in quotes before the ones in front of it were read. So pieces have to wait, and then any thread takes them, whatever file it was busy with.
#[test]
fn pieces_that_wait_for_others() {
    let row = |file: usize, row: usize| format!("{file},\"text, {}\n{row}\",{row}\n", "x".repeat(row % 50));
    let files: Vec<String> = (0..12).map(|file| format!("n,s,i\n{}", (0..100 + 50 * file).map(|number| row(file, number)).collect::<String>())).collect();
    for (piece, is_slow) in [(40, false), (300, false), (300, true), (2000, false)] {
        let mut engine = engine_with(piece, Filtering::Adaptive);
        let table = open(&engine, LineFormat::Csv { delimiter: None }, &files, is_slow).unwrap();
        engine.add("t", table);
        let rows: i128 = (0..12).map(|file| 100 + 50 * file).sum();
        let count = |sql: &str| cells(&engine.query(sql).unwrap()).swap_remove(0);
        assert_eq!(count("SELECT count(*), count(*) FILTER (WHERE filename = 'file ' || lpad(n::VARCHAR, 3, '0')) FROM t"), [Some(Cell::Number(rows)), Some(Cell::Number(rows))], "{piece}");
    }
}

/// The broken files are only opened if something needs them.
#[test]
fn other_files_stay_closed() {
    let directory = files("closed-files");
    let engine = engine();
    for format in ["parquet", "csv", "json"] {
        let all = format!("'{}/{format}_*.{format}'", directory.0.display());
        let one = format!("'{}/{format}_2021.{format}'", directory.0.display());
        for (sql, files) in [
            (format!("SELECT count(*) FROM {all} WHERE filename LIKE '%/{format}_202%'"), "4 of 5"),
            (format!("SELECT sum(x) FROM {all} AS t WHERE t.filename = {one} AND x > 3"), "1 of 5"),
            (format!("SELECT sum(x) FROM {all} WHERE split_part(filename, '_', -1) < '2022'"), "2 of 5"),
            (format!("SELECT sum(x) FROM {all} WHERE filename ~ '202[13][.]' AND filename NOT LIKE '%2023.%'"), "1 of 5"),
            // The filter is somewhere else.
            (format!("SELECT count(*) FROM (SELECT *, filename AS name FROM {all}) WHERE name LIKE '%2020.%'"), "1 of 5"),
            (format!("WITH t AS (SELECT id, filename AS f FROM {all}), u AS (SELECT * FROM t WHERE id > 5) SELECT max(id) FROM u WHERE split_part(f, '_', -1) < '2022' AND f LIKE '%202%'"), "2 of 5"),
            (format!("SELECT f, n FROM (SELECT filename AS f, count(*) AS n FROM {all} GROUP BY filename) WHERE f LIKE '%2023.%'"), "1 of 5"),
            (format!("SELECT count(*) FROM {all} a JOIN {one} b ON a.id = b.id WHERE a.filename LIKE '%2021.%'"), "1 of 5"),
            (format!("SELECT count(*) FROM {all} a LEFT JOIN {one} b ON a.id = b.id WHERE a.filename LIKE '%2021.%'"), "1 of 5"),
            // Two uses of the same table need different ones.
            (format!("SELECT count(*) FROM {all} WHERE filename LIKE '%2021.%' UNION ALL SELECT count(*) FROM {all} WHERE filename LIKE '%2023.%'"), "2 of 5"),
            (format!("SELECT id FROM {all} WHERE filename = 'nothing'"), "0 of 5"),
            // A view is checked with the first file, also if nothing uses it.
            (format!("CREATE VIEW v AS SELECT *, filename AS f FROM {all}; SELECT count(*) FROM v WHERE f LIKE '%2021.%'"), "1 of 5"),
            (format!("CREATE VIEW v AS SELECT * FROM {all}; SELECT count(*) FROM {all} WHERE filename LIKE '%/{format}_202%'"), "4 of 5"),
        ] {
            // Looking for the columns opens the first one, which isn't broken.
            assert_eq!(opened(&engine, &sql).as_deref(), Some(files), "{sql}");
        }
        for sql in [
            format!("SELECT count(*) FROM {all}"),
            format!("SELECT count(*) FROM {all} WHERE filename LIKE '%2021.%' OR id = 5"),
            format!("SELECT count(*) FROM {one} b LEFT JOIN {all} a ON a.id = b.id WHERE a.filename IS NULL"),
            format!("SELECT count(*) FROM {all} WHERE filename LIKE '%2021.%' UNION ALL SELECT count(*) FROM {all}"),
            format!("CREATE VIEW v AS SELECT filename AS f FROM {all}; SELECT count(*) FROM v"),
        ] {
            // The other formats only notice it if a query needs something of that line.
            assert!(format != "parquet" || engine.query(&sql).is_err(), "{sql} needs all files");
        }
        engine.query(&format!("CREATE VIEW v AS SELECT * FROM {all}; SELECT 1")).unwrap();
    }
}

/// A column of the files comes first, and then there's no other one.
#[test]
fn files_with_such_a_column() {
    let directory = Directory::new("own-file-names");
    let path = |name: &str| directory.0.join(name).display().to_string();
    duckdb(&format!(
        "COPY (SELECT 1 AS a, 'x' AS \"FileName\") TO '{}';\nCOPY (SELECT 2 AS a) TO '{}';\nCOPY (SELECT 3 AS a, 'c' AS filename) TO '{}';\n",
        path("own_1.parquet"), path("mixed_2.parquet"), path("mixed_3.parquet"),
    ));
    let engine = engine();
    let rows = |sql: String| {
        let result = engine.query_with(&sql, &Cancel::new()).unwrap_or_else(|error| panic!("{sql}: {error}"));
        let rows: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect()).collect();
        (result.names, rows)
    };
    let own = path("own_1.parquet");
    assert_eq!(rows(format!("SELECT * FROM '{own}' WHERE filename = 'x'")), (vec!["a".into(), "FileName".into()], vec![vec!["1".into(), "x".into()]]));
    // The first file has no such column, so it's the name for both of them.
    let (mixed, last) = (path("mixed_*.parquet"), path("mixed_3.parquet"));
    assert_eq!(rows(format!("SELECT a, filename FROM '{mixed}' WHERE filename = '{last}'")).1, [["3".to_string(), last.clone()]]);
    assert!(rows(format!("SELECT a FROM '{mixed}' WHERE filename = 'c'")).1.is_empty());
}

/// If a file near the end of a chunk is broken, nobody reads those after it. That must not keep the search for more files waiting.
#[test]
fn a_broken_file_ends_the_search() {
    let directory = Directory::new("ends-search");
    let rows: String = (0..1000).map(|row| format!("{{\"id\": {row}, \"s\": \"x\", \"more\": \"{}\"}}\n", "y".repeat(400))).collect();
    let engine = make_engine(Options { threads: 8, ..Default::default() });
    let path = |i: usize| directory.0.join(format!("{i:03}.json"));
    (0..40).for_each(|i| std::fs::write(path(i), &rows).unwrap());
    for broken in [29, 30] {
        std::fs::write(path(broken), "5").unwrap();
        for _ in 0..40 {
            let error = query_in_time(&engine, &format!("SELECT DISTINCT s FROM '{}/*.json' LIMIT 5", directory.0.display()), 20).unwrap_err().to_string();
            assert!(error.contains(&format!("{broken:03}.json, line 1 ")), "{error}");
        }
        std::fs::write(path(broken), &rows).unwrap();
    }
}

/// With a limit, only the first ones of many files are opened. The others can even be broken.
#[test]
fn a_limit_opens_few_files() {
    let directory = Directory::new("few-files");
    let path = |name: String| directory.0.join(name);
    duckdb(&format!("COPY (SELECT range AS id, 'x' AS s FROM range(100)) TO '{}' (FORMAT parquet)", path("first.parquet".into()).display()));
    let parquet = std::fs::read(path("first.parquet".into())).unwrap();
    for i in 0..200 {
        let rows = |line: &dyn Fn(usize) -> String| (0..100).map(line).collect::<String>().into_bytes();
        std::fs::write(path(format!("{i:03}.csv")), if i < 150 { [b"id,s\n".to_vec(), rows(&|row| format!("{row},x\n"))].concat() } else { b"id\n\"".to_vec() }).unwrap();
        std::fs::write(path(format!("{i:03}.json")), if i < 150 { rows(&|row| format!("{{\"id\": {row}, \"s\": \"x\"}}\n")) } else { b"5".to_vec() }).unwrap();
        std::fs::write(path(format!("part-{i:03}.parquet")), if i < 150 { &parquet[..] } else { b"nothing" }).unwrap();
    }
    for threads in [1, 4] {
        let engine = make_engine(Options { threads, record: true, ..Default::default() });
        for (pattern, first) in [("*.csv", 32), ("*.json", 32), ("part-*.parquet", 1)] {
            let table = format!("'{}'", path(pattern.into()).display());
            for (sql, rows, most) in [
                (format!("SELECT * FROM {table} LIMIT 10"), 10, first),
                (format!("SELECT id, filename FROM {table} WHERE id = 7 LIMIT 1"), 1, first),
                (format!("SELECT s FROM {table} WHERE id >= 50 LIMIT 2000"), 2000, 160),
                (format!("CREATE VIEW v AS SELECT id * 2 AS x FROM {table}; SELECT x FROM v WHERE x > 10 LIMIT 5 OFFSET 20"), 5, first),
            ] {
                let result = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
                assert_eq!(result.rows.len(), rows, "{sql}");
                let note = result.record.iter().find_map(|note| note.text.trim().strip_prefix("read ").map(String::from)).unwrap_or_else(|| panic!("{sql} opens all files"));
                let files: usize = note.split(' ').next().unwrap().parse().unwrap();
                assert!((first..=most).contains(&files), "{sql} reads {files} files");
            }
            for sql in [format!("SELECT count(s) FROM {table}"), format!("SELECT s FROM {table} WHERE id = 1000 LIMIT 1"), format!("SELECT s FROM {table} ORDER BY s LIMIT 1"), format!("SELECT s, count(*) FROM {table} GROUP BY s LIMIT 5"), format!("SELECT DISTINCT s FROM {table} LIMIT 5")] {
                assert!(engine.query(&sql).is_err(), "{sql} needs all files");
            }
        }
    }
}
