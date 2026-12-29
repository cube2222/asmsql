//! CSV files, and others with something else between the values.

use crate::{common::*, lines::*};
use runtime::{Engine, Error, Filtering, LineFormat, LineOptions, Options, Type, Value};

/// Writes a table in one or more files, with everything that the format allows. Also returns what's between the values.
pub fn write(columns: &[TestColumn], rows: usize, random: &mut Random) -> (LineFormat, Vec<String>) {
    let delimiter = *random.pick(&[',', '\t', ';']);
    let line_break = *random.pick(&["\n", "\r\n"]);
    // How many of 10 values are in quotes, even if they don't need it.
    let quoted = *random.pick(&[0, 2, 10]);
    let mut value = |text: &str| {
        let needs_quotes = text.contains([delimiter, '"', '\n', '\r']);
        if needs_quotes || random.below(10) < quoted { format!("\"{}\"", text.replace('"', "\"\"")) } else { text.to_string() }
    };
    let header = columns.iter().map(|column| value(&column.name)).collect::<Vec<_>>().join(&delimiter.to_string()) + line_break;
    let lines = (0..rows).map(|row| {
        let text = |column: &TestColumn| match column.value(row).map(|value| value.to_string()) {
            // The first ones say that all of them are moments.
            Some(moment) if column.ty.zone().is_some() => written_moment(&moment, row < 10, &mut Random(row as u64)),
            text => text.unwrap_or_default(),
        };
        let values = columns.iter().map(|column| value(&text(column)));
        values.collect::<Vec<_>>().join(&delimiter.to_string())
    });
    let lines: Vec<String> = lines.collect();
    let mut files = vec![header.clone()];
    for line in lines {
        if random.below(rows) < 2 {
            files.push(header.clone());
        }
        let file = files.last_mut().unwrap();
        *file += &(line + line_break);
        // Empty lines don't matter if there's more than one column.
        if random.below(20) == 0 {
            *file += line_break;
        }
    }
    // The last line doesn't need a line break.
    for file in files.iter_mut().filter(|_| random.below(2) == 0) {
        file.truncate(file.trim_end_matches(['\r', '\n']).len());
    }
    (LineFormat::Csv { delimiter: Some(delimiter as u8) }, files)
}

const COMMAS: LineFormat = LineFormat::Csv { delimiter: Some(b',') };

/// The names of the columns, and the rows, with `NULL` in place of nulls.
fn read(file: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let read = |piece: usize| {
        let mut engine = engine_with(piece, Filtering::Adaptive);
        let table = open(&engine, COMMAS, &[file], false).unwrap();
        let names = table.schema().names;
        engine.add("t", table);
        let mut rows = texts(cells(&engine.query("SELECT * FROM t").unwrap()));
        rows.sort();
        (names, rows.into_iter().map(|row| row.into_iter().map(|cell| cell.unwrap_or("NULL".into())).collect()).collect())
    };
    let all = [1, 5, 1 << 20].map(read);
    assert!(all[0] == all[1] && all[1] == all[2], "{file:?} depends on the size of the pieces: {all:?}");
    let [all, ..] = all;
    all
}

#[test]
fn values() {
    // Line breaks, delimiters and quotes in values.
    assert_eq!(read("a,b\n\"1\n2\",\"x, \"\"y\"\"\"\n\"\"\"\",\"\"\n").1, [["\"", "NULL"], ["1\n2", "x, \"y\""]]);
    // Quotes that aren't at the start of a value are just characters.
    assert_eq!(read("a,b\n1,5\" pipe\n2,6\" pipe\n3,\"z\"\n4, \"x\"\n").1, [["1", "5\" pipe"], ["2", "6\" pipe"], ["3", "z"], ["4", " \"x\""]]);
    // Too many and too few values.
    assert_eq!(read("a,b\n1,x\n2\n3,z,5\n4,\n").1, [["1", "x"], ["2", "NULL"], ["3", "z"], ["4", "NULL"]]);
    assert_eq!(read("a,b\r\n1,x\r\n\r\n2,\"y\"\r\n").1, [["1", "x"], ["2", "y"]]);
    // With a single column, an empty line is a row.
    assert_eq!(read("a\n1\n\n3\n").1, [["NULL"], ["1"], ["3"]]);
    assert_eq!(read("a,b\n\n1,2\n\n\n3,4").1, [["1", "2"], ["3", "4"]]);
    // The same after the last value that's needed.
    let file = "a,b,c\n1,\"x\ny\",\"\nz\n\"\n2,q,\"\"\"\n\"\n\"3\",\"\n\",r\n";
    for piece in [1, 10, 1 << 20] {
        for (sql, expected) in [("SELECT count(*), 0 FROM t", vec![["3", "0"]]), ("SELECT a, 0 FROM t", vec![["1", "0"], ["2", "0"], ["3", "0"]])] {
            let rows = texts(query(piece, COMMAS, file, sql).unwrap());
            assert_eq!(rows, expected.iter().map(|row| row.map(|text| Some(text.to_string())).to_vec()).collect::<Vec<_>>(), "{sql}");
        }
    }
    let message = error_of(query(10, COMMAS, "a,b\n1,x\n2,\"y\n3,z\n", "SELECT b FROM t"));
    assert_eq!(message, "file 000, line 3 (byte 10): this value starts with a quote, but there's no other one that ends it");
    // The same if that's the first value of a file that's larger than the sample.
    let engine = Engine::new(Options { lines: LineOptions { sample: 10, ..Default::default() }, ..options() });
    let file = "\"a,b\n".to_string() + &"1,x\n".repeat(100_000);
    assert!(error_of(open(&engine, COMMAS, &[file], false).map(|_| ())).contains("line 1 (byte 0): this value starts with a quote"));
}

#[test]
fn names() {
    let names = |file: &str| read(file).0.join(" ");
    assert_eq!(names("x,\"y z\"\n1,2\n"), "x y z");
    assert_eq!(names("name,city\nann,rome\n"), "name city");
    assert_eq!(names("\u{feff}a,b\n1,2\n"), "a b");
    assert_eq!(names("a,,b,a,A,a_1\n1,2,3,4,5,6\n"), "a column1 b a_1 A_2 a_1_1");
    assert_eq!(names(&["1"; 11].join(",")), (0..11).map(|i| format!("column{i:02}")).collect::<Vec<_>>().join(" "));
}

/// The first line has names if one of them doesn't fit the values below, or if everything is text.
#[test]
fn headers() {
    for (file, expected) in [
        ("x,2.5\nann,rome\nbob,paris\n", "x 2.5"),
        ("x,1\n5,6\n7,8\n", "x 1"),
        ("5\nx\ny\n", "5"),
        ("true,1\n5,2\n", "true 1"),
        ("a,\n1,2\n", "a column1"),
        ("a,b\n", "a b"),
        // Rows.
        ("ann,5\nbob,6\n", "column0 column1"),
        ("country,2019,2020\nfr,1,2\nde,3,4\n", "column0 column1 column2"),
        ("1,2\n5,x\n7,y\n", "column0 column1"),
        ("2020-01-01,5\nabc,6\n", "column0 column1"),
        (",5\na,6\n", "column0 column1"),
        ("x,5\n", "column0 column1"),
        // Numbers fit other numbers, and those that start with zeros as well, although they are text.
        ("1.5,1\n2,3\n", "column0 column1"),
        ("007,1\n5,3\n", "column0 column1"),
        ("99999999999999999999,1\n5,3\n", "column0 column1"),
    ] {
        let (names, rows) = read(file);
        assert_eq!(names.join(" "), expected, "{file:?}");
        assert_eq!(rows.len(), file.lines().count() - !expected.contains("column0") as usize, "{file:?}");
    }
    // Empty lines before that don't count, but if there's a single column, they do later.
    for start in ["\n", "\n\n\n", "\r\n\r\n", "\u{feff}\n"] {
        assert_eq!(read(&format!("{start}a,b\n1,x\n")), read("a,b\n1,x\n"), "{start:?}");
        assert_eq!(read(&format!("{start}5\n\n6\n")), (vec!["column0".into()], vec![vec!["NULL".into()], vec!["5".into()], vec!["6".into()]]), "{start:?}");
        assert_eq!(read(&format!("{start}\"a,b\",\"c\nd\"\n1,2\n")).0, ["a,b", "c\nd"], "{start:?}");
    }
}

/// The names of the columns, in a file where nobody says what's between them.
#[test]
fn delimiters() {
    let engine = engine_with(5, Filtering::Adaptive);
    let columns = |file: &str| {
        let table = open(&engine, LineFormat::Csv { delimiter: None }, &[file], false).unwrap();
        table.schema().names
    };
    for (file, expected) in [
        ("a,b\n1,2\n", vec!["a", "b"]),
        ("a|b\n1|2\n", vec!["a", "b"]),
        ("a;b\n1;2\n", vec!["a", "b"]),
        ("a\tb\n1\t2\n", vec!["a", "b"]),
        // Others in the values, with and without quotes.
        ("a;b\n1,5;2\n3;4,5\n", vec!["a", "b"]),
        ("a;b\n\"x,1;2\";3\n\"y\n,2;4\";5\n", vec!["a", "b"]),
        ("a|b,c|d\n1|x,y|2\n3|z|4\n", vec!["a", "b,c", "d"]),
        ("id,path\n1,a|b|c\n2,d|e|f\n", vec!["id", "path"]),
        ("x;y\n1,5;2,5\n3,5;4,5\n", vec!["x", "y"]),
        // More columns are better, and otherwise the first one of these.
        ("1|a,b,c\n2|d,e,5\n", vec!["1|a", "b", "c"]),
        ("1,2;3\n4,5;6\n", vec!["column0", "column1"]),
        // Some lines may have more or fewer values, but not most of them.
        ("a;b;c\n1;2;3\n4;5\n6;7;8\n", vec!["a", "b", "c"]),
        ("text\nhello; world\nbye\n", vec!["text"]),
        ("text\nhello\n", vec!["text"]),
        ("a text; with more\nx\ny\nz\n", vec!["a text; with more"]),
        ("\u{feff}\n\na;b\n1;2\n", vec!["a", "b"]),
    ] {
        assert_eq!(columns(file), expected, "{file:?}");
    }
}

/// Files of which the columns are in another order, or where some are missing.
#[test]
fn several_files() {
    // Names that come more than once are in the same order in all files.
    let mut engine = engine_with(10, Filtering::Adaptive);
    engine.add("t", open(&engine, COMMAS, &["x,x,y\n1,2,3\n", "y,x,z,X\n6,4,0,5\n"], false).unwrap());
    assert_eq!(texts(cells(&engine.query("SELECT x, x_1, y FROM t").unwrap())), [["1", "2", "3"], ["4", "5", "6"]].map(|row| row.map(|text| Some(text.to_string())).to_vec()));

    let first = "a,b,c\n1,x,1.5\n";
    for (other, expected) in [
        ("a,b,c\n2,y,2.5\n3,z,3.5\n", Ok(["2 y 2.5", "3 z 3.5"])),
        ("c,a,b\n2.5,2,y\n3.5,3,z\n", Ok(["2 y 2.5", "3 z 3.5"])),
        ("\n\nB,C,A\ny,2.5,2\nz,3.5,3", Ok(["2 y 2.5", "3 z 3.5"])),
        ("d,c,b,a\n0,2.5,\"y\",2\n,3.5,z,3\n", Ok(["2 y 2.5", "3 z 3.5"])),
        ("a,b,c,d,e\n2,y,2.5,0,0\n3,z,3.5\n", Ok(["2 y 2.5", "3 z 3.5"])),
        ("c,a\n2.5,2\n3.5,3\n", Err("there's no column `b`, which is in the first file")),
        ("x,y,z\n1,2,3\n", Err("the first line has other names than in the first file")),
        ("\"c,a\n2.5,2\n3.5,3\n", Err("this value starts with a quote, but there's no other one that ends it")),
    ] {
        for piece in [1, 4, 1 << 20] {
            // Only the first file is in the sample.
            let mut engine = Engine::new(Options { threads: 3, lines: LineOptions { sample: 1, piece, remote_piece: piece }, ..Default::default() });
            engine.add("t", open(&engine, COMMAS, &[first, other, "", first], piece == 4).unwrap());
            let run = |sql: &str| engine.query(sql).map(|result| texts(cells(&result)).into_iter().map(|row| row.into_iter().flatten().collect::<Vec<_>>().join(" ")).collect::<Vec<_>>());
            for sql in ["SELECT a, b, c FROM t", "SELECT a, b, c FROM t WHERE a > 0"] {
                match expected {
                    Ok(rows) => assert_eq!(run(sql).unwrap(), ["1 x 1.5", rows[0], rows[1], "1 x 1.5"], "{other:?}"),
                    Err(message) => assert!(error_of(run(sql)).ends_with(message), "{other:?}"),
                }
            }
            // If a query doesn't need what's missing, or doesn't get that far, nothing is wrong.
            assert_eq!(run("SELECT a FROM t LIMIT 1").unwrap(), ["1"]);
            if !matches!(expected, Err(message) if !message.contains("column")) {
                assert_eq!(run("SELECT a FROM t").unwrap(), ["1", "2", "3", "1"], "{other:?}");
                assert_eq!(run("SELECT sum(c), count(*) FROM t WHERE a > 1").unwrap(), ["6.0 2"], "{other:?}");
            }
            // The types can come from all of them.
            let mut engine = engine_with(piece, Filtering::Adaptive);
            match (open(&engine, COMMAS, &["a,b,c\n1,5,\n", other], false), expected) {
                (Err(Error::File(_)), Err(message)) => assert!(!message.contains("column")),
                (table, _) => {
                    let table = table.unwrap();
                    // The last one is the name of the file.
                    let types: Vec<Type> = table.schema().facts.columns[..3].iter().map(|column| column.ty).collect();
                    assert_eq!(types, [Type::Int64, if other.starts_with("c,a\n") { Type::Int64 } else { Type::Text }, Type::Float64]);
                    engine.add("t", table);
                    assert_eq!(cells(&engine.query("SELECT a FROM t").unwrap()).len(), 3);
                }
            }
        }
    }
}

#[test]
fn types() {
    let ty = |values: &[&str]| {
        let file = format!("x,y\n{}", values.iter().map(|value| format!("{value},\n")).collect::<String>());
        open(&engine_with(100, Filtering::Adaptive), COMMAS, &[file], false).unwrap().schema().facts.columns[0].ty
    };
    for (values, expected) in [
        (&["1", "", "-5"][..], Type::Int64), (&["1", "2.5"], Type::Float64), (&["1", "nan"], Type::Float64), (&["\"1\"", "\"2\""], Type::Int64), (&["true", "FALSE"], Type::Boolean),
        (&["2020-01-31", ""], Type::Date), (&["2020-01-31", "1"], Type::Text), (&["1", "x"], Type::Text), (&["01", "02"], Type::Text), (&["", ""], Type::Text), (&["true", "1"], Type::Text), (&["10:20:30", "", "\"23:59:59.5\""], Type::Time), (&["10:20:30", "10:20:30.1234567"], Type::TimeNs), (&["10:20:30", "10:20"], Type::Text), (&["10:20:30", "2020-01-31"], Type::Text), (&["10:20:30", "2020-01-31 10:20:30"], Type::Text),
    ] {
        assert_eq!(ty(values), expected, "{values:?}");
    }
}

#[test]
fn timestamps() {
    let read = |values: &[&str]| {
        let file = "x,n\n".to_string() + &values.iter().zip(0..).map(|(value, i)| format!("{value},{i}\n")).collect::<String>();
        let mut engine = Engine::new(Options { threads: 2, lines: LineOptions { sample: 2, ..Default::default() }, ..options() });
        let table = open(&engine, COMMAS, &[file], false).unwrap();
        let ty = table.schema().facts.columns[0].ty;
        engine.add("t", table);
        let text = |value: Option<Value>| value.map_or("NULL".into(), |value| value.to_string());
        (ty, engine.query("SELECT x FROM t").map(|result| result.rows.iter().flatten().map(text).collect::<Vec<String>>()))
    };
    let (ty, rows) = read(&[
        "2024-01-05 10:11:12", "\"2024-01-05T10:11:12.5\"", "", "2024-01-05 10:11:12.123456789", "2024-01-05T10:11:12", "2024-01-05 10:11:12.000001",
        "2024-01-05 10:11", "2024-01-05", "1969-12-31 23:59:59.999999", "0001-01-01 00:00:00", "9999-12-31 23:59:59.12345678912",
    ]);
    let times = [
        "2024-01-05 10:11:12", "2024-01-05 10:11:12.5", "NULL", "2024-01-05 10:11:12.123456", "2024-01-05 10:11:12", "2024-01-05 10:11:12.000001",
        "2024-01-05 10:11:00", "2024-01-05 00:00:00", "1969-12-31 23:59:59.999999", "0001-01-01 00:00:00", "9999-12-31 23:59:59.123456",
    ];
    assert_eq!((ty, rows.unwrap()), (Type::Timestamp, times.map(String::from).to_vec()));
    assert_eq!(read(&["2024-01-05", "2024-01-05 10:11:12"]).0, Type::Timestamp);
    assert_eq!(read(&["2024-01-05 10:11:12", "1"]).0, Type::Text);
    for wrong in ["2024-02-30 10:11:12", "2024-01-05 24:00:00", "2024-01-05 10:11:60", "10:11:12", "5"] {
        let message = error_of(read(&["2024-01-05 10:11:12", "", wrong]).1);
        assert!(message.ends_with(&format!("column `x` only has timestamps in the first rows, but this is `{wrong}`")), "{message}");
    }

    // With more than 6 digits in the sample, all of them count.
    let (ty, rows) = read(&["2024-01-05 10:11:12", "2024-01-05 10:11:12.123456789", "2024-01-05", "2024-01-05T10:11:12.0000001", "1677-09-21 00:12:43.145224194", "2024-01-05 10:11:12.1234567899"]);
    let times = ["2024-01-05 10:11:12", "2024-01-05 10:11:12.123456789", "2024-01-05 00:00:00", "2024-01-05 10:11:12.0000001", "1677-09-21 00:12:43.145224194", "2024-01-05 10:11:12.123456789"];
    assert_eq!((ty, rows.unwrap()), (Type::TimestampNs, times.map(String::from).to_vec()));
    for values in [["2024-01-05 10:11:12.123456789", "", "3024-01-05 10:11:12"], ["3024-01-05 10:11:12", "2024-01-05 10:11:12.123456789", ""]] {
        let message = error_of(read(&values).1);
        assert!(message.contains("nanoseconds, which reach from 1677 to 2262, in the first rows, but this is `3024-01-05 10:11:12`"), "{message}");
    }

    // A time zone would be lost if there was none in the sample.
    for first in ["2024-01-05 10:11:12", "2024-01-05 10:11:12.123456789"] {
        for wrong in ["2024-01-05T10:11:12Z", "2024-01-05 10:11:12.000001Z", "2024-01-05 01:11:12+02:00", "2024-01-05 01:11:12-05", "2024-01-05 10:11Z"] {
            let message = error_of(read(&[first, "", "2024-01-05 10:11:13", wrong]).1);
            assert!(message.ends_with(&format!("column `x` only has timestamps without a time zone in the first rows, but this is `{wrong}`. With a larger sample, the whole column could get a time zone")), "{message}");
            let (ty, rows) = read(&[first, wrong]);
            assert!(ty.zone().is_some() && rows.unwrap()[1].ends_with("+00"), "{wrong}");
        }
    }

    // The same queries in DuckDB.
    let random = &mut Random(1);
    let rows = 3000;
    let mut column = |name: &str, (first, last): (i64, i64)| {
        let values = (0..rows).map(|row| (row % 7 != 3).then(|| first + random.below((last - first) as usize) as i64)).collect();
        TestColumn::new(name, Type::Timestamp, values, true)
    };
    let columns = [column("times", limits(Type::Timestamp)), column("hour", (1_700_000_000_000_000, 1_700_003_600_000_000)), column("few", (0, 20))];
    let queries = [queries(&columns, "t", 5, 1), grouping_queries(&columns, "t", 2, 2)].concat();
    let directory = Directory::new("csv-timestamps-test");
    let expected = expected(&create_table(&columns, &directory.0), &queries);
    for piece in [1000, 1 << 20] {
        let (format, files) = write(&columns, rows, random);
        let mut engine = engine_with(piece, Filtering::Adaptive);
        engine.add("t", open(&engine, format, &files, false).unwrap());
        for (query, expected) in queries.iter().zip(&expected) {
            check(query, engine.query(query), expected);
        }
    }
}
