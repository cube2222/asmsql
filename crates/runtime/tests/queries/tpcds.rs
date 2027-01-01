//! TPC-DS: 99 queries over 24 tables, most of which have subqueries in all kinds of places.

use crate::common::make_engine;
use super::common::{check, results};
use runtime::Options;
use std::path::PathBuf;

fn queries() -> Vec<(usize, &'static str)> {
    let parts = include_str!("tpcds.sql").split("-- query ").skip(1);
    parts.map(|part| part.split_once('\n').unwrap()).map(|(number, sql)| (number.parse().unwrap(), sql)).collect()
}

/// All of them have the same results as in DuckDB.
#[test]
fn tpcds() {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../local/data/tpcds/export").canonicalize().unwrap();
    let files = std::fs::read_dir(&folder).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "parquet"));
    let mut engine = make_engine(Options::default());
    let mut setup = String::new();
    for file in files {
        let name = file.file_stem().unwrap().to_str().unwrap();
        engine.add(name, engine.open(&[&file]).unwrap());
        setup += &format!("CREATE VIEW {name} AS SELECT * FROM '{}';\n", file.display());
    }
    let sql: Vec<String> = queries().iter().map(|(_, sql)| sql.trim_end().to_string()).collect();
    for ((number, sql), expected) in queries().into_iter().zip(results(&setup, &sql)) {
        check(&format!("query {number}"), engine.query(sql), &expected.unwrap());
    }
}
