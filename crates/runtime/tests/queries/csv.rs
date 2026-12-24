//! CSV files, and others with something else between the values.

use crate::{common::*, lines::*};
use runtime::{Filtering, LineFormat, Type};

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
        let values = columns.iter().map(|column| value(&column.value(row).map_or(String::new(), |value| value.to_string())));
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
    (LineFormat::Csv { delimiter: delimiter as u8 }, files)
}

const COMMAS: LineFormat = LineFormat::Csv { delimiter: b',' };

/// The names of the columns, and the rows, with `NULL` in place of nulls.
fn read(file: &str) -> (Vec<String>, Vec<Vec<String>>) {
    let read = |piece: usize| {
        let mut engine = engine_with(piece, Filtering::Adaptive);
        let table = open(&engine, COMMAS, &[file], false).unwrap();
        let names = table.schema().columns.into_iter().map(|column| column.name).collect::<Vec<_>>();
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
    assert_eq!(message, "file 000, at byte 10: this value starts with a quote, but there's no other one that ends it");
}

#[test]
fn names() {
    let names = |file: &str| read(file).0.join(" ");
    assert_eq!(names("x,\"y z\"\n1,2\n"), "x y z");
    assert_eq!(names("name,city\nann,rome\n"), "name city");
    assert_eq!(names("\u{feff}a,b\n1,2\n"), "a b");
    assert_eq!(names("a,,b,a,A,a_1\n1,2,3,4,5,6\n"), "a column1 b a_1 A_2 a_1_1");
    // The first line is a row if there's anything but text in it.
    assert_eq!(read("ann,5\nbob,6\n"), (vec!["column0".into(), "column1".into()], vec![vec!["ann".into(), "5".into()], vec!["bob".into(), "6".into()]]));
    assert_eq!(names(&["1"; 11].join(",")), (0..11).map(|i| format!("column{i:02}")).collect::<Vec<_>>().join(" "));
    // Every file has the same names.
    let engine = engine_with(5, Filtering::Adaptive);
    assert!(open(&engine, COMMAS, &["a,b\n1,2\n", "a,b\n3,4\n"], false).is_ok());
    error_of(open(&engine, COMMAS, &["a,b\n1,2\n", "b,a\n3,4\n"], false).map(|_| ()));
}

#[test]
fn types() {
    let ty = |values: &[&str]| {
        let file = format!("x,y\n{}", values.iter().map(|value| format!("{value},\n")).collect::<String>());
        open(&engine_with(100, Filtering::Adaptive), COMMAS, &[file], false).unwrap().schema().columns[0].ty
    };
    for (values, expected) in [
        (&["1", "", "-5"][..], Type::Int64), (&["1", "2.5"], Type::Float64), (&["1", "nan"], Type::Float64), (&["\"1\"", "\"2\""], Type::Int64), (&["true", "FALSE"], Type::Boolean),
        (&["2020-01-31", ""], Type::Date), (&["2020-01-31", "1"], Type::Text), (&["1", "x"], Type::Text), (&["01", "02"], Type::Text), (&["", ""], Type::Text), (&["true", "1"], Type::Text),
    ] {
        assert_eq!(ty(values), expected, "{values:?}");
    }
}
