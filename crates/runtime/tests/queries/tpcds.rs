//! TPC-DS: 99 queries over 24 tables, most of which have subqueries in all kinds of places.

use super::common::{check, results};
use compiler::Error;
use runtime::{Engine, Options};
use std::{collections::BTreeMap, path::PathBuf};

/// What some queries need that we don't have, and their numbers. The first thing counts that we don't support in each of them.
const MISSING: [(&str, &[usize]); 4] = [
    ("UNION, INTERSECT and EXCEPT", &[2, 4, 5, 8, 11, 14, 23, 27, 33, 36, 38, 49, 54, 56, 60, 66, 71, 74, 75, 76, 77, 80, 87]),
    ("window functions", &[12, 20, 44, 47, 51, 53, 57, 63, 70, 89, 98]),
    ("ROLLUP", &[18, 22, 67, 86]),
    ("stddev_samp", &[17, 39]),
];

fn queries() -> Vec<(usize, &'static str)> {
    let parts = include_str!("tpcds.sql").split("-- query ").skip(1);
    parts.map(|part| part.split_once('\n').unwrap()).map(|(number, sql)| (number.parse().unwrap(), sql)).collect()
}

/// All that we support have the same results as in DuckDB, and these are all but the ones above.
#[test]
fn tpcds() {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../local/data/tpcds/export").canonicalize().unwrap();
    let files = std::fs::read_dir(&folder).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "parquet"));
    let mut engine = Engine::new(Options::default());
    let mut setup = String::new();
    for file in files {
        let name = file.file_stem().unwrap().to_str().unwrap();
        engine.add(name, engine.open(&[&file]).unwrap());
        setup += &format!("CREATE VIEW {name} AS SELECT * FROM '{}';\n", file.display());
    }
    let mut missing: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut supported = vec![];
    for (number, sql) in queries() {
        match engine.query(sql) {
            Err(runtime::Error::Compiler(Error::Unsupported(what))) => missing.entry(reason(&what)).or_default().push(number),
            ours => supported.push((number, sql, ours)),
        }
    }
    let sql: Vec<String> = supported.iter().map(|(_, sql, _)| sql.trim_end().to_string()).collect();
    for ((number, _, ours), expected) in supported.into_iter().zip(results(&setup, &sql)) {
        check(&format!("query {number}"), ours, &expected.unwrap());
    }
    assert_eq!(missing, MISSING.map(|(what, numbers)| (what, numbers.to_vec())).into());
}

/// What's not supported, from the text of the error.
fn reason(text: &str) -> &'static str {
    let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
    match () {
        _ if has(&[" UNION ", " INTERSECT ", " EXCEPT "]) => "UNION, INTERSECT and EXCEPT",
        _ if has(&[" OVER ("]) => "window functions",
        _ if has(&["ROLLUP"]) => "ROLLUP",
        _ if has(&["stddev_samp"]) => "stddev_samp",
        _ => panic!("not supported: {text}"),
    }
}
