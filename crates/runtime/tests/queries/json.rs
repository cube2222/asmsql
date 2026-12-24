//! JSON files with an object in each line.

use crate::{common::*, lines::*};
use runtime::{LineFormat, Type, Value};

/// Writes a table in one or more files, with everything that the format allows.
pub fn write(columns: &[TestColumn], rows: usize, random: &mut Random) -> Vec<String> {
    let mut order: Vec<usize> = (0..columns.len()).collect();
    // Usually, a key is always written in the same way. Small tables are split after every byte, so they shouldn't take many.
    let escapes = *random.pick(if rows < 100 { &[Escapes::Never, Escapes::Sometimes] } else { &[Escapes::Never, Escapes::Always, Escapes::Sometimes][..] });
    let mut files = vec![String::new()];
    for row in 0..rows {
        if random.below(rows) < 2 {
            files.push(String::new());
        }
        // Most lines have the same order as the one before.
        if random.below(10) == 0 {
            order.swap(random.below(columns.len()), random.below(columns.len()));
        }
        let mut fields = vec![];
        for &column in &order {
            let value = match columns[column].value(row) {
                None if random.below(2) == 0 => continue,
                None => "null".into(),
                Some(Value::Text(text)) => string(str::from_utf8(text).unwrap(), random),
                Some(date) if columns[column].ty == Type::Date => string(&date.to_string(), random),
                Some(time) if matches!(columns[column].ty, Type::Timestamp | Type::TimestampNs) => {
                    let time = time.to_string().replace(' ', random.pick(&[" ", "T"])) + random.pick(&["", "", "Z"]);
                    string(&time, random)
                }
                Some(Value::Float64(float)) if float.is_nan() => "NaN".into(),
                Some(value) => value.to_string(),
            };
            fields.push(format!("{}{}:{}{value}", key(&columns[column].name, escapes, random), space(random), space(random)));
            if random.below(20) == 0 {
                let others = [r#""other": {"a": [1, "}]", {"b": "\"{"}], "c": null}"#, r#""o\"ther": "x\\""#, r#""more": [[], {}, [{}]]"#, r#""": ",\"x\": 1""#];
                fields.push(random.pick(&others).to_string());
            }
        }
        // A key that comes twice.
        if random.below(20) == 0 && !fields.is_empty() {
            fields.push(format!("{}: 123", string(fields[0].split('"').nth(1).unwrap(), &mut Random(1))));
        }
        let line = fields.join(&format!("{},{}", space(random), space(random)));
        let end = random.pick(&["\n", "\n", "\n", "\r\n", " \n", "\n\n", "\n \t\r\n"]);
        *files.last_mut().unwrap() += &format!("{}{{{}{line}{}}}{end}", space(random), space(random), space(random));
    }
    // The last line doesn't need a line break.
    for file in files.iter_mut().filter(|_| random.below(2) == 0) {
        file.truncate(file.trim_end().len());
    }
    if random.below(2) == 0 {
        files[0].insert(0, '\u{feff}');
    }
    files
}

fn space(random: &mut Random) -> &'static str {
    random.pick(&["", "", "", " ", " ", "  ", "\t"])
}

#[derive(Clone, Copy)]
enum Escapes {
    Never,
    Sometimes,
    Always,
}

fn key(name: &str, escapes: Escapes, random: &mut Random) -> String {
    match escapes {
        Escapes::Never => format!("\"{name}\""),
        Escapes::Sometimes => string(name, random),
        Escapes::Always => write_string(name, true),
    }
}

fn string(text: &str, random: &mut Random) -> String {
    write_string(text, random.below(10) == 0)
}

fn write_string(text: &str, escapes_all: bool) -> String {
    let mut result = String::from("\"");
    for char in text.chars() {
        match char {
            '"' | '\\' => result.extend(['\\', char]),
            '\n' => result += "\\n",
            '\t' => result += "\\t",
            '/' if escapes_all => result += "\\/",
            char if (char as u32) < 32 || escapes_all => char.encode_utf16(&mut [0; 2]).iter().for_each(|unit| result += &format!("\\u{unit:04x}")),
            char => result.push(char),
        }
    }
    result + "\""
}

fn select(file: &str, sql: &str) -> runtime::Result<Vec<Vec<Option<String>>>> {
    let run = |piece: usize| query(piece, LineFormat::Json, file, sql).map(texts);
    let whole = run(1 << 20);
    for piece in [1, 9] {
        match (run(piece), &whole) {
            (Ok(mut rows), Ok(whole)) => {
                let mut whole = whole.clone();
                rows.sort();
                whole.sort();
                assert_eq!(rows, whole, "{sql} in pieces of {piece} bytes");
            }
            (rows, whole) => assert!(rows.is_err() && whole.is_err(), "{sql} is {rows:?} in pieces of {piece} bytes"),
        }
    }
    whole
}

/// What a value is in a table with only that.
fn value(value: &str) -> Option<String> {
    select(&format!("{{\"x\": {value}}}\n"), "SELECT x FROM t").unwrap().swap_remove(0).swap_remove(0)
}

#[test]
fn strings() {
    for (text, expected) in [
        (r#""""#, ""), (r#""a\"b\\c\/d""#, "a\"b\\c/d"), (r#""\b\f\n\r\t""#, "\u{8}\u{c}\n\r\t"), (r#""\u00e9\u20AC\ud83d\ude00""#, "é€😀"), (r#""\u0000z""#, "\0z"),
        // Half of a character.
        (r#""\ud800x\udc00""#, "\u{fffd}x\u{fffd}"), (r#""\ud83d\u0041""#, "\u{fffd}A"), (r#""}, {[""#, "}, {["), ("\"12\"", "12"), ("\"true\"", "true"),
    ] {
        assert_eq!(value(text).as_deref(), Some(expected), "{text}");
    }
    for text in [r#""\x""#, r#""\u12""#, r#""\u+123""#, r#""\""#, "\"", "\"\n\""] {
        error_of(select(&format!("{{\"x\": {text}}}\n"), "SELECT x FROM t"));
    }
}

#[test]
fn types() {
    let of = |values: &[&str]| {
        let file: String = values.iter().map(|value| format!("{{\"x\": {value}}}\n")).collect();
        let engine = engine_with(100, runtime::Filtering::Adaptive);
        let ty = open(&engine, LineFormat::Json, &[&file], false).unwrap().schema().columns[0].ty;
        (ty, select(&file, "SELECT x FROM t").unwrap().into_iter().map(|mut row| row.swap_remove(0).unwrap_or("NULL".into())).collect::<Vec<_>>())
    };
    for (values, ty, expected) in [
        (&["1", "null", "-5"][..], Type::Int64, &["1", "NULL", "-5"][..]),
        (&["1", "2.5"], Type::Float64, &["1.0", "2.5"]),
        (&["1", "123456789012345678901234567890"], Type::Float64, &["1.0", "1.2345678901234568e+29"]),
        (&["true", "false"], Type::Boolean, &["true", "false"]),
        (&["\"2020-01-31\"", "null"], Type::Date, &["2020-01-31", "NULL"]),
        (&["\"2020-01-31\"", "\"x\\n\""], Type::Text, &["2020-01-31", "x\n"]),
        (&["\"2020-01-31T10:20:30.5Z\"", "null", "\"2020-01-31 10:20\""], Type::Timestamp, &["2020-01-31 10:20:30.5", "NULL", "2020-01-31 10:20:00"]),
        (&["\"2020-01-31\"", "\"2020\\u002d01-31 01:20:30+02:00\""], Type::Timestamp, &["2020-01-31 00:00:00", "2020-01-30 23:20:30"]),
        (&["\"2020-01-31 10:20:30\"", "\"2020-01-31T10:20:30.123456789\""], Type::TimestampNs, &["2020-01-31 10:20:30", "2020-01-31 10:20:30.123456789"]),
        (&["\"2020-01-31 10:20:30\"", "\"10:20:30\""], Type::Text, &["2020-01-31 10:20:30", "10:20:30"]),
        (&["\"2020-01-31 10:20:30\"", "5"], Type::Text, &["\"2020-01-31 10:20:30\"", "5"]),
        (&["\"1\"", "\"2\""], Type::Text, &["1", "2"]),
        // Values of several kinds stay as they are in the file.
        (&["1", "\"x \\\"y\\\"\"", "2.50", "null"], Type::Text, &["1", "\"x \\\"y\\\"\"", "2.50", "NULL"]),
        (&["true", "1"], Type::Text, &["true", "1"]),
        (&["\"2020-01-31\"", "5"], Type::Text, &["\"2020-01-31\"", "5"]),
        (&["{\"b\" :1}", "[1, \"a\\\"]\"]", "\"s\""], Type::Text, &["{\"b\" :1}", "[1, \"a\\\"]\"]", "\"s\""]),
        (&["null", "null"], Type::Text, &["NULL", "NULL"]),
    ] {
        assert_eq!(of(values), (ty, expected.iter().map(|text| text.to_string()).collect()), "{values:?}");
    }
}

#[test]
fn unusual_lines() {
    let rows = |file: &str, sql: &str| select(file, sql).unwrap().into_iter().map(|row| row.into_iter().map(|cell| cell.unwrap_or("NULL".into())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>();
    // The first one of two with the same key counts, and keys can be escaped.
    assert_eq!(rows("{\"a\": 1, \"a\": 2}\n{\"\\u0061\": 3}\n", "SELECT a FROM t"), ["1", "3"]);
    assert_eq!(rows("{\"a\": 5}\n{\"\\u0061\": 1, \"a\": 2}\n", "SELECT a FROM t"), ["5", "1"]);
    assert_eq!(rows("{}\n{\"a\": 1}\n{}", "SELECT a FROM t"), ["NULL", "1", "NULL"]);
    assert_eq!(rows("{}\n{}", "SELECT count(*) FROM t"), ["2"]);
    // The kernel can't search for these keys.
    for key in [":", ", a", "}", " ", &"long".repeat(30)] {
        let line = |value: &str| format!("{{\"a\": \": 1, b\", \"{key}\":{value}, \"\": 5}}\n");
        assert_eq!(rows(&(line("1") + &line("[2]") + "{}"), &format!("SELECT \"{key}\", a FROM t")), ["1 : 1, b", "[2] : 1, b", "NULL NULL"]);
    }
    // What comes after the last field that's needed isn't looked at.
    let broken = "{\"a\": 1, \"b\": 1}\n".repeat(3) + "{\"a\": 2, \"b\": }\n{\"a\": 3, oops\n";
    let mut engine = runtime::Engine::new(runtime::Options { threads: 1, lines: runtime::LineOptions { sample: 1, ..Default::default() }, ..Default::default() });
    engine.add("t", open(&engine, LineFormat::Json, &[&broken], false).unwrap());
    assert_eq!(crate::common::rows(&engine.query("SELECT sum(a), count(*) FROM t").unwrap()), [[Some(8), Some(5)]]);
    assert_eq!(error_of(engine.query("SELECT sum(b) FROM t")), "file 000, at byte 65: there should be a value");
    let lines = broken.replace("\"b\": }", "\"b\": 1}");
    engine.add("t", open(&engine, LineFormat::Json, &[&lines], false).unwrap());
    assert_eq!(error_of(engine.query("SELECT sum(b) FROM t")), "file 000, at byte 77: there should be a key in quotes");

    engine.add("t", open(&engine, LineFormat::Json, &[&"{\"a\": 1}\n{\"a\": null}\n{\"a\": nullx}\n"], false).unwrap());
    assert!(error_of(engine.query("SELECT sum(a) FROM t")).contains("`nullx`"));

    // The same if the kernel leaves the line to the simple version, because of what's in `s`.
    let lines = "{\"a\": 1, \"s\": \"\", \"b\": 1}\n".repeat(3) + "{\"a\": 2, \"s\": \": {\", \"b\": 2, oops\n";
    engine.add("t", open(&engine, LineFormat::Json, &[&lines], false).unwrap());
    assert_eq!(crate::common::rows(&engine.query("SELECT sum(a), sum(b) FROM t").unwrap()), [[Some(5), Some(5)]]);
    // A line that was cut off, if one of the fields can't be found.
    let lines = "{\"a\": 1, \"b\": 1}\n".repeat(3) + "{\"a\": 2, \"te";
    engine.add("t", open(&engine, LineFormat::Json, &[&lines], false).unwrap());
    assert_eq!(crate::common::rows(&engine.query("SELECT sum(a) FROM t").unwrap()), [[Some(5)]]);
    assert_eq!(error_of(engine.query("SELECT sum(b) FROM t")), "file 000, at byte 60: this string has no end in the same line");

    for (file, at) in [("[{\"a\": 1}]", 0), ("{\"a\":\n1}\n", 5), ("{\"a\": 1}\n5\n", 9), ("{\"a\": 1 \"b\": 2}", 8), ("{\"a\" 1}", 5), ("{a: 1}", 1), ("{\"a\": [1}\n", 9), ("{\"a\": 1,}", 8), ("{\"a\": yes}", 6)] {
        let message = error_of(select(file, "SELECT * FROM t"));
        assert!(message.starts_with(&format!("file 000, at byte {at}: ")), "{file:?}: {message}");
    }
}

/// The kernel searches for keys as they are written in the sample. If a line has one in another way, it's still found.
#[test]
fn keys_that_are_written_differently_later() {
    for (first, later) in [("a", "\\u0061"), ("a/b", "a\\/b"), ("a\\/b", "a/b"), ("é", "\\u00e9"), ("\\u00e9", "é"), ("\\u00e9", "\\u00E9"), ("a\\nb", "a\\u000ab"), ("\\\"", "\\u0022")] {
        let line = |key: &str, value: usize| format!("{{\"x\": \"\\n\", \"{key}\": {value}, \"y\": [{value}]}}\n");
        let file = line(first, 1).repeat(5) + &line(later, 10) + "{\"x\": \"\", \"y\": 0}\n" + &line(first, 100);
        let mut engine = runtime::Engine::new(runtime::Options { lines: runtime::LineOptions { sample: 2, ..Default::default() }, ..Default::default() });
        let table = open(&engine, LineFormat::Json, &[&file], false).unwrap();
        let name = table.schema().columns[1].name.replace('"', "\"\"");
        engine.add("t", table);
        for (filter, sum) in [("", 115), ("WHERE y <> '[1]'", 110)] {
            let sql = format!("SELECT sum(\"{name}\"), count(*) - count(\"{name}\") FROM t {filter}");
            assert_eq!(crate::common::rows(&engine.query(&sql).unwrap()), [[Some(sum), Some(1)]], "{first} and then {later}");
        }
    }
}

/// The ends of long strings are found together with their start, unless they have escaped characters, or nothing is needed after
/// them. Few rows are left after some of the filters.
#[test]
fn long_strings() {
    let random = &mut Random(8);
    let words = ["some text", " ", "\"", "\\", "\n", "é", "{\"id\": [1]}", "\"id\":", "😀", "/", "\u{1}"];
    let mut texts = |rows: usize| -> Vec<Option<String>> {
        let mut text = || {
            let (words, most) = if random.below(2) == 0 { (&words[..2], 60) } else { (&words[..], 200) };
            (0..random.below(most)).map(|_| *random.pick(words)).collect::<String>()
        };
        (0..rows).map(|row| (row % 9 != 5).then(&mut text)).collect()
    };
    let (a, b) = (texts(5000), texts(5000));
    let string = |text: &Option<String>| text.as_ref().map_or("null".into(), |text| write_string(text, false));
    let file: String = (0..5000).map(|id| format!("{{\"a\":{},\"id\":{id},\"b\":{}}}\n", string(&a[id]), string(&b[id]))).collect();
    for (piece, filtering) in [(5000, runtime::Filtering::First), (1 << 20, runtime::Filtering::Together), (1 << 20, runtime::Filtering::First)] {
        let mut engine = engine_with(piece, filtering);
        engine.add("t", open(&engine, LineFormat::Json, &[&file], false).unwrap());
        for (filter, passes) in [("", &(|_| true) as &dyn Fn(usize) -> bool), ("WHERE id % 50 = 7", &|id| id % 50 == 7), ("WHERE id % 50 <> 7", &|id| id % 50 != 7), ("WHERE length(a) > 200", &|id| a[id].as_ref().is_some_and(|text| text.chars().count() > 200))] {
            for (columns, all) in [("a, b, id", &[&a, &b][..]), ("b, id", &[&b]), ("a, id", &[&a]), ("id, a", &[&a])] {
                let expected: Vec<Vec<Option<String>>> = (0..5000).filter(|id| passes(*id)).map(|id| {
                    let mut row: Vec<Option<String>> = all.iter().map(|texts| texts[id].clone()).collect();
                    row.insert(if columns.starts_with("id") { 0 } else { row.len() }, Some(id.to_string()));
                    row
                }).collect();
                let rows = super::lines::texts(cells(&engine.query(&format!("SELECT {columns} FROM t {filter}")).unwrap()));
                assert!(rows == expected, "SELECT {columns} FROM t {filter} in pieces of {piece} bytes");
            }
        }
    }
}
