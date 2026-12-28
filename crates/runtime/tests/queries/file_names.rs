//! The column `filename` of tables that are made of files, also for filters that keep some files closed.

use crate::common::{Directory, check, duckdb, expected};
use runtime::{Cancel, Engine, Options};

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
    Engine::new(Options { threads: 3, record: true, ..Options::default() })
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
            format!("SELECT count(*), sum(x) FROM {all} WHERE filename LIKE '%2021%'"),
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

/// The broken files are only opened if something needs them.
#[test]
fn other_files_stay_closed() {
    let directory = files("closed-files");
    let engine = engine();
    for format in ["parquet", "csv", "json"] {
        let all = format!("'{}/{format}_*.{format}'", directory.0.display());
        let one = format!("'{}/{format}_2021.{format}'", directory.0.display());
        for (sql, files) in [
            (format!("SELECT count(*) FROM {all} WHERE filename LIKE '%_202%'"), "4 of 5"),
            (format!("SELECT sum(x) FROM {all} AS t WHERE t.filename = {one} AND x > 3"), "1 of 5"),
            (format!("SELECT sum(x) FROM {all} WHERE split_part(filename, '_', -1) < '2022'"), "2 of 5"),
            (format!("SELECT sum(x) FROM {all} WHERE filename ~ '202[13]' AND filename NOT LIKE '%2023%'"), "1 of 5"),
            // The filter is somewhere else.
            (format!("SELECT count(*) FROM (SELECT *, filename AS name FROM {all}) WHERE name LIKE '%2020%'"), "1 of 5"),
            (format!("WITH t AS (SELECT id, filename AS f FROM {all}), u AS (SELECT * FROM t WHERE id > 5) SELECT max(id) FROM u WHERE split_part(f, '_', -1) < '2022' AND f LIKE '%202%'"), "2 of 5"),
            (format!("SELECT f, n FROM (SELECT filename AS f, count(*) AS n FROM {all} GROUP BY filename) WHERE f LIKE '%2023%'"), "1 of 5"),
            (format!("SELECT count(*) FROM {all} a JOIN {one} b ON a.id = b.id WHERE a.filename LIKE '%2021%'"), "1 of 5"),
            (format!("SELECT count(*) FROM {all} a LEFT JOIN {one} b ON a.id = b.id WHERE a.filename LIKE '%2021%'"), "1 of 5"),
            // Two uses of the same table need different ones.
            (format!("SELECT count(*) FROM {all} WHERE filename LIKE '%2021%' UNION ALL SELECT count(*) FROM {all} WHERE filename LIKE '%2023%'"), "2 of 5"),
            (format!("SELECT id FROM {all} WHERE filename = 'nothing'"), "0 of 5"),
            // A view is checked with the first file, also if nothing uses it.
            (format!("CREATE VIEW v AS SELECT *, filename AS f FROM {all}; SELECT count(*) FROM v WHERE f LIKE '%2021%'"), "1 of 5"),
            (format!("CREATE VIEW v AS SELECT * FROM {all}; SELECT count(*) FROM {all} WHERE filename LIKE '%_202%'"), "4 of 5"),
        ] {
            // Looking for the columns opens the first one, which isn't broken.
            assert_eq!(opened(&engine, &sql).as_deref(), Some(files), "{sql}");
        }
        for sql in [
            format!("SELECT count(*) FROM {all}"),
            format!("SELECT count(*) FROM {all} WHERE filename LIKE '%2021%' OR id = 5"),
            format!("SELECT count(*) FROM {one} b LEFT JOIN {all} a ON a.id = b.id WHERE a.filename IS NULL"),
            format!("SELECT count(*) FROM {all} WHERE filename LIKE '%2021%' UNION ALL SELECT count(*) FROM {all}"),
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
