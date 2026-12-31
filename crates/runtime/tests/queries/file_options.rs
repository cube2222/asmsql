//! Files with options, such as `read_csv('x.txt', delim = ';')`. All results are compared with DuckDB, unless we differ on purpose.

use crate::{common::*, s3_server::Server};
use runtime::{Engine, LineOptions, Options, QueryResult, S3Options};

/// The names and types of the columns, and all rows, as text.
fn shown(result: &QueryResult) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect();
    rows.sort();
    [vec![result.names.clone()], rows].concat()
}

/// Runs queries over these files in both engines. `~` stands for their folder.
fn same_as_duckdb(name: &str, files: &[(&str, &str)], queries: &[&str]) {
    let directory = Directory::new(name);
    for (file, text) in files {
        let path = directory.0.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let root = directory.0.display().to_string();
    let queries: Vec<String> = queries.iter().map(|query| query.replace('~', &root)).collect();
    let described: Vec<String> = queries.iter().map(|query| format!("SELECT column_name, column_type FROM (DESCRIBE {query})")).collect();
    let expected = expected("SET TimeZone = 'UTC';", &queries).into_iter().zip(results("SET TimeZone = 'UTC';", &described));
    for (query, (rows, columns)) in queries.iter().zip(expected) {
        // Pieces of any size have to give the same.
        for piece in [7, 1 << 20] {
            let engine = Engine::new(Options { lines: LineOptions { piece, ..Default::default() }, ..options() });
            let result = engine.query(query).unwrap_or_else(|error| panic!("{query}: {error}"));
            check_any_order(query, &result, &rows);
            let types = engine.query(&format!("DESCRIBE {query}")).unwrap();
            assert_eq!(cells(&types), columns.clone().unwrap(), "{query}");
        }
    }
}

const SEMICOLONS: &str = "id;name;price\n1;a;2,5\n2;NA;\n3;'x;y';7\n4;-;NA\n5;'it''s';1\n6;'NA';3\n";
const DATES: &str = "day,moment,plain\n02/03/2024,05-01-2024 10:20,2024-05-06\n13/03/2024,06-01-2024 11:20,2024-05-07\n,,\n";
const TITLE: &str = "A title, with \"quotes\nand a second line\n\nid,s\n1,x\n2,y\n";

#[test]
fn csv() {
    let files = [("semi.txt", SEMICOLONS), ("dates.csv", DATES), ("title.csv", TITLE), ("plain.csv", "a,b,c\n1,2.5,x\n2,3.5,\n30,-1,\"q,r\"\n"), ("none.csv", "1,x\n2,y\n"), ("k=1/p.csv", "a\n1\n"), ("k=2/p.csv", "a\n2\n"), ("wide.csv", "1|2|3\n4|5|6\n"), ("inches.csv", "size;b\n\"3;4\n\"5\";6\n7\";8\n")];
    same_as_duckdb("options-csv", &files, &[
        "SELECT * FROM read_csv('~/semi.txt', delim = ';', quote = '''')",
        "SELECT * FROM read_csv('~/semi.txt', sep = ';', quote = '''', nullstr = ['NA', ''])",
        "SELECT id, name FROM read_csv('~/semi.txt', delim = ';', quote = '''', nullstr = ['NA', '-', '3']) WHERE name IS NOT NULL OR id > 3",
        "SELECT name, count(*) AS n FROM read_csv('~/semi.txt', delim := ';', quote := '''', nullstr := '-') GROUP BY name",
        "SELECT day, moment FROM read_csv('~/dates.csv', dateformat = '%d/%m/%Y', timestampformat = '%d-%m-%Y %H:%M')",
        "SELECT day + 1 AS next, date_trunc('hour', moment) AS hour FROM read_csv('~/dates.csv', dateformat = '%d/%m/%Y', timestampformat = '%d-%m-%Y %H:%M') WHERE day > '2024-03-02'",
        "SELECT * FROM read_csv('~/inches.csv', delim = ';', quote = '')",
        "SELECT * FROM read_csv('~/title.csv', skip = 3)",
        "SELECT * FROM read_csv('~/title.csv', skip = 4, header = false)",
        "SELECT * FROM read_csv('~/plain.csv', header = true, all_varchar = true)",
        "SELECT * FROM read_csv('~/plain.csv', types = {'a': 'DOUBLE', 'B': 'DECIMAL(10, 3)'})",
        "SELECT a + 1 AS a, b FROM read_csv('~/plain.csv', types = ['INTEGER', 'VARCHAR'])",
        "SELECT * FROM read_csv('~/plain.csv', dtypes = {'a': 'SMALLINT'}) WHERE a > 1",
        "SELECT * FROM read_csv('~/plain.csv', columns = {'x': 'INTEGER', 'y': 'VARCHAR', 'z': 'VARCHAR'})",
        "SELECT z, x FROM read_csv('~/plain.csv', columns = {'x': 'BIGINT', 'y': 'DOUBLE', 'z': 'VARCHAR'}, header = true)",
        "SELECT * FROM read_csv('~/plain.csv', names = ['x', 'y'])",
        "SELECT * FROM read_csv('~/none.csv', header = false)",
        "SELECT * FROM read_csv('~/none.csv', header = false, names = ['n', 't'])",
        "SELECT a, k, filename LIKE '%k=2%' AS f FROM read_csv('~/*/p.csv', filename = true)",
        "SELECT * EXCLUDE (f) FROM read_csv('~/*/p.csv', filename = 'f') WHERE f LIKE '%k=1/%'",
        "SELECT * FROM read_csv('~/*/p.csv', hive_partitioning = false)",
        "SELECT * FROM read_csv(['~/k=2/p.csv', '~/k=1/p.csv'], hive_partitioning = false)",
        "SELECT * FROM read_csv('~/wide.csv', delim = '|', header = false) t",
        "SELECT t.column0, u.column1 FROM read_csv('~/wide.csv', delim = '|', header = false) t JOIN read_csv('~/wide.csv', delim = '|', header = false) AS u USING (column0)",
        "SELECT read_csv.a FROM read_csv('~/plain.csv')",
        "WITH x AS (FROM read_csv('~/plain.csv', nullstr = '30')) SELECT count(a) AS a, count(*) AS n FROM x",
        "SELECT * FROM read_csv('~/plain.csv', sample_size = -1, auto_detect = true, compression = 'auto')",
    ]);
}

/// Empty values are always null. In DuckDB, they're empty texts if there's a `nullstr`, so a column of numbers becomes one of texts.
#[test]
fn empty_values_are_null() {
    let directory = Directory::new("options-empty");
    let path = directory.0.join("x.csv").display().to_string();
    std::fs::write(&path, "a,b,c\n1,x,\"\"\n,NA,y\nNA,,NA\n").unwrap();
    let result = engine().query(&format!("SELECT a + 1 AS a, b, c FROM read_csv('{path}', nullstr = 'NA')")).unwrap();
    assert_eq!(shown(&result), [["a", "b", "c"], ["2", "x", "NULL"], ["NULL", "NULL", "NULL"], ["NULL", "NULL", "y"]]);
}

/// Dates that are written in the usual way are still dates. In DuckDB, they're timestamps with a time zone then.
#[test]
fn usual_dates_next_to_others() {
    let directory = Directory::new("options-dates");
    let path = directory.0.join("x.csv").display().to_string();
    std::fs::write(&path, DATES).unwrap();
    let source = format!("read_csv('{path}', dateformat = '%d/%m/%Y', timestampformat = '%d-%m-%Y %H:%M')");
    assert_eq!(shown(&engine().query(&format!("DESCRIBE SELECT plain FROM {source}")).unwrap())[1], ["plain", "DATE"]);
    assert_eq!(shown(&engine().query(&format!("SELECT day, plain FROM {source} WHERE plain > day AND plain > '2024-05-06'")).unwrap())[1..], [["2024-03-13", "2024-05-07"]]);
}

#[test]
fn json() {
    let files = [
        ("a.txt", "{\"a\": 1, \"b\": \"x\", \"d\": \"02.03.2024\", \"l\": [1, 2]}\n{\"a\": 2, \"b\": null, \"d\": \"03.03.2024\"}\n{\"a\": null, \"b\": \"5\", \"c\": 2.5, \"l\": []}\n"),
        ("array.txt", "[{\"a\": 1}, {\"a\": 7}]"),
    ];
    same_as_duckdb("options-json", &files, &[
        "SELECT a, b, c FROM read_json('~/a.txt')",
        "SELECT * FROM read_json('~/a.txt', columns = {'a': 'INTEGER', 'b': 'VARCHAR'})",
        "SELECT * FROM read_json('~/a.txt', columns = {'c': 'DOUBLE', 'a': 'BIGINT', 'missing': 'VARCHAR'})",
        "SELECT l, a::VARCHAR || 'x' AS x FROM read_json('~/a.txt', columns = {'l': 'INTEGER[]', 'a': 'VARCHAR'})",
        "SELECT d, a FROM read_json('~/a.txt', columns = {'a': 'TINYINT', 'd': 'DATE'}, dateformat = '%d.%m.%Y')",
        "SELECT a, d FROM read_json('~/a.txt', dateformat = '%d.%m.%Y') WHERE d > DATE '2024-03-02'",
        "SELECT * FROM read_json('~/array.txt', format = 'array')",
        "SELECT * FROM read_ndjson('~/a.txt', columns = {'a': 'DOUBLE'}) WHERE a > 1",
    ]);
}

/// Rows with a value that doesn't fit are only left out if the query needs that value, as in DuckDB.
#[test]
fn ignored_errors() {
    let rows: String = (0..5000).map(|i| format!("{i},{},{},{}\n", if i % 7 == 3 { "x".into() } else { (i * 2).to_string() }, if i % 11 == 5 { "70000" } else { "12" }, if i % 13 == 1 { "soon" } else { "03.02.2024" })).collect();
    let file = format!("a,b,c,d\n{rows}");
    same_as_duckdb("options-errors", &[("errors.csv", &file)], &[
        "SELECT a, b FROM read_csv('~/errors.csv', columns = {'a': 'INTEGER', 'b': 'INTEGER', 'c': 'SMALLINT', 'd': 'VARCHAR'}, ignore_errors = true)",
        "SELECT a FROM read_csv('~/errors.csv', columns = {'a': 'INTEGER', 'b': 'INTEGER', 'c': 'SMALLINT', 'd': 'VARCHAR'}, ignore_errors = true)",
        "SELECT * FROM read_csv('~/errors.csv', columns = {'a': 'INTEGER', 'b': 'BIGINT', 'c': 'SMALLINT', 'd': 'DATE'}, ignore_errors = true, dateformat = '%d.%m.%Y')",
        "SELECT count(*) AS n, sum(b)::BIGINT AS s, max(c) AS c FROM read_csv('~/errors.csv', columns = {'a': 'INTEGER', 'b': 'BIGINT', 'c': 'SMALLINT', 'd': 'VARCHAR'}, ignore_errors = true) WHERE a % 2 = 0",
    ]);
}

#[test]
fn parquet() {
    let directory = Directory::new("options-parquet");
    let root = directory.0.display().to_string();
    duckdb(&format!("COPY (SELECT range AS a, range % 3 AS k FROM range(100)) TO '{root}/t' (FORMAT parquet, PARTITION_BY (k)); COPY (SELECT 5 AS a) TO '{root}/one.dat' (FORMAT parquet);"));
    let queries = [
        format!("SELECT * FROM read_parquet('{root}/one.dat')"),
        format!("SELECT sum(a), k FROM read_parquet('{root}/t/*/*.parquet') GROUP BY k"),
        format!("SELECT count(*) FROM read_parquet('{root}/t/*/*.parquet', hive_partitioning = true, filename = true) WHERE filename LIKE '%k=1%'"),
        format!("SELECT count(*) AS n FROM read_parquet(['{root}/t/k=1/*.parquet', '{root}/one.dat'], hive_partitioning = false)"),
        format!("SELECT max(a) FROM parquet_scan('{root}/t/k=2/*.parquet')"),
    ];
    for (query, rows) in queries.iter().zip(expected("", &queries)) {
        check_any_order(query, &engine().query(query).unwrap(), &rows);
    }
}

#[test]
fn mistakes() {
    let directory = Directory::new("options-mistakes");
    let path = directory.0.join("x.csv").display().to_string();
    std::fs::write(&path, "a,b\n1,x\n2,y\n").unwrap();
    std::fs::write(directory.0.join("y.csv"), "a,b\n1,x\nz,y\n").unwrap();
    std::fs::write(directory.0.join("title.csv"), "title\n\na,b\n1,x\n2,y\nz,1\n").unwrap();
    for (sql, expected) in [
        ("read_csv('~', delimm = ';')", "the option `delimm` of `read_csv`. There are delim, quote, escape, header, skip, names, nullstr,"),
        ("read_parquet('~', delim = ';')", "the option `delim` of `read_parquet`. There are binary_as_string, compression, filename, hive_partitioning, union_by_name"),
        ("read_json('~', header = true)", "the option `header` of `read_json`. There are format, columns, types,"),
        ("read_parquet('~', binary_as_string = false)", "`binary_as_string = false` in `read_parquet`. Bytes are always read as text"),
        ("read_csv('~', columns = {'a': 'INTEGER'}, types = {'b': 'INTEGER'})", "`types = {'b': 'INTEGER'}` in `read_csv`. There can't be `columns` and `types`"),
        ("read_csv('~', skip = 1, sep = lower(';'))", "`sep = lower(';')` in `read_csv`. It has to be a constant"),
        ("read_csv('~', delim = '||')", "`delim = '||'` in `read_csv`. We only support a single byte"),
        ("read_csv('~', escape = '\\')", "it has to be the same as `quote`"),
        ("read_csv('~', header = 5)", "`header = 5` in `read_csv`. It's `true` or `false`"),
        ("read_csv('~', delim = ';', sep = ',')", "`read_csv` with `delim` twice"),
        ("read_csv('~', types = {'c': 'INTEGER'})", "there's no column `c` for the type INTEGER. The files have a, b"),
        ("read_csv('~', types = {'a': 'NUMBERS'})", "the type NUMBERS"),
        ("read_csv('~', types = {'a': 'BIGINT[]'})", "casting VARCHAR to BIGINT[]"),
        ("read_csv('~', dateformat = '%Q')", "%Q"),
        ("read_csv('~', union_by_name = 5)", "`union_by_name = 5` in `read_csv`. It's `true` or `false`"),
        ("read_csv(5)", "There has to be a path or a list of paths"),
        ("read_csv()", "`read_csv` without a path"),
        ("read_csv('~', 'y.csv')", "Several of them are a list"),
        ("read_csv('~.missing')", "x.csv.missing`"),
        ("read_csv(['~', '~.missing'])", "there is no file `"),
        ("read_csv('~', types = {'b': 'INTEGER'}, header = true)", "x.csv, line 2 (byte 6): column `b`"),
        ("read_csv('#/title.csv', skip = 2, sample_size = 1)", "title.csv, line 6 (byte 19): column `a` only has whole numbers"),
    ] {
        let sql = format!("SELECT * FROM {}", sql.replace('~', &path).replace('#', &directory.0.display().to_string()));
        let error = engine().query(&sql).map(|result| shown(&result)).unwrap_err().to_string();
        assert!(error.contains(expected), "{sql}: {error}");
    }
}

/// The same with many files on S3, where a query starts with the first ones.
#[test]
fn many_files() {
    let files = (0..300).map(|i| (format!("logs/{i:04}.txt"), format!("title {i}\nid;v\n{i};{}\n{};NA\n", i * 2, i + 1000).into_bytes()));
    let server = Server::start(files, 50);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, ..Default::default() };
    let engine = Engine::new(Options { s3, ..options() });
    let source = "read_csv('s3://bucket/logs/*.txt', delim = ';', nullstr = 'NA', skip = 1, filename = true)";
    for (sql, expected) in [
        (format!("SELECT count(*), count(v), sum(v), max(id) FROM {source}"), "600 300 89700 1299"),
        (format!("SELECT count(*), min(id) FROM {source} WHERE filename LIKE '%/029%.txt'"), "20 290"),
        (format!("SELECT count(*) FROM (SELECT * FROM {source} LIMIT 70)"), "70"),
        ("SELECT count(*), sum(id) FROM read_csv(['s3://bucket/logs/000*.txt', 's3://bucket/logs/0299.txt'], delim = ';', skip = 1)".into(), "22 11688"),
    ] {
        assert_eq!(shown(&engine.query(&sql).unwrap())[1].join(" "), expected, "{sql}");
    }
    let sql = "SELECT count(*) FROM read_csv(['s3://bucket/logs/000*.txt', 's3://bucket/nothing/*.txt', 's3://bucket/logs/0299.txt'], delim = ';', skip = 1)";
    let error = engine.query(sql).unwrap_err().to_string();
    assert!(error.contains("there are no files like `s3://bucket/nothing/*.txt`"), "{error}");
}

/// A list can have files on S3 and on this machine.
#[test]
fn files_from_everywhere() {
    let directory = Directory::new("options-everywhere");
    let root = directory.0.display().to_string();
    duckdb(&format!("COPY (SELECT range AS a FROM range(10)) TO '{root}/a.parquet' (FORMAT parquet); COPY (SELECT range AS a FROM range(10, 30)) TO '{root}/b.parquet' (FORMAT parquet); COPY (SELECT 5 AS a) TO '{root}/c.csv';"));
    let files = [("b.parquet", "b.parquet"), ("d.csv", "c.csv")].map(|(name, file)| (name.to_string(), std::fs::read(directory.0.join(file)).unwrap()));
    let server = Server::start(files, 50);
    let s3 = S3Options { endpoint: Some(server.url.clone()), region: Some("here".into()), sign: false, ..Default::default() };
    for (source, expected) in [
        (format!("read_parquet(['s3://bucket/b.parquet', '{root}/a.parquet'])"), [30, 435]),
        (format!("read_parquet(['{root}/a.parquet', 's3://bucket/b.parquet', '{root}/a.parquet'])"), [40, 480]),
        (format!("read_csv(['{root}/c.csv', 's3://bucket/d.csv'])"), [2, 10]),
    ] {
        let engine = Engine::new(Options { s3: s3.clone(), ..options() });
        assert_eq!(rows(&engine.query(&format!("SELECT count(*), sum(a) FROM {source}")).unwrap()), [expected.map(Some)], "{source}");
        assert_eq!(rows(&engine.query(&format!("SELECT count(*) FROM (SELECT * FROM {source})")).unwrap()), [[Some(expected[0])]], "{source}");
    }
}

/// Linux keeps the files in `/dev/shm` in memory. They're normal ones, so they're read again once they've changed.
#[test]
#[cfg(target_os = "linux")]
fn files_in_shared_memory() {
    let path = format!("/dev/shm/options-changed-{}.csv", std::process::id());
    let engine = engine();
    let sums = [1, 2].map(|number| {
        std::fs::write(&path, format!("a\n{number}\n")).unwrap();
        rows(&engine.query(&format!("SELECT sum(a) FROM '{path}'")).unwrap())
    });
    std::fs::remove_file(&path).unwrap();
    assert_eq!(sums, [[[Some(1)]], [[Some(2)]]]);
}

/// What comes out of a pipe can only be read once, also if a query uses it twice, or several do. Its first bytes say what it is.
#[test]
fn pipes() {
    let directory = Directory::new("options-pipes");
    let pipe = |name: &str, bytes: Vec<u8>| {
        let path = directory.0.join(name).display().to_string();
        assert!(std::process::Command::new("mkfifo").arg(&path).status().unwrap().success());
        let to = path.clone();
        (path, std::thread::spawn(move || std::fs::write(to, bytes).unwrap()))
    };
    let csv: String = "a,b\n".to_string() + &(0..50_000).map(|i| format!("{i},text {i}\n")).collect::<String>();
    let parquet = directory.0.join("x.parquet").display().to_string();
    duckdb(&format!("COPY (SELECT range AS a FROM range(50000)) TO '{parquet}' (FORMAT parquet)"));
    let files = [
        ("p.csv", csv.clone().into_bytes()),
        ("csv", csv.clone().into_bytes()),
        ("gzip", crate::lines::compressed(csv.as_bytes(), true, 1)),
        ("json", (0..50_000).map(|i| format!("{{\"a\": {i}}}\n")).collect::<String>().into_bytes()),
        ("parquet", std::fs::read(&parquet).unwrap()),
    ];
    for (name, bytes) in files {
        let engine = engine();
        let (path, writer) = pipe(name, bytes);
        let count = |sql: &str| rows(&engine.query(&sql.replace('~', &path)).unwrap());
        assert_eq!(count("SELECT count(*), sum(a) FROM '~'"), [[Some(50_000), Some(1_249_975_000)]], "{name}");
        writer.join().unwrap();
        assert_eq!(count("SELECT count(*) FROM '~' x JOIN '~' y ON x.a = y.a + 1"), [[Some(49_999)]], "{name}");
    }
    let (path, writer) = pipe("options", b"a;b\n1;2\n".to_vec());
    assert_eq!(rows(&engine().query(&format!("SELECT b FROM read_csv('{path}', delim = ';')")).unwrap()), [[Some(2)]]);
    writer.join().unwrap();
    // It counts towards the memory of a query.
    let (path, writer) = pipe("large", csv.into_bytes());
    let small = Engine::new(Options { query_memory: 100 << 10, ..options() });
    let error = small.query(&format!("SELECT count(*) FROM '{path}'")).unwrap_err().to_string();
    assert!(error.contains("memory"), "{error}");
    // Nobody reads the rest of it.
    _ = writer.join();
}
