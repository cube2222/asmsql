//! Queries over the [tiny format](super::tiny).

use super::tiny::Tiny;
use crate::{Engine, Options};
use extension::{FileFormat, GivenOption, Names, NewTable, Opener, WrongOption};
use std::{fmt::Write, fs, path::PathBuf, sync::Arc};

fn engine(threads: usize) -> Engine {
    Engine::new(Options { threads, ..Options::default() }).with_format(Tiny)
}

fn folder(name: &str) -> PathBuf {
    let folder = std::env::temp_dir().join(format!("tiny-{name}-{}", std::process::id()));
    fs::create_dir_all(&folder).unwrap();
    folder
}

fn rows_of(engine: &Engine, sql: &str) -> Vec<Vec<Option<String>>> {
    let result = engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.rows.iter().map(|row| row.map(|value| value.map(|value| value.to_string())).collect()).collect()
}

/// Queries that use everything that the engine adds to a format, and that could leave out some of the work: each of them has to return the same as for CSV files with the same rows.
#[test]
fn everything_else_comes_from_the_engine() {
    let folder = folder("test");
    // More than one batch in some files, and none in one.
    for (file, count) in [5000, 1, 0, 2048, 700].into_iter().enumerate() {
        let folder = folder.join(format!("part={}", file / 2));
        fs::create_dir_all(&folder).unwrap();
        let (mut csv, mut tiny) = ("a,b,c\n".to_string(), b"a b c\n".to_vec());
        for i in 0..count {
            let row = [file as i64 * 10_000 + i, i * 7919 % 1000 - 500, i % 13];
            writeln!(csv, "{},{},{}", row[0], row[1], row[2]).unwrap();
            row.iter().for_each(|number| tiny.extend(number.to_le_bytes()));
        }
        fs::write(folder.join(format!("{file}.csv")), csv).unwrap();
        fs::write(folder.join(format!("{file}.tiny")), tiny).unwrap();
    }
    let queries = [
        "SELECT count(*) FROM t",
        "SELECT * FROM t ORDER BY a",
        "SELECT sum(b), min(a), max(c), count(DISTINCT b) FROM t WHERE b > 100",
        "SELECT c, count(*), sum(a) FROM t WHERE b BETWEEN -5 AND 300 OR c = 3 GROUP BY c ORDER BY c",
        "SELECT a, b FROM t WHERE a = 30000 OR a IN (10000, 4999, 47)",
        "SELECT a FROM t WHERE b = 77777",
        "SELECT a, b FROM t ORDER BY b DESC, a LIMIT 10",
        "SELECT count(*) FROM (SELECT a FROM t LIMIT 3000)",
        "SELECT count(*) FROM (SELECT a FROM t WHERE c = 1 LIMIT 5 OFFSET 2)",
        "SELECT part, count(*), max(a) FROM t GROUP BY part ORDER BY part",
        "SELECT sum(a) FROM t WHERE part = 1",
        "SELECT split_part(split_part(filename, '/', -1), '.', 1) AS file, count(*) FROM t WHERE part < 2 GROUP BY file ORDER BY file",
        "SELECT count(*), sum(x.b * y.c) FROM t AS x JOIN t AS y ON x.a = y.a + 1 WHERE y.b < 0",
        "SELECT x.a, y.a FROM t AS x LEFT JOIN t AS y ON x.a = 2 * y.b WHERE x.a < 50 ORDER BY x.a, y.a",
        "SELECT count(*), min(x.a) FROM t AS x WHERE NOT EXISTS (SELECT * FROM t AS y WHERE y.a = x.b)",
        "SELECT a, row_number() OVER (PARTITION BY c ORDER BY a) FROM t WHERE b > 480 ORDER BY a",
        "SELECT x.a, x.b FROM t AS x WHERE x.b = (SELECT max(y.b) FROM t AS y WHERE y.c = x.c) ORDER BY x.a",
        "SELECT a // 1000 AS k, avg(b) FROM t GROUP BY k HAVING count(*) > 10 ORDER BY k",
        "SELECT count(*) FROM (SELECT DISTINCT random() FROM t)",
    ];
    for threads in [1, 4] {
        let engine = engine(threads);
        for query in queries {
            let [tiny, csv] = ["tiny", "csv"].map(|ending| {
                let table = format!(" '{}/*/*.{ending}'", folder.display());
                rows_of(&engine, &query.replace("FROM t", &format!("FROM{table}")).replace("JOIN t", &format!("JOIN{table}")))
            });
            assert_eq!(tiny, csv, "{query}");
        }
    }
    fs::remove_dir_all(folder).unwrap();
}

/// Without an order, a `LIMIT` returns the first rows of a single file. Of several files, it can be any rows.
#[test]
fn limits() {
    let folder = folder("limit");
    for file in 0..100 {
        let numbers = (0..3000).flat_map(|i: i64| (file * 10_000 + i).to_le_bytes());
        fs::write(folder.join(format!("{file:02}.tiny")), b"a\n".iter().copied().chain(numbers).collect::<Vec<_>>()).unwrap();
    }
    for threads in [1, 4] {
        let engine = engine(threads);
        let one = |sql: &str| rows_of(&engine, &format!("SELECT a FROM '{}/07.tiny' {sql}", folder.display())).concat().into_iter().flatten().collect::<Vec<_>>();
        assert_eq!(one("LIMIT 3"), ["70000", "70001", "70002"]);
        assert_eq!(one("LIMIT 2 OFFSET 2500"), ["72500", "72501"]);
        assert_eq!(one("WHERE a % 1000 = 5 LIMIT 5"), ["70005", "71005", "72005"]);
        assert_eq!(one("LIMIT 0"), [""; 0]);
        let all = |sql: &str| rows_of(&engine, &format!("SELECT count(*), count(DISTINCT a), count(*) FILTER (WHERE a % 10000 < 3000) FROM (SELECT a FROM '{}/*.tiny' {sql})", folder.display()));
        assert_eq!(all("LIMIT 5000"), [["5000"; 3].map(|count| Some(count.into()))]);
        assert_eq!(all("WHERE a % 1000 = 5 LIMIT 250"), [["250"; 3].map(|count| Some(count.into()))]);
        assert_eq!(all("LIMIT 1000000"), [["300000"; 3].map(|count| Some(count.into()))]);
    }
    fs::remove_dir_all(folder).unwrap();
}

#[test]
fn broken_files() {
    let folder = folder("broken");
    let row = [1_i64, 2].map(i64::to_le_bytes).concat();
    let files = [
        ("empty", vec![], "there's no line with the names of the columns"),
        ("no_names", [7; 5000].to_vec(), "there's no line with the names of the columns"),
        ("no_text", b"a \xff\n".to_vec(), "the names of the columns aren't text"),
        ("half_a_row", [b"a b\n", &row[..], &row[..8]].concat(), "it ends within a row"),
        ("half_a_number", [b"a b\n", &row[..13]].concat(), "it ends within a row"),
    ];
    let engine = engine(2);
    let error = |path: String| engine.query(&format!("SELECT * FROM '{path}'")).map(|_| ()).unwrap_err().to_string();
    for (name, bytes, expected) in files {
        let path = format!("{}/{name}.tiny", folder.display());
        fs::write(&path, bytes).unwrap();
        assert_eq!(error(path.clone()), format!("{path}: {expected}"));
        fs::remove_file(path).unwrap();
    }
    for (name, names) in [("1", "a b\n"), ("2", "b a\n")] {
        fs::write(folder.join(format!("{name}.tiny")), [names.as_bytes(), &row].concat()).unwrap();
    }
    assert_eq!(error(format!("{}/*.tiny", folder.display())), format!("{0}/2.tiny has other columns than {0}/1.tiny", folder.display()));
    fs::remove_dir_all(folder).unwrap();
}

/// It says that all files are its own, also those of the other formats. But the ending of a file counts more than what it starts with.
struct Greedy(&'static Names);

impl FileFormat for Greedy {
    fn names(&self) -> &'static Names {
        self.0
    }

    fn recognizes(&self, _: &[u8]) -> bool {
        true
    }

    fn check(&self, _: &[GivenOption]) -> Result<(), WrongOption> {
        Ok(())
    }

    fn opener(&self, table: &NewTable) -> Arc<dyn Opener> {
        Tiny.opener(table)
    }
}

#[test]
fn which_format_a_file_gets() {
    const NAMES: Names = Names { name: "greedy", endings: &["greedy"], can_be_compressed: false, functions: &["read_greedy"], options: &[] };
    let folder = folder("names");
    let write = |name: &str, bytes: &[u8]| {
        fs::write(folder.join(name), bytes).unwrap();
        format!("SELECT * FROM '{}'", folder.join(name).display())
    };
    let tiny = [b"a\n", &5_i64.to_le_bytes()[..]].concat();
    let new = || Engine::new(Options::default());
    let five = [[Some("5".to_string())]];
    let (csv, by_ending) = (write("x.csv", b"b\n7\n"), write("x.greedy", &tiny));
    write("x.other", &tiny);
    let engine = new().with_format(Greedy(&NAMES));
    assert_eq!(rows_of(&engine, &csv), [[Some("7".to_string())]]);
    assert_eq!(rows_of(&engine, &by_ending), five);
    assert_eq!(rows_of(&engine, &format!("SELECT * FROM read_greedy('{}')", folder.join("x.other").display())), five);
    // Pipes and files from the web can come without an ending.
    assert_eq!((engine.recognize(b"PAR1"), new().recognize(b"PAR1"), new().recognize(b"a,b\n")), (Some("greedy"), Some("parquet"), Some("csv")));
    // The last one with a name counts, also if it's one of ours.
    let names = Box::leak(Box::new(Names { name: "csv", endings: &["csv"], functions: &["read_csv"], ..NAMES }));
    assert_eq!(rows_of(&new().with_format(Greedy(names)), &write("y.csv", &tiny)), five);
    assert_eq!(rows_of(&new(), &csv), [[Some("7".to_string())]]);
    fs::remove_dir_all(folder).unwrap();
}
