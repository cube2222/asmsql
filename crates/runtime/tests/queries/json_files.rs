//! JSON files that don't have an object in each line: large arrays, objects over several lines, and objects right after each other. `json.rs` writes some of the random files like that, so what's in the
//! objects is up to those tests.

use crate::{common::*, conveniences::check_errors_of, json::select, lines};
use runtime::{Error, Options};
use ::lines::LineOptions;
use std::{fs, process::Command};

#[test]
fn all_forms() {
    let rows = |file: &str| select(file, "SELECT * FROM t").unwrap().into_iter().map(|row| row.into_iter().map(|cell| cell.unwrap_or("NULL".into())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>();
    for (file, expected) in [
        ("[{\"a\":1,\"b\":\"x\"},{\"a\":2,\"b\":\"y\"}]", &["1 x", "2 y"][..]),
        ("[\n{\"a\":1,\"b\":\"x\"},\n{\"a\":2,\"b\":\"y\"}\n]\n", &["1 x", "2 y"]),
        ("[\n  {\n    \"a\": 1,\n    \"b\": \"]},{\"\n  },\n  {\n    \"a\": 2\n  }\n]\n", &["1 ]},{", "2 NULL"]),
        ("{\n  \"a\": 1\n}\n{\n  \"a\": 2\n}\n", &["1", "2"]),
        ("{\"a\":1}{\"a\":2}{\"a\":3}", &["1", "2", "3"]),
        ("{\"a\":1} {\"a\":2}\n{\"a\":3}\n", &["1", "2", "3"]),
        // Only the first object is in a line of its own.
        ("{\"a\":1}\n{\n\"a\": 2\n}\n", &["1", "2"]),
        ("{}\n{\"a\":1}{\"a\":2}\n", &["NULL", "1", "2"]),
        // Several files that were put together.
        ("[{\"a\":1},{\"a\":2}]\n[{\"a\":3}]\n[]", &["1", "2", "3"]),
        ("\u{feff}[{\"a\":\"\\\\\"},{\"a\":\"\\\"}\"}]", &["\\", "\"}"]),
        // In nested values, line breaks are spaces.
        ("[{\"a\": {\n\"b\": [1,\n\t2]\n}}]", &["{ \"b\": [1, \t2] }"]),
        ("{\"data\": [\n{\"a\": 1},\n{\"a\": 2}\n], \"next\": null}", &["[ {\"a\": 1}, {\"a\": 2} ] NULL"]),
    ] {
        assert_eq!(rows(file), expected, "{file:?}");
    }
    for file in ["[]", " [\n]\n", "[][]", "\u{feff}[ ]"] {
        assert_eq!(select(file, "SELECT count(*) FROM t").unwrap(), [[Some("0".to_string())]], "{file:?}");
    }
}

#[test]
fn what_is_wrong() {
    let array = |items: &str| format!("[\n{{\"a\": 1}},\n{{\"a\": 2}}{items}");
    for (file, line, wrong) in [
        (array("\n{\"a\": 3}]"), 4, "{\"a\": 3: there should be a comma before this object"),
        (array(",\n,{\"a\": 3}]"), 4, ",{\"a\": 3: there should be an object here, in curly brackets"),
        (array(",\n]"), 4, "]: there should be an object here, in curly brackets"),
        (array(",\nnull]"), 4, "null]: there should be an object here"),
        (array(",\n[{}]]"), 4, "[{}]]: there should be an object here"),
        (array("]\n]"), 4, "]: there should be an object here"),
        (array("]\n{\"a\": 3}"), 4, "{\"a\": 3: there's an object after the end of the array"),
        (array("] x"), 3, "x: there should be an object here"),
        (array("\n"), 4, ": the file ends before the array is closed"),
        (array(",\n {\"a\": [\n\n"), 4, "{\"a\": [: the file ends before this object is closed"),
        (array(",\n{\"b\":\n4 5, \"a\": 3}]"), 5, "5, \"a\": 3}]: there should be a comma or a closing bracket"),
        (array(",\n{\"b\": 1, \"a\": \"x\ny\"}]"), 4, "\"x: this string has no end in the same line"),
        ("{\n\"a\": 1}\n5".into(), 3, "5: there should be an object here"),
        ("{\n\"a\": 1}\n{\"a\": 1},".into(), 3, ",: there should be an object here"),
        ("{\"a\": 1}{\"a\": 1}{\"a\" 1}".into(), 1, "1}: there should be a colon after the key"),
        ("{\"a\": 1}{\"a\": 1}{\"a\": 1".into(), 1, "{\"a\": 1: the file ends before this object is closed"),
        ("[1, 2]\n[3, 4]\n".into(), 1, "1, 2]: there should be an object here"),
    ] {
        let (rest, message) = wrong.split_at(wrong.rfind(": t").unwrap());
        let at = if rest.is_empty() { file.len() } else { file.rfind(rest).unwrap() };
        for piece in [1, 5, 1 << 20] {
            let mut engine = with_lines(Options { threads: 3, ..options() }, LineOptions { sample: 1, piece, remote_piece: piece, ..Default::default() });
            let result = lines::open_as_they_are(&engine, LineFormat::Json, vec![file.clone().into_bytes()], piece == 5).map(|table| engine.add("t", table)).and_then(|()| engine.query("SELECT sum(a) FROM t"));
            let message = format!("file 000, line {line} (byte {at}){message}");
            assert!(lines::error_of(result.map(|result| cells(&result))).starts_with(&message), "{file:?} in pieces of {piece} bytes should be: {message}");
        }
    }
    // Whatever comes later doesn't matter.
    for file in [array(",\n,{\"a\": 3}]"), array("\n"), array("]]"), array(",\n{\"a\": \n")] {
        for piece in [1, 1 << 20] {
            let mut engine = with_lines(Options { threads: 3, ..options() }, LineOptions { sample: 1, piece, remote_piece: piece, ..Default::default() });
            engine.add("t", lines::open_as_they_are(&engine, LineFormat::Json, vec![file.clone().into_bytes()], false).unwrap());
            assert_eq!(rows(&engine.query("SELECT a FROM t LIMIT 1").unwrap()), [[Some(1)]], "{file:?}");
            assert!(matches!(engine.query("SELECT count(*) FROM t"), Err(Error::File(_))), "{file:?}");
        }
    }
}

/// Python, DuckDB, and what PostgreSQL's `json_agg` returns.
#[test]
fn files_of_other_tools() {
    const ROWS: usize = 20_000;
    let directory = Directory::new("json-files");
    let path = |name: &str| directory.0.join(name).display().to_string();
    let object = |id: usize| {
        let text = ["", "a", "with \\\"quotes\\\"", "a\\\\", "{[", "é\\n\\u00e9"][id * 7 % 6];
        format!("{{\"id\": {id}, \"s\": \"{text}\", \"nested\": {{\"list\": [{}, null], \"empty\": {{}}}}, \"x\": {}}}", id % 10, if id % 9 == 0 { "null".into() } else { format!("{}.5", id * 31 % 1000) })
    };
    let objects: Vec<String> = (0..ROWS).map(object).collect();
    fs::write(path("lines.json"), objects.join("\n")).unwrap();
    fs::write(path("json_agg.json"), format!("[{}]", objects.join(", \n "))).unwrap();
    fs::write(path("glued.json"), objects.concat()).unwrap();
    duckdb(&format!("COPY (SELECT * FROM '{}') TO '{}' (FORMAT json, ARRAY true)", path("lines.json"), path("duckdb.json")));
    let script = "import sys, json\n\
        rows = [json.loads(line) for line in open(sys.argv[1] + '/lines.json')]\n\
        write = lambda name, **how: json.dump(rows, open(f'{sys.argv[1]}/{name}.json', 'w'), **how)\n\
        write('one_line'); write('indent', indent=2); write('tabs', indent='\\t', ensure_ascii=False); write('compact', separators=(',', ':'))\n\
        open(sys.argv[1] + '/objects.json', 'w').write('\\n'.join(json.dumps(row, indent=4) for row in rows))";
    assert!(Command::new("python3").args(["-c", script]).arg(&directory.0).status().unwrap().success());

    let files = ["json_agg", "glued", "duckdb", "one_line", "indent", "tabs", "compact", "objects"];
    for (threads, piece) in [(1, 1 << 20), (4, 30_000), (3, 1000)] {
        let engine = with_lines(Options { threads, ..options() }, LineOptions { piece, ..Default::default() });
        for sql in [
            "SELECT id, s, x, nested->'list'->0 AS first FROM t",
            "SELECT count(*), sum(id), max(s), sum(x) FROM t WHERE x < 500",
            "SELECT s, nested->>'$.list[0]' AS first, count(*), sum(id) FROM t GROUP BY s, first ORDER BY s, first",
            "SELECT id, s FROM t WHERE nested->'list'->>0 = '7' LIMIT 20",
            "SELECT id FROM t LIMIT 3 OFFSET 15000",
        ] {
            let run = |file: &str| cells(&engine.query(&sql.replace("FROM t", &format!("FROM '{}'", path(&format!("{file}.json"))))).unwrap());
            let expected = run("lines");
            for file in files {
                assert!(run(file) == expected, "{sql} from {file}.json with {threads} threads and pieces of {piece} bytes");
            }
        }
    }
    // DuckDB agrees about the types and rows.
    let sql = |file: &str| format!("SELECT count(*), sum(id), sum(x), min(s), max(s) FROM '{}'", path(file));
    let expected = expected("", &[sql("indent.json")]);
    let engine = make_engine(options());
    for file in files {
        check(file, engine.query(&sql(&format!("{file}.json"))), &expected[0]);
    }
    fs::write(path("other.json"), "[1, 2]").unwrap();
    check_errors_of(&engine, &[(&format!("SELECT * FROM '{}'", path("other.json")), "there should be an object here")]);
}

/// Files that aren't like the ones in the sample.
#[test]
fn several_files() {
    let array = "[{\"a\": 1},\n {\"a\": 2}]";
    let query = |files: &[&str], sample: usize| {
        let mut engine = with_lines(Options { threads: 2, ..options() }, LineOptions { sample, ..Default::default() });
        engine.add("t", lines::open(&engine, LineFormat::Json, files, false)?);
        engine.query("SELECT a FROM t").map(|result| rows(&result))
    };
    // If some of them need it, it's done for all.
    for files in [&["{\"a\": 3}\n", array][..], &[array, "{\"a\": 3}\n"], &["", array, "\n", "{\"a\": 3}"]] {
        assert_eq!(query(files, 1000).unwrap(), [[Some(1)], [Some(2)], [Some(3)]], "{files:?}");
    }
    assert_eq!(query(&[array, "{\"a\": 3}\n{\"a\": 4}\n"], 1).unwrap().len(), 4);
    assert!(lines::error_of(query(&["{\"a\": 3}\n{\"a\": 4}\n", array], 1)).contains("file 001, line 1 (byte 0): there should be an object here"));
}
