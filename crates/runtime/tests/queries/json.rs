//! JSON files, usually with an object in each line.

use crate::{common::*, lines::*};
use runtime::{Error, Filtering, Options, Type, Value, Zone};
use ::lines::LineOptions;

/// How the objects of a file are written.
#[derive(Clone, Copy, PartialEq)]
enum Form {
    Lines,
    /// Without anything between them.
    Glued,
    OverSeveralLines,
    Array,
    ArrayOverSeveralLines,
}

/// Writes a table in one or more files, with everything that the format allows.
pub fn write(columns: &[TestColumn], rows: usize, random: &mut Random) -> Vec<String> {
    let mut order: Vec<usize> = (0..columns.len()).collect();
    // Usually, a key is always written in the same way. Small tables are split after every byte, so they shouldn't take many.
    let escapes = *random.pick(if rows < 100 { &[Escapes::Never, Escapes::Sometimes] } else { &[Escapes::Never, Escapes::Always, Escapes::Sometimes][..] });
    // Half of the tables have an object in each line.
    let forms = if random.below(2) == 0 { &[Form::Lines][..] } else { &[Form::Lines, Form::Glued, Form::OverSeveralLines, Form::Array, Form::ArrayOverSeveralLines] };
    let mut form = *random.pick(forms);
    let start = |form: Form| if matches!(form, Form::Array | Form::ArrayOverSeveralLines) { "[" } else { "" }.to_string();
    let mut files = vec![start(form)];
    let mut is_first = true;
    for row in 0..rows {
        if random.below(rows) < 2 {
            end(files.last_mut().unwrap(), form, random);
            (form, is_first) = (*random.pick(forms), true);
            files.push(start(form));
        }
        let has_breaks = matches!(form, Form::OverSeveralLines | Form::ArrayOverSeveralLines);
        let space = |random: &mut Random| if has_breaks && random.below(3) == 0 { *random.pick(&["\n", "\n  ", "\r\n\t"]) } else { space(random) };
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
                Some(value) if matches!(columns[column].ty, Type::Date | Type::Time) => string(&value.to_string(), random),
                Some(time) if matches!(columns[column].ty, Type::Timestamp | Type::TimestampNs) => {
                    let time = time.to_string().replace(' ', random.pick(&[" ", "T"]));
                    string(&time, random)
                }
                // The first ones say that all of them are moments.
                Some(time) if columns[column].ty.zone().is_some() => {
                    let time = written_moment(&time.to_string().replace(' ', random.pick(&[" ", "T"])), row < 10, random);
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
        let end = match form {
            Form::Lines => *random.pick(&["\n", "\n", "\n", "\r\n", " \n", "\n\n", "\n \t\r\n"]),
            Form::Glued | Form::OverSeveralLines => random.pick(&["", "", " ", "\n", " \n\n"]),
            Form::Array | Form::ArrayOverSeveralLines => "",
        };
        let comma = if end.is_empty() && !is_first && form != Form::Glued && form != Form::OverSeveralLines { format!("{},", space(random)) } else { String::new() };
        // The first object says whether there are any with several lines.
        let inside = if has_breaks && is_first { "\n" } else { space(random) };
        *files.last_mut().unwrap() += &format!("{comma}{}{{{inside}{line}{}}}{end}", space(random), space(random));
        is_first = false;
    }
    end(files.last_mut().unwrap(), form, random);
    // The last line doesn't need a line break.
    for file in files.iter_mut().filter(|_| random.below(2) == 0) {
        file.truncate(file.trim_end().len());
    }
    if random.below(2) == 0 {
        files[0].insert(0, '\u{feff}');
    }
    files
}

fn end(file: &mut String, form: Form, random: &mut Random) {
    if matches!(form, Form::Array | Form::ArrayOverSeveralLines) {
        *file += random.pick(&["]", "\n]\n", " ]  \r\n"]);
    }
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

pub fn select(file: &str, sql: &str) -> runtime::Result<Vec<Vec<Option<String>>>> {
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
        let engine = engine_with(100, Filtering::Adaptive);
        let ty = open(&engine, LineFormat::Json, &[&file], false).unwrap().schema().facts.columns[0].ty;
        (ty, select(&file, "SELECT x FROM t").unwrap().into_iter().map(|mut row| row.swap_remove(0).unwrap_or("NULL".into())).collect::<Vec<_>>())
    };
    let with_zone = Type::TimestampTz(Zone::utc());
    for (values, ty, expected) in [
        (&["1", "null", "-5"][..], Type::Int64, &["1", "NULL", "-5"][..]),
        (&["1", "2.5"], Type::Float64, &["1.0", "2.5"]),
        (&["1", "123456789012345678901234567890"], Type::Float64, &["1.0", "1.2345678901234568e+29"]),
        (&["true", "false"], Type::Boolean, &["true", "false"]),
        (&["\"2020-01-31\"", "null"], Type::Date, &["2020-01-31", "NULL"]),
        (&["\"2020-01-31\"", "\"x\\n\""], Type::Text, &["2020-01-31", "x\n"]),
        (&["\"2020-01-31T10:20:30.5Z\"", "null", "\"2020-01-31 10:20\""], with_zone, &["2020-01-31 10:20:30.5+00", "NULL", "2020-01-31 10:20:00+00"]),
        (&["\"2020-01-31\"", "\"2020\\u002d01-31 01:20:30+02:00\""], with_zone, &["2020-01-31 00:00:00+00", "2020-01-30 23:20:30+00"]),
        (&["\"10:20:30\"", "\"23:59:59.5\""], Type::Time, &["10:20:30", "23:59:59.5"]),
        (&["\"10:20:30\"", "\"23:59:59.123456789\""], Type::TimeNs, &["10:20:30", "23:59:59.123456789"]),
        (&["\"2020-01-31 10:20:30\"", "\"2020-01-31T10:20:30.123456789\""], Type::TimestampNs, &["2020-01-31 10:20:30", "2020-01-31 10:20:30.123456789"]),
        (&["\"2020-01-31 10:20:30\"", "\"10:20:30\""], Type::Text, &["2020-01-31 10:20:30", "10:20:30"]),
        (&["\"2020-01-31 10:20:30\"", "5"], Type::Json, &["\"2020-01-31 10:20:30\"", "5"]),
        (&["\"1\"", "\"2\""], Type::Text, &["1", "2"]),
        // Values of several kinds stay as they are in the file.
        (&["1", "\"x \\\"y\\\"\"", "2.50", "null"], Type::Json, &["1", "\"x \\\"y\\\"\"", "2.50", "NULL"]),
        (&["true", "1"], Type::Json, &["true", "1"]),
        (&["\"2020-01-31\"", "5"], Type::Json, &["\"2020-01-31\"", "5"]),
        (&["{\"b\" :1}", "[1, \"a\\\"]\"]", "\"s\""], Type::Json, &["{\"b\" :1}", "[1, \"a\\\"]\"]", "\"s\""]),
        (&["null", "null"], Type::Json, &["NULL", "NULL"]),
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
    let mut engine = with_lines(Options { threads: 1, ..Default::default() }, LineOptions { sample: 1, ..Default::default() });
    engine.add("t", open(&engine, LineFormat::Json, &[&broken], false).unwrap());
    assert_eq!(crate::common::rows(&engine.query("SELECT sum(a), count(*) FROM t").unwrap()), [[Some(8), Some(5)]]);
    assert_eq!(error_of(engine.query("SELECT sum(b) FROM t")), "file 000, line 4 (byte 65): there should be a value");
    let lines = broken.replace("\"b\": }", "\"b\": 1}");
    engine.add("t", open(&engine, LineFormat::Json, &[&lines], false).unwrap());
    assert_eq!(error_of(engine.query("SELECT sum(b) FROM t")), "file 000, line 5 (byte 77): there should be a key in quotes");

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
    assert_eq!(error_of(engine.query("SELECT sum(b) FROM t")), "file 000, line 4 (byte 60): this string has no end in the same line");

    for (file, at) in [("[[{\"a\": 1}]]", 1), ("{\"a\":\n}\n", 6), ("{\"a\": 1}\n5\n", 9), ("{\"a\": 1 \"b\": 2}", 8), ("{\"a\" 1}", 5), ("{a: 1}", 1), ("{\"a\": [1}\n", 9), ("{\"a\": 1,}", 8), ("{\"a\": yes}", 6)] {
        let message = error_of(select(file, "SELECT * FROM t"));
        let line = file[..at].matches('\n').count() + 1;
        assert!(message.starts_with(&format!("file 000, line {line} (byte {at}): ")), "{file:?}: {message}");
    }
}

/// The kernel searches for keys as they are written in the sample. If a line has one in another way, it's still found.
#[test]
fn keys_that_are_written_differently_later() {
    for (first, later) in [("a", "\\u0061"), ("a/b", "a\\/b"), ("a\\/b", "a/b"), ("é", "\\u00e9"), ("\\u00e9", "é"), ("\\u00e9", "\\u00E9"), ("a\\nb", "a\\u000ab"), ("\\\"", "\\u0022")] {
        let line = |key: &str, value: usize| format!("{{\"x\": \"\\n\", \"{key}\": {value}, \"y\": [{value}]}}\n");
        let file = line(first, 1).repeat(5) + &line(later, 10) + "{\"x\": \"\", \"y\": 0}\n" + &line(first, 100);
        let mut engine = with_lines(Options { ..Default::default() }, LineOptions { sample: 2, ..Default::default() });
        let table = open(&engine, LineFormat::Json, &[&file], false).unwrap();
        let name = table.schema().names[1].replace('"', "\"\"");
        engine.add("t", table);
        for (filter, sum) in [("", 115), ("WHERE y::VARCHAR <> '[1]'", 110)] {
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
    for (piece, filtering) in [(5000, Filtering::First), (1 << 20, Filtering::Together), (1 << 20, Filtering::First)] {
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

/// Runs a query on lines that come after good ones, which give the columns. Everything that can change the way that a file is read must
/// give the same result.
fn after_good_lines(good: &str, lines: &str, sql: &str) -> runtime::Result<Vec<Vec<Option<String>>>> {
    let mut results = vec![];
    for (piece, filtering) in [(1 << 20, Filtering::Together), (1 << 20, Filtering::First), (1, Filtering::Adaptive)] {
        let lines_options = LineOptions { sample: good.lines().count(), piece, remote_piece: piece, ..Default::default() };
        let mut engine = with_lines(Options { threads: 1, filtering, ..Default::default() }, lines_options);
        engine.add("t", open(&engine, LineFormat::Json, &[&format!("{good}{lines}")], false).unwrap());
        results.push(engine.query(sql).map(|result| texts(cells(&result))));
    }
    let first = results.swap_remove(0);
    for other in results {
        match (&first, &other) {
            (Ok(first), Ok(other)) => assert_eq!(first, other, "{sql}: {lines:?}"),
            (first, other) => assert!(first.is_err() && other.is_err(), "{sql} is {first:?} or {other:?}: {lines:?}"),
        }
    }
    first
}

/// Whatever is wrong up to the last field that's needed is an error. What comes after it doesn't matter.
#[test]
fn broken_lines() {
    let good = r#"{"a": 1, "b": "TEXT", "c": 3}"#;
    let cases = [
        ("a missing comma", r#"{"a": 1 "b": "TEXT", "c": 3}"#),
        ("a missing comma after a string", r#"{"a": 1, "b": "TEXT" "c": 3}"#),
        ("two commas", r#"{"a": 1, , "b": "TEXT", "c": 3}"#),
        ("a comma at the start", r#"{, "b": "TEXT", "c": 3}"#),
        ("a missing value", r#"{"a": 1, "b": , "c": 3}"#),
        ("a missing colon", r#"{"a": 1, "b" "TEXT", "c": 3}"#),
        ("two colons", r#"{"a": 1, "b": : "TEXT", "c": 3}"#),
        ("a comma in place of a colon", r#"{"a": 1, "b", "TEXT", "c": 3}"#),
        ("a colon in place of a comma", r#"{"a": 1, "b": "TEXT": "c": 3}"#),
        ("a string without its last quote", r#"{"a": 1, "b": "TEXT, "c": 3}"#),
        ("a string without its first quote", r#"{"a": 1, "b": TEXT", "c": 3}"#),
        ("a key without quotes", r#"{"a": 1, b: "TEXT", "c": 3}"#),
        ("two values", r#"{"a": 1 hello, "b": "TEXT", "c": 3}"#),
        ("something after a string", r#"{"a": 1, "b": "TEXT" hello, "c": 3}"#),
        ("something between two fields", r#"{"a": 1, hello "b": "TEXT", "c": 3}"#),
        ("a word instead of a field", r#"{"a": 1, hello, "b": "TEXT", "c": 3}"#),
        ("a bracket too many", r#"{"a": 1}, "b": "TEXT", "c": 3}"#),
        ("the wrong bracket", r#"["a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off before a comma", r#"{"a": 1{"a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off after a comma", r#"{"a": 1, {"a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off in a key", r#"{"a": 1, "b{"a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off after a key", r#"{"a": 1, "b"{"a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off before a value", r#"{"a": 1, "b": {"a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off in a string", r#"{"a": 1, "b": "TEXT{"a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off after a string", r#"{"a": 1, "b": "TEXT"{"a": 1, "b": "TEXT", "c": 3}"#),
        ("cut off right at the start", r#"{{"a": 1, "b": "TEXT", "c": 3}"#),
        ("the end is missing", r#"{"a": 1, "b": "TEXT""#),
    ];
    let spaces: [&dyn Fn(&str) -> String; 5] = [
        &|line| line.to_string(), &|line| line.replace(", ", ",").replace(": ", ":"), &|line| line.replace(' ', "  "), &|line| line.replace(' ', "\t \t"),
        &|line| line.replace(',', " ,").replace(':', " :").replace('}', " } ").replace('{', " { "),
    ];
    let mut noticed = 0;
    // Blocks have 64 bytes, so things that belong together are in different ones for some of these.
    for len in (0..70).step_by(7).chain([64, 128]) {
        for (i, space) in spaces.iter().enumerate() {
            let line = |line: &str| space(line).replace("TEXT", &"x".repeat(len)) + "\n";
            let good = line(good);
            assert_eq!(after_good_lines(&good, &good, "SELECT c, b FROM t").unwrap().len(), 2);
            for (name, broken) in cases {
                let broken = line(broken);
                let Err(Error::File(error)) = after_good_lines(&good, &(broken.clone() + &good), "SELECT c FROM t") else { panic!("{name} isn't noticed: {broken:?}") };
                let at: usize = error.strip_prefix("file 000, line 2 (byte ").and_then(|rest| rest.split(')').next()?.parse().ok()).unwrap_or_else(|| panic!("{error}"));
                assert!((good.len()..good.len() + broken.len()).contains(&at), "{name}, with spaces {i} and {len} bytes: {error}, in {broken:?} after {} bytes", good.len());
            }
            // The same in a nested object, of which only some values are needed.
            let nested = |line: &str| format!("{{\"n\": {}}}\n", line.trim_end());
            assert_eq!(after_good_lines(&nested(&good), &nested(&good), "SELECT n->'c', n->'nothing' FROM t").unwrap(), vec![vec![Some("3".into()), None]; 2]);
            // Whatever is noticed if the whole object is needed also has to be noticed here.
            for ((name, broken), text) in cases.into_iter().flat_map(|case| [(case, "TEXT"), (case, r"\nTEXT")]) {
                let broken = broken.replace("TEXT", text);
                let run = |sql: &str| after_good_lines(&nested(&good), &(nested(&line(&broken)) + &nested(&good)), sql);
                if run("SELECT n FROM t").is_err() {
                    noticed += 1;
                    for sql in ["SELECT n->'c' FROM t", "SELECT count(*) FROM t WHERE n->>'c' = '3' AND n->'nothing' IS NULL"] {
                        assert!(matches!(run(sql), Err(Error::File(_))), "{name} isn't noticed in a nested object: {:?}", nested(&line(&broken)));
                    }
                }
            }
            // The first field is fine in this one.
            let later = line(r#"{"a": 1, "b" "TEXT" oops,, "c": }"#);
            assert_eq!(after_good_lines(&good, &later, "SELECT a FROM t").unwrap().len(), 2);
            error_of(after_good_lines(&good, &later, "SELECT b FROM t"));
        }
    }
    // For 12 lengths, five kinds of spaces, and with and without a backslash.
    assert!(noticed >= 18 * 12 * 5 * 2, "{noticed}");
}

/// If a line is broken after the fields that a filter or a join needs, that's only an error if they keep its row.
#[test]
fn broken_lines_with_filters() {
    let line = |id: usize, end: &str| format!("{{\"id\": {id}, \"s\": \"{}\", {end}}}\n", "text ".repeat(id % 30));
    for (rows, broken) in [(10, 5), (6000, 0), (6000, 2047), (6000, 2048), (6000, 5999)] {
        let file: String = (0..rows).map(|id| line(id, if id == broken { "\"x\" 1" } else { "\"x\": 1" })).collect();
        for filtering in [Filtering::Adaptive, Filtering::First, Filtering::Together] {
            for piece in [10_000, 1 << 20] {
                let mut engine = with_lines(Options { threads: 2, filtering, ..Default::default() }, LineOptions { sample: 1, piece, remote_piece: piece, ..Default::default() });
                let good = line(7, "\"x\": 1");
                // The order of the join depends on how many rows are expected, and only one of them doesn't need the broken value.
                engine.add("t", open_as_they_are(&engine, LineFormat::Json, vec![(good + &file).into_bytes()], false).unwrap());
                // The first one doesn't have the broken line's row.
                for (name, first) in [("others", broken + 1), ("all_rows", 0)] {
                    let keys: String = (first..first + rows).map(|key| format!("{{\"key\": {}}}\n", key % (rows + 1))).collect();
                    engine.add(name, open_as_they_are(&engine, LineFormat::Json, vec![keys.into_bytes()], false).unwrap());
                }
                let run = |filter: &str| engine.query(&format!("SELECT sum(x) FROM t WHERE {filter}")).map(|result| crate::common::rows(&result));
                let join = |other: &str| engine.query(&format!("SELECT sum(x) FROM t JOIN {other} ON id = key")).map(|result| crate::common::rows(&result));
                assert_eq!(join("others").unwrap(), [[Some(rows as i128)]], "a join with {filtering:?}");
                error_of(join("all_rows"));
                for filter in [format!("id <> {broken}"), format!("id <> {broken} AND length(s) >= 0")] {
                    assert_eq!(run(&filter).unwrap(), [[Some(rows as i128)]], "{filter} with {filtering:?}");
                }
                for filter in [format!("id = {broken}"), format!("id >= {broken}"), format!("id = {broken} AND length(s) >= 0")] {
                    error_of(run(&filter));
                }
            }
        }
    }
}

/// Reads an object, and checks everything up to the end of the last value that's needed. If a key is missing, that's the whole line.
struct Strict<'a> {
    rest: &'a str,
}

/// What's wrong with a line.
#[derive(Clone, Copy, PartialEq)]
enum Broken {
    InObject,
    InNested,
}

impl Strict<'_> {
    fn peek(&mut self) -> Option<char> {
        self.rest = self.rest.trim_start_matches([' ', '\t', '\r']);
        self.rest.chars().next()
    }

    fn take(&mut self, char: char) -> Option<()> {
        self.peek().filter(|next| *next == char)?;
        self.rest = &self.rest[1..];
        Some(())
    }

    fn string(&mut self) -> Option<String> {
        self.take('"')?;
        let mut is_escaped = false;
        let end = self.rest.find(|char| {
            let is_end = char == '"' && !is_escaped;
            is_escaped = char == '\\' && !is_escaped;
            is_end
        })?;
        let text = self.rest[..end].to_string();
        self.rest = &self.rest[end + 1..];
        Some(text)
    }

    /// The values of a list, or of an object if they have keys.
    fn nested(&mut self, end: char) -> Option<()> {
        self.rest = &self.rest[1..];
        if self.peek()? == end {
            return self.take(end);
        }
        loop {
            if end == '}' {
                self.string()?;
                self.take(':')?;
            }
            self.value()?;
            if self.peek()? == end {
                return self.take(end);
            }
            self.take(',')?;
        }
    }

    fn value(&mut self) -> Option<()> {
        match self.peek()? {
            '"' => self.string().map(|_| ()),
            '{' => self.nested('}'),
            '[' => self.nested(']'),
            _ => {
                let len = self.rest.find([' ', '\t', '\r', '"', ',', ':', '[', ']', '{', '}']).unwrap_or(self.rest.len());
                self.rest = &self.rest[len..];
                (len > 0).then_some(())
            }
        }
    }

    fn object(line: &str, needed: &[&str]) -> Result<(), Broken> {
        let (mut strict, mut left) = (Strict { rest: line }, needed.to_vec());
        strict.take('{').ok_or(Broken::InObject)?;
        let mut is_first = true;
        loop {
            if !(is_first && strict.peek() == Some('}')) {
                let key = strict.string().ok_or(Broken::InObject)?;
                strict.take(':').ok_or(Broken::InObject)?;
                let is_nested = matches!(strict.peek(), Some('{' | '['));
                strict.value().ok_or(if is_nested { Broken::InNested } else { Broken::InObject })?;
                left.retain(|needed| **needed != key);
                if left.is_empty() {
                    // Nothing has to come after the last value, but it has to end.
                    return if strict.rest.is_empty() || strict.rest.starts_with([' ', '\t', '\r', ',', '}']) { Ok(()) } else { Err(Broken::InObject) };
                }
            }
            is_first = false;
            if strict.take('}').is_some() {
                return if strict.peek().is_none() { Ok(()) } else { Err(Broken::InObject) };
            }
            strict.take(',').ok_or(Broken::InObject)?;
        }
    }
}

/// Damages lines at random, and compares whether a query fails with a parser that's as strict as can be.
#[test]
fn randomly_broken_lines() {
    let random = &mut Random(11);
    let columns = ["id", "text", "tags", "n", "is_ok", "x"];
    let texts = ["", "some words", "a \\\"quote\\\"", "\\\\", "{\\\"id\\\": 1}", ", ", "x: [", "é", "\\n"];
    let good = "{\"id\": 1, \"text\": \"a\", \"tags\": [1, {\"a\": \"b\"}], \"n\": 2.5, \"is_ok\": true, \"x\": \"y\"}\n";
    let (mut fine, mut broken, mut nested, mut missed) = (0, 0, 0, 0);
    for _ in 0..1500 {
        let mut object = || {
            let text = |random: &mut Random| (0..random.below(5)).map(|_| *random.pick(&texts)).collect::<String>();
            let mut fields = vec![];
            for column in columns {
                let value = match column {
                    "id" => random.below(1000).to_string(),
                    "tags" => {
                        let values: Vec<String> = (0..random.below(4)).map(|_| match random.below(3) {
                            0 => format!("{{{}\"a\"{}:{}\"{}\"}}", space(random), space(random), space(random), text(random)),
                            1 => "[ ]".into(),
                            _ => format!("{}5", space(random)),
                        }).collect();
                        format!("[{}]", values.join(&format!("{},{}", space(random), space(random))))
                    }
                    "n" => format!("{}.5", random.below(100)),
                    "is_ok" => random.pick(&["true", "false", "null"]).to_string(),
                    _ => format!("\"{}\"", text(random)),
                };
                fields.push(format!("\"{column}\"{}:{}{value}", space(random), space(random)));
            }
            format!("{{{}{}{}}}{}", space(random), fields.join(&format!("{},{}", space(random), space(random))), space(random), space(random))
        };
        let (line, next) = (object(), object());
        let special: Vec<usize> = line.bytes().enumerate().filter(|(_, byte)| b"{}[],:\"".contains(byte)).map(|(at, _)| at).collect();
        let at = *random.pick(&special);
        let line = match random.below(5) {
            0 => format!("{}{}", &line[..at], &line[at + 1..]),
            1 => format!("{}{}", &line[..=at], &line[at..]),
            2 => format!("{}{}{}", &line[..at], random.pick(&["{", "}", "[", "]", ",", ":", "\"", " ", "x"]), &line[at + 1..]),
            3 => line[..at].to_string(),
            _ => format!("{}{next}", &line[..at]),
        };
        if line.trim().is_empty() {
            continue;
        }
        let mut needed: Vec<&str> = columns.iter().copied().filter(|_| random.below(3) == 0).collect();
        if needed.is_empty() {
            needed.push(random.pick(&columns));
        }
        let filter = if needed.contains(&"id") { "WHERE id >= 0 OR id IS NULL" } else { "" };
        let result = after_good_lines(good, &format!("{line}\n{next}\n"), &format!("SELECT {} FROM t {filter}", needed.join(", ")));
        match Strict::object(&line, &needed) {
            // The value itself can be of another type now, or have something like `\,` in it.
            Ok(()) if matches!(&result, Err(Error::File(message)) if ["in the first rows", "invalid escaped"].iter().any(|text| message.contains(text))) => {}
            Ok(()) => {
                fine += 1;
                assert_eq!(result.unwrap_or_else(|error| panic!("{error}, but this is fine for {needed:?}: {line:?}")).len(), 3);
            }
            Err(Broken::InNested) if result.is_ok() => missed += 1,
            Err(Broken::InNested) => nested += 1,
            Err(Broken::InObject) => {
                broken += 1;
                assert!(result.is_err(), "this is broken before the last of {needed:?}: {line:?}");
            }
        }
    }
    println!("{fine} lines are fine, {broken} are broken, and {nested} have a broken nested value. {missed} others also do, but aren't noticed");
    assert!(fine > 200 && broken > 400 && nested > 50 && missed < nested);
}
