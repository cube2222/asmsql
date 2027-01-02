//! `COPY ... TO`: the files that it writes, compared with the results of the same queries, and read again by us and by DuckDB.

use crate::{
    common::*,
    conveniences::check_errors_of,
    memory::table,
    random_columns::random_small_column,
};
use runtime::{Cancel, CopyOptions, Engine, Error, MemoryColumn, MemoryTable, Options, QueryResult, Type, Value};
use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::Command,
};

/// How a CSV file should look.
struct Style {
    delimiter: u8,
    quote: u8,
    null: &'static str,
    has_header: bool,
}

impl Style {
    fn options(&self) -> String {
        let Style { delimiter, quote, null, has_header } = self;
        let character = |byte: u8| if byte == b'\'' { "''".into() } else { (byte as char).to_string() };
        format!("(FORMAT csv, DELIMITER '{}', QUOTE '{}', NULL '{null}', HEADER {has_header})", character(*delimiter), character(*quote))
    }

    fn field(&self, bytes: &[u8]) -> Vec<u8> {
        if !bytes.is_empty() && bytes != self.null.as_bytes() && !bytes.iter().any(|byte| [self.delimiter, self.quote, b'\n', b'\r'].contains(byte)) {
            return bytes.to_vec();
        }
        let inside = bytes.iter().flat_map(|byte| if *byte == self.quote { vec![*byte; 2] } else { vec![*byte] });
        [self.quote].into_iter().chain(inside).chain([self.quote]).collect()
    }

    /// The lines of the file that a result should become.
    fn lines(&self, result: &QueryResult) -> Vec<Vec<u8>> {
        let line = |fields: Vec<Vec<u8>>| [fields.join(&self.delimiter), b"\n".to_vec()].concat();
        let field = |value: Option<Value>| match value {
            None => self.null.as_bytes().to_vec(),
            Some(Value::Text(bytes)) => self.field(bytes),
            Some(value) => self.field(value.to_string().as_bytes()),
        };
        let header = self.has_header.then(|| line(result.names.iter().map(|name| self.field(name.as_bytes())).collect()));
        header.into_iter().chain(result.rows.iter().map(|row| line(row.map(field).collect()))).collect()
    }
}

/// Runs `COPY`, and returns the file and how many rows it had.
fn copied(engine: &Engine, sql: &str, path: &Path, options: &str) -> (Vec<u8>, usize) {
    let statement = format!("COPY ({sql}) TO '{}' {options}", path.display());
    let result = engine.query(&statement).unwrap_or_else(|error| panic!("{statement}: {error}"));
    assert_eq!(result.names, ["count"]);
    let count = rows(&result)[0][0].unwrap() as usize;
    (fs::read(path).unwrap(), count)
}

/// Where the names of files that aren't there anymore would be.
fn files_in(directory: &Directory) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(&directory.0).unwrap().map(|file| file.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

fn small_engine() -> Engine {
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![
        ("a".into(), MemoryColumn::int64(&[1, 2, 3])),
        ("s".into(), MemoryColumn::text(&[Some("x"), None, Some("")])),
    ]));
    engine
}

#[test]
fn csv() {
    let (engine, directory) = (small_engine(), Directory::new("copy-csv"));
    let check = |sql: &str, options: &str, expected: &str| {
        let (file, _) = copied(&engine, sql, &directory.0.join("file.csv"), options);
        assert_eq!(String::from_utf8(file).unwrap(), expected, "{sql} {options}");
    };
    check("SELECT * FROM t", "", "a,s\n1,x\n2,\n3,\"\"\n");
    check("SELECT s FROM t", "(NULL 'x')", "s\n\"x\"\nx\n\"\"\n");
    check("SELECT * FROM t", "WITH (HEADER false, DELIMITER ';')", "1;x\n2;\n3;\"\"\n");
    check("SELECT * FROM t WHERE a > 5", "", "a,s\n");
    check("SELECT * FROM t WHERE a > 5", "(HEADER 0)", "");
    check("SELECT * FROM t LIMIT 0", "", "a,s\n");
    check("SELECT 1 AS \"a,b\", 2 AS a, 3 AS A, 4 AS a_1, 5 AS \"x\"\"y\"", "", "\"a,b\",a,A_2,a_1,\"x\"\"y\"\n1,2,3,4,5\n");
    // Quotes, delimiters and line breaks, also in short texts and in long ones.
    check(
        "SELECT * FROM (VALUES ('a,b'), ('say \"a\"'), ('\"'), (' a '), ('1\n2'), ('\r'), ('a longer text without anything'), ('a longer text, with a comma'), ('ä€😀')) v(s)",
        "(HEADER off)",
        "\"a,b\"\n\"say \"\"a\"\"\"\n\"\"\"\"\n a \n\"1\n2\"\n\"\r\"\na longer text without anything\n\"a longer text, with a comma\"\nä€😀\n",
    );
    check("SELECT 'it''s' AS a, 'a|b' AS b, '\"' AS c", "(QUOTE '''', DELIMITER '|')", "a|b|c\n'it''s'|'a|b'|\"\n");
    // All types.
    check(
        "SELECT NULL AS n, true AS b, 1.50 AS d, 'nan'::DOUBLE AS f, 1e20::DOUBLE AS e, DATE '2024-01-02' AS a, TIMESTAMP '2024-01-02 03:04:05.5' AS t, TIMESTAMPTZ '2024-01-02 03:04:05+00' AS z, TIME '10:20:30' AS h",
        "",
        "n,b,d,f,e,a,t,z,h\n,true,1.50,nan,1e+20,2024-01-02,2024-01-02 03:04:05.5,2024-01-02 03:04:05+00,10:20:30\n",
    );
    check("SELECT INTERVAL '1 day 2 hours' AS i, [1, NULL] AS l, ['a b', 'c,d', ''] AS m, '{\"a\": 1}'::JSON AS j, 12345678901234567::DECIMAL(30, 2) AS d", "(HEADER false)", "1 day 02:00:00,\"[1, NULL]\",\"[a b, 'c,d', '']\",\"{\"\"a\"\": 1}\",12345678901234567.00\n");
    // Values other than texts, if they have a delimiter or are the same as null.
    check("SELECT 1.5 AS d, -5 AS i, true AS b, DATE '2024-01-02' AS a, NULL AS n", "(DELIMITER '-', NULL 'true')", "d-i-b-a-n\n1.5-\"-5\"-\"true\"-\"2024-01-02\"-true\n");
    check("SELECT 5 AS a, 50 AS b, NULL AS c", "(DELIMITER ' ', NULL '5')", "a b c\n\"5\" 50 5\n");
    // Orders, groups, and queries that are made of several parts.
    check("SELECT a FROM t ORDER BY a DESC", "", "a\n3\n2\n1\n");
    check("SELECT a, s FROM t ORDER BY a DESC LIMIT 1 OFFSET 1", "", "a,s\n2,\n");
    check("SELECT a FROM t LIMIT 1 OFFSET 1", "", "a\n2\n");
    check("SELECT count(*) AS n, max(s) AS s FROM t", "", "n,s\n3,x\n");
    check("SELECT s IS NULL AS x, count(*) AS n FROM t GROUP BY x ORDER BY n", "", "x,n\ntrue,1\nfalse,2\n");
    check("SELECT a, (SELECT max(a) FROM t) AS m FROM t WHERE a < (SELECT avg(a) FROM t)", "", "a,m\n1,3\n");
    check("WITH RECURSIVE r AS (SELECT 1 AS i UNION ALL SELECT i + 1 FROM r WHERE i < 3) SELECT i FROM r ORDER BY i", "", "i\n1\n2\n3\n");
    check("VALUES (1, 'a'), (2, 'b')", "", "col0,col1\n1,a\n2,b\n");
}

#[test]
fn json() {
    let (mut engine, directory) = (small_engine(), Directory::new("copy-json"));
    let broken = "{ \"a\":\n 1,\r\n\"b\": \"x\\n\" }";
    engine.add("j", MemoryTable::new(vec![("j".into(), MemoryColumn::text_as(Type::Json, &[Some(broken), None, Some("[1, 2]")]))]));
    let check = |sql: &str, expected: &str| {
        let (file, _) = copied(&engine, sql, &directory.0.join("file.json"), "");
        assert_eq!(String::from_utf8(file).unwrap(), expected, "{sql}");
    };
    check("SELECT * FROM t", "{\"a\":1,\"s\":\"x\"}\n{\"a\":2,\"s\":null}\n{\"a\":3,\"s\":\"\"}\n");
    check("SELECT * FROM t WHERE a > 5", "");
    check("SELECT 1 AS \"a \"\"b\"\"\", 'x\ny\t\"\\' AS a, 2 AS a", "{\"a \\\"b\\\"\":1,\"a\":\"x\\ny\\t\\\"\\\\\",\"a_1\":2}\n");
    check(
        "SELECT NULL AS n, true AS b, 1.50 AS d, 'nan'::DOUBLE AS f, '-inf'::REAL AS g, 1e20::DOUBLE AS e, DATE '2024-01-02' AS a, TIMESTAMP '2024-01-02 03:04:05.5' AS t, INTERVAL '1 day 2 hours' AS i, 12345678901234567::DECIMAL(30, 2) AS l",
        "{\"n\":null,\"b\":true,\"d\":1.50,\"f\":null,\"g\":null,\"e\":1e+20,\"a\":\"2024-01-02\",\"t\":\"2024-01-02 03:04:05.5\",\"i\":\"1 day 02:00:00\",\"l\":12345678901234567.00}\n",
    );
    check("SELECT [1, NULL] AS a, [['a\"', NULL], []] AS b", "{\"a\":[1,null],\"b\":[[\"a\\\"\",null],[]]}\n");
    // A row always is a single line.
    check("SELECT j, [j] AS l, j->'b' AS b FROM j", "{\"j\":{ \"a\":  1,\r \"b\": \"x\\n\" },\"l\":[{ \"a\":  1,\r \"b\": \"x\\n\" }],\"b\":\"x\\n\"}\n{\"j\":null,\"l\":[null],\"b\":null}\n{\"j\":[1, 2],\"l\":[[1, 2]],\"b\":null}\n");
    check("SELECT s, count(*) AS n FROM t GROUP BY s ORDER BY s", "{\"s\":\"\",\"n\":1}\n{\"s\":\"x\",\"n\":1}\n{\"s\":null,\"n\":1}\n");
    check_errors_of(&engine, &[("COPY t TO 'x.json' (HEADER)", "the option `HEADER` for JSON files")]);
}

/// What can be before `TO` and after it.
#[test]
fn statements() {
    let (engine, directory) = (small_engine(), Directory::new("copy-statements"));
    let folder = directory.0.display();
    let results = |sql: &str| {
        let mut all = vec![];
        let sql = sql.replace("{}", &folder.to_string());
        engine.run_all(&sql, &Cancel::new(), |result| all.push(result)).unwrap_or_else(|error| panic!("{sql}: {error}"));
        all.iter().map(|result| result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join(", ")).collect::<Vec<_>>()
    };
    let file = |name: &str| fs::read_to_string(directory.0.join(name)).unwrap();
    assert_eq!(results("COPY t TO '{}/a.csv'"), ["3"]);
    assert_eq!(file("a.csv"), "a,s\n1,x\n2,\n3,\"\"\n");
    assert_eq!(results("copy t (s, a) to '{}/a.tsv' with (header)"), ["3"]);
    assert_eq!(file("a.tsv"), "s\ta\nx\t1\n\t2\n\"\"\t3\n");
    assert_eq!(results("COPY (FROM t SELECT max(a) AS m) TO '{}/b.txt' (FORMAT 'csv')"), ["1"]);
    assert_eq!(file("b.txt"), "m\n3\n");
    // Views, and files that an earlier statement has written.
    assert_eq!(results("CREATE VIEW v AS SELECT a + 1 AS b FROM t; COPY v TO '{}/c.csv'; SELECT sum(b) FROM '{}/c.csv'"), ["3", "9"]);
    assert_eq!(results("SELECT count(*) FROM '{}/c.csv'; COPY (SELECT * FROM '{}/c.csv' WHERE b > 2) TO '{}/c.csv'; SELECT count(*), sum(b) FROM '{}/c.csv'"), ["3", "2", "2 7"]);
    assert_eq!(results("COPY '{}/c.csv' TO '{}/d.csv' (DELIMITER '|'); COPY '{}/c.csv' (b) TO '{}/e.csv'; SELECT count(*) FROM '{}/[cde].csv'"), ["2", "2", "6"]);
    assert_eq!(files_in(&directory), ["a.csv", "a.tsv", "b.txt", "c.csv", "d.csv", "e.csv"]);

    let plan = results("EXPLAIN COPY (SELECT a FROM t WHERE a > 1 ORDER BY a) TO '{}/none.csv' (DELIMITER '\\t')").remove(0);
    assert!(plan.contains(&format!("write the rows to {folder}/none.csv as CSV with a tab between the values, and a header,   sort by a,     read t")), "{plan}");
    let ran = results("EXPLAIN ANALYZE COPY (SELECT a FROM t WHERE a > 1) TO '{}/f.csv'").remove(0);
    assert!(ran.contains("and 2 rows") && ran.contains("wrote 2 rows"), "{ran}");
    assert_eq!(file("f.csv"), "a\n2\n3\n");
    // Which columns there are is only known once a part of it has run.
    assert_eq!(results("COPY (PIVOT (SELECT a, s || 'y' AS s, a % 2 AS odd FROM t) ON s USING max(a) ORDER BY odd) TO '{}/g.csv'"), ["2"]);
    assert_eq!(file("g.csv"), "odd,xy,y\n0,,\n1,1,3\n");
    assert!(!files_in(&directory).contains(&"none.csv".into()));
}

#[test]
fn mistakes() {
    let directory = Directory::new("copy-mistakes");
    let folder = directory.0.display().to_string();
    fs::create_dir(directory.0.join("folder.csv")).unwrap();
    fs::write(directory.0.join("old.csv"), "old\n1\n").unwrap();
    fs::write(directory.0.join("protected.csv"), "old\n1\n").unwrap();
    fs::set_permissions(directory.0.join("protected.csv"), fs::Permissions::from_mode(0o444)).unwrap();
    let mistakes = [
        ("COPY t TO '{}/x.abc'", "its ending doesn't say which format"),
        ("COPY t TO '{}/x'", "its ending doesn't say which format"),
        ("COPY t TO '{}/x.csv' (FORMAT xml)", "writing files with the format `xml`"),
        ("COPY t TO '{}/x.csv' (COLOR 'red')", "the option `COLOR` for CSV files"),
        ("COPY t TO '{}/x.csv' (HEADER maybe)", "`maybe` for the option `HEADER`"),
        ("COPY t TO '{}/x.csv' (DELIMITER ';;')", "a single ASCII character"),
        ("COPY t TO '{}/x.csv' (DELIMITER 'ä')", "a single ASCII character"),
        ("COPY t TO '{}/x.csv' (DELIMITER)", "the option `DELIMITER` without a value"),
        ("COPY t TO '{}/x.csv' (DELIMITER ',', DELIMITER ';')", "the option `DELIMITER` twice"),
        ("COPY t TO '{}/x.csv' (DELIMITER '\"')", "the same character"),
        ("COPY t TO '{}/x.csv' (NULL 'a,b')", "in the option `NULL`"),
        ("COPY t TO '{}/x.csv' HEADER", "in place of options in brackets"),
        ("COPY t TO '{}/x.csv' (HEADER) more", "in place of the end"),
        ("COPY t TO x", "in place of the name of a file in quotes"),
        ("COPY t", "and then `TO` and a file"),
        ("COPY TO '{}/x.csv'", "in place of a query"),
        ("COPY SELECT a FROM t TO '{}/x.csv'", "without brackets"),
        ("COPY t FROM '{}/x.csv'", "nothing is stored"),
        ("COPY nothing TO '{}/x.csv'", "`nothing`"),
        ("COPY (SELECT b FROM t) TO '{}/x.csv'", "`b`"),
        ("COPY t TO '{}/missing/x.csv'", "No such file or directory"),
        ("COPY t TO '{}/folder.csv'", "directory"),
        ("DESCRIBE COPY t TO '{}/x.csv'", ""),
        // An error in a row leaves the old file as it was.
        ("COPY (SELECT 1 // (a - 3) AS x FROM t) TO '{}/old.csv'", "divided by 0"),
        ("COPY (SELECT 1 // (a - 3) AS x FROM t ORDER BY x) TO '{}/old.csv'", "divided by 0"),
        ("COPY (SELECT 1 // (a - 3) AS x FROM t) TO '{}/x.csv'", "divided by 0"),
        ("COPY t TO '/dev/full' (FORMAT csv)", "No space left on device"),
    ];
    let mistakes: Vec<(String, &str)> = mistakes.iter().map(|(sql, error)| (sql.replace("{}", &folder), *error)).collect();
    check_errors_of(&small_engine(), &mistakes.iter().map(|(sql, error)| (&sql[..], *error)).collect::<Vec<_>>());
    if fs::OpenOptions::new().write(true).open(directory.0.join("protected.csv")).is_err() {
        check_errors_of(&small_engine(), &[(&format!("COPY t TO '{folder}/protected.csv'"), "Permission denied")]);
    }
    // Nothing is left of them.
    assert_eq!(files_in(&directory), ["folder.csv", "old.csv", "protected.csv"]);
    for name in ["old.csv", "protected.csv"] {
        assert_eq!(fs::read_to_string(directory.0.join(name)).unwrap(), "old\n1\n");
    }
}

/// What happens to a file that was there before.
#[test]
fn replacing_files() {
    let (engine, directory) = (small_engine(), Directory::new("copy-replacing"));
    let [file, link] = ["file.csv", "link.csv"].map(|name| directory.0.join(name));
    fs::write(&file, "a\n1\n1\n2\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
    std::os::unix::fs::symlink("file.csv", &link).unwrap();
    // A query can read what it replaces, and a link stays one.
    let (new, count) = copied(&engine, &format!("SELECT DISTINCT a FROM '{}' ORDER BY a", link.display()), &link, "");
    assert_eq!((&new[..], count), (&b"a\n1\n2\n"[..], 2));
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read(&file).unwrap(), new);
    assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(files_in(&directory), ["file.csv", "link.csv"]);
}

/// What was forced to the disk: paths of files, and folders with what's in them at that time.
#[cfg(target_os = "linux")]
static FORCED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(vec![]);

/// Takes the place of the one in the C library for this whole program, because nobody can see from outside what's on the disk.
#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "C" fn fsync(file: i32) -> i32 {
    let path = fs::read_link(format!("/proc/self/fd/{file}")).unwrap();
    let mut text = path.display().to_string();
    if path.is_dir() {
        let mut names: Vec<String> = fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        text = format!("{text} with {}", names.join(" "));
    }
    FORCED.lock().unwrap().push(text);
    unsafe { libc::syscall(libc::SYS_fsync, file) as i32 }
}

/// If a file replaces another one, the disk gets all of it before the name, and then the name. Otherwise, a power failure could leave neither of the two.
#[test]
#[cfg(target_os = "linux")]
fn waiting_for_the_disk() {
    let (engine, directory) = (small_engine(), Directory::new("copy-disk"));
    let root = format!("{}", fs::canonicalize(&directory.0).unwrap().display());
    // What's forced to the disk for this statement, where new files have another name until they're complete.
    let forced = |name: &str, options: &str| {
        engine.query(&format!("COPY (SELECT i % 2 AS k, i FROM generate_series(1, 10) AS t(i)) TO '{}' {options}", directory.0.join(name).display())).unwrap();
        let mut all = FORCED.lock().unwrap();
        let own = all.extract_if(.., |text| text.starts_with(&root)).map(|text| {
            let text = text[root.len()..].to_string();
            text.find(".asmsql-").map_or(text.clone(), |at| format!("{}NEW{}", &text[..at], &text[text.find(".unfinished").unwrap() + 11..]))
        });
        own.collect::<Vec<String>>()
    };
    let nothing: [&str; 0] = [];
    assert_eq!(forced("file.csv", ""), nothing);
    assert_eq!(forced("file.csv", ""), ["/NEW", " with file.csv"]);
    // In a folder, each file that replaces another one.
    let options = "(FORMAT csv, PARTITION_BY (k), OVERWRITE_OR_IGNORE)";
    assert_eq!(forced("folder", options), nothing);
    fs::remove_file(directory.0.join("folder/k=1/data_0.csv")).unwrap();
    assert_eq!(forced("folder", options), ["/folder/NEW/k=0/data_0.csv", "/folder/k=0 with data_0.csv"]);
}

/// Otherwise, grouping the rows of a file that comes from another grouping would take far too long.
#[test]
fn groups_have_another_order_each_time() {
    let (engine, directory) = (engine(), Directory::new("copy-groups"));
    let path = directory.0.join("file.csv");
    let copy = |sql: &str| {
        // Files know when they have changed, but only down to a few milliseconds.
        std::thread::sleep(std::time::Duration::from_millis(20));
        copied(&engine, &sql.replace("{}", &path.display().to_string()), &path, "").0
    };
    let first = copy("SELECT 'k' || range % 50000 AS a FROM range(100000) GROUP BY a");
    let second = copy("SELECT DISTINCT a FROM '{}'");
    let third = copy("SELECT DISTINCT a FROM '{}'");
    let as_a_result: String = engine.query(&format!("SELECT DISTINCT a FROM '{}'", path.display())).unwrap().rows.iter().map(|mut row| format!("{}\n", row.next().unwrap().unwrap())).collect();
    let all = [&first, &second, &third, as_a_result.as_bytes()].map(|file| file.split(|byte| *byte == b'\n').skip(1).take(100).map(<[u8]>::to_vec).collect::<Vec<_>>());
    for (number, file) in all.iter().enumerate() {
        assert!(all[..number].iter().all(|other| other != file), "{number} is the same as an earlier one");
    }
    assert!([first, second].iter().all(|file| file.len() == third.len()));
}

/// They can't be replaced, and nothing that was written can be taken back.
#[test]
fn pipes() {
    let directory = Directory::new("copy-pipes");
    let mut engine = make_engine(Options { copy: CopyOptions { block: 1, piece: 1, compressed: 1, waiting: 0, ..Default::default() }, ..options() });
    let numbers: Vec<i64> = (0..100_000).collect();
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&numbers))]));
    engine.add("u", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&numbers[..99_990]))]));
    let copy = |name: &str, sql: &str| {
        // Each one needs its own. While another test starts a process, that can have an earlier reader for a moment, so a query could be done before its own one is there.
        let path = directory.0.join(name);
        assert!(Command::new("mkfifo").arg(&path).status().unwrap().success());
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut text = String::new();
                fs::File::open(&path).unwrap().read_to_string(&mut text).unwrap();
                text
            });
            let result = engine.query(&format!("COPY ({sql}) TO '{}' (FORMAT csv, HEADER false)", path.display())).map(|result| rows(&result)[0][0].unwrap());
            (reader.join().unwrap(), result)
        })
    };
    let all: String = numbers.iter().map(|number| format!("{number}\n")).collect();
    let (text, count) = copy("all", "SELECT a FROM t");
    assert!(text == all && count.unwrap() == 100_000);
    // This first runs in a way that fails, because only the join rules out the last rows.
    let (text, count) = copy("twice", "SELECT t.a // t.a + t.a - 1 AS a FROM t JOIN u ON t.a = u.a WHERE t.a > 0 AND 100 // (99995 - t.a) >= 0");
    let mut found: Vec<i64> = text.lines().map(|line| line.parse().unwrap()).collect();
    found.sort();
    assert!(found == numbers[1..99_990] && count.unwrap() == 99_989);
    let (text, count) = copy("fails", "SELECT 1 // (a - 99999) AS a FROM t");
    assert!(text.is_empty() && count.unwrap_err().to_string().contains("divided by 0"));
}

/// A query that's cancelled while a thread waits for others.
#[test]
fn cancelling() {
    let directory = Directory::new("copy-cancelling");
    let mut engine = make_engine(Options { copy: CopyOptions { block: 100, waiting: 1000, ..Default::default() }, ..options() });
    engine.add("t", MemoryTable::new(vec![("a".into(), MemoryColumn::int64(&(0..1_000_000).collect::<Vec<_>>()))]));
    for micros in [0, 10, 100, 1000, 5000, 20_000] {
        let cancel = Cancel::new();
        std::thread::scope(|scope| {
            let running = scope.spawn(|| engine.query_with(&format!("COPY (SELECT x.a, y.a AS b FROM t x, t y) TO '{}/x.csv'", directory.0.display()), &cancel));
            std::thread::sleep(std::time::Duration::from_micros(micros));
            cancel.cancel();
            assert!(matches!(running.join().unwrap(), Err(Error::Cancelled)));
        });
        assert!(files_in(&directory).is_empty());
    }
}

/// Sorted rows are packed, and only become a result part by part. As a whole, that would take more memory.
#[test]
fn sorted_rows_never_are_there_as_a_whole() {
    const ROWS: usize = 3_000_000;
    let directory = Directory::new("copy-sorted");
    let path = directory.0.join("file.parquet");
    // All three fit into a single number for sorting. The result has eight, which are 192 MB.
    let table = format!("(SELECT x * 7919 % 1009 AS a, x * 104729 % 1009 AS b, x * 31 % 1009 AS c FROM generate_series(1, {ROWS}) AS s(x))");
    let sql = format!("SELECT a, b, c, a + b AS d, a + c AS e, b + c AS f, a - b AS g, a - c AS h FROM {table} ORDER BY a DESC, b");
    let small = make_engine(Options { query_memory: 150 << 20, ..options() });
    assert!(matches!(small.query(&sql), Err(Error::QueryMemory(_))));
    small.query(&format!("COPY ({sql}) TO '{}'", path.display())).unwrap();
    let result = engine().query(&format!("SELECT * FROM '{}'", path.display())).unwrap();
    assert_eq!(result.rows.len(), ROWS);
    let number = |value: Option<Value>| if let Some(Value::Integer(value)) = value { value as i64 } else { panic!("{value:?} is no number") };
    let mut last = (i64::MIN, 0);
    for row in result.rows.iter() {
        let row: Vec<i64> = row.map(number).collect();
        assert_eq!(row[3..], [row[0] + row[1], row[0] + row[2], row[1] + row[2], row[0] - row[1], row[0] - row[2]]);
        assert!((-row[0], row[1]) >= last, "{row:?} comes after {last:?}");
        last = (-row[0], row[1]);
    }
}

/// Everything comes in the right order and nothing is missing, however large the blocks are, and however long threads wait for others.
#[test]
fn random_queries() {
    let directory = Directory::new("copy-random");
    let path = directory.0.join("file.csv");
    for seed in random::seeds("COPY_SEED", "COPY_TABLES", 40) {
        let random = &mut Random(seed);
        let rows = *random.pick(&[1, 100, 5000, 30_000, 150_000]);
        let mut columns = vec![TestColumn::new("id", Type::Int64, (0..rows as i64).map(Some).collect(), false)];
        columns.extend((0..1 + random.below(5)).map(|number| random_small_column(number, rows, random)));
        let copy = CopyOptions { block: *random.pick(&[1, 1000, 1 << 20]), waiting: *random.pick(&[0, 10_000, 64 << 20]), ..Default::default() };
        let mut engine = make_engine(Options { threads: 1 + random.below(6), copy, ..options() });
        engine.add("t", table(&columns));
        let names: Vec<&str> = columns[1..].iter().map(|column| &column.name[..]).collect();
        let (all, one) = (names.join(", "), *random.pick(&names));
        let (limit, offset, some) = (random.below(rows * 5 / 4 + 1), random.below(rows + 1), random.below(rows + 1));
        // Whether the order is the same each time.
        let queries = [
            ("SELECT * FROM t".into(), true),
            (format!("SELECT {all}, [{one}] AS l FROM t WHERE id % 7 = 3 OR id < {some}"), true),
            (format!("SELECT {all}, id * INTERVAL '1 hour' AS i FROM t LIMIT {limit} OFFSET {offset}"), true),
            (format!("SELECT {one}, id::DECIMAL(38, 5) AS d FROM t WHERE id > {some} LIMIT {limit}"), true),
            (format!("SELECT {one}, id FROM t WHERE {one} IS NOT NULL ORDER BY id DESC"), true),
            (format!("SELECT {all} FROM t ORDER BY id % 100, id LIMIT {limit} OFFSET {offset}"), true),
            (format!("SELECT {one}, id FROM t WHERE id < {some} UNION ALL SELECT {one}, -id FROM t WHERE id > {offset}"), true),
            (format!("SELECT {one}, count(*) AS n, min(id) AS m FROM t GROUP BY {one}"), false),
            (format!("SELECT a.{one}, b.id FROM t a JOIN t b ON a.id = b.id + {} WHERE b.id < {some}", random.below(10)), false),
            (format!("SELECT DISTINCT ON (id % 10) id, {one} FROM t ORDER BY id % 10, id DESC"), true),
            (format!("SELECT id, lag({one}) OVER (ORDER BY id) AS before FROM t WHERE id <= {some}"), true),
        ];
        for (sql, is_in_order) in queries {
            let style = Style {
                delimiter: *random.pick(b",,,;\t| -1a"),
                quote: *random.pick(b"\"\"\"'5e"),
                null: *random.pick(&["", "", "NULL", "0", "N", "missing"]),
                has_header: random.below(2) == 0,
            };
            if style.delimiter == style.quote || style.null.as_bytes().iter().any(|byte| [style.delimiter, style.quote].contains(byte)) {
                continue;
            }
            let expected = engine.query(&sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
            let options = style.options();
            let (file, count) = copied(&engine, &sql, &path, &options);
            let context = || format!("COPY_SEED={seed}: {sql} {options}");
            assert_eq!(count, expected.rows.len(), "{}", context());
            let lines = style.lines(&expected);
            if is_in_order {
                let at = lines.concat().iter().zip(&file).position(|(a, b)| a != b);
                assert!(lines.concat() == file, "{}: differs at {at:?}", context());
            } else {
                // Lines within values are sorted as well then.
                let sorted = |bytes: &[u8]| {
                    let mut lines: Vec<Vec<u8>> = bytes.split(|byte| *byte == b'\n').map(<[u8]>::to_vec).collect();
                    lines.sort();
                    lines
                };
                assert!(sorted(&lines.concat()) == sorted(&file), "{}", context());
            }
        }
    }
    assert_eq!(files_in(&directory), ["file.csv"]);
}

/// JSON keeps everything that CSV may lose, such as what's null.
#[test]
fn reading_json_again() {
    let directory = Directory::new("copy-json-again");
    for seed in random::seeds("COPY_SEED", "COPY_FILES", 6) {
        let random = &mut Random(seed);
        let rows = *random.pick(&[100, 3000, 20_000]);
        // DuckDB would check JSON, and that has any characters here.
        let columns: Vec<TestColumn> = (0..8).map(|number| random_small_column(number, rows, random)).filter(|column| column.ty != Type::Json).collect();
        let mut engine = engine();
        engine.add("t", table(&columns));
        let path = directory.0.join(format!("{seed}.json"));
        copied(&engine, "SELECT * FROM t", &path, "");
        let types: Vec<String> = columns.iter().map(|column| format!("'{}': '{}'", column.name, sql_type(column.ty))).collect();
        let view = format!("SET TimeZone = 'UTC'; CREATE VIEW t AS SELECT * FROM read_json('{}', format = 'newline_delimited', columns = {{{}}});\n", path.display(), types.join(", "));
        let sql = "SELECT * FROM t".to_string();
        check(&sql, engine.query(&sql), &expected(&view, std::slice::from_ref(&sql))[0]);
    }
}

/// Both of us read the same values again. Empty texts are null then, except where DuckDB is asked to look at quotes.
#[test]
fn reading_again() {
    let directory = Directory::new("copy-again");
    for seed in random::seeds("COPY_SEED", "COPY_FILES", 6) {
        let random = &mut Random(seed);
        let rows = *random.pick(&[100, 3000, 20_000]);
        let columns: Vec<TestColumn> = (0..6).map(|number| random_small_column(number, rows, random)).collect();
        let mut engine = engine();
        engine.add("t", table(&columns));
        let style = Style { delimiter: *random.pick(b",;|"), quote: *random.pick(b"\"'"), null: *random.pick(&["", "NULL"]), has_header: true };
        let path = directory.0.join(format!("{seed}.csv"));
        copied(&engine, "SELECT * FROM t", &path, &style.options());
        // DuckDB would check JSON, and that has any characters here.
        let type_of = |ty: Type| if ty == Type::Json { "VARCHAR".into() } else { sql_type(ty) };
        let types: Vec<String> = columns.iter().map(|column| format!("'{}': '{}'", column.name, type_of(column.ty))).collect();
        let quote = if style.quote == b'\'' { "''" } else { "\"" };
        let view = format!(
            "SET TimeZone = 'UTC'; CREATE VIEW t AS SELECT * FROM read_csv('{}', auto_detect = false, delim = '{}', quote = '{quote}', escape = '{quote}', header = true, nullstr = '{}', allow_quoted_nulls = false, columns = {{{}}});\n",
            path.display(), style.delimiter as char, style.null, types.join(", "),
        );
        let sql = "SELECT * FROM t".to_string();
        check(&sql, engine.query(&sql), &expected(&view, std::slice::from_ref(&sql))[0]);
    }
}
