//! Queries over realistic data that somebody wrote to try things out, with one file for each topic in `by_hand/`. All of them return the same as in DuckDB, apart from
//! the order of the rows.
//!
//! To add one, write it into one of the files, or into a new one. Between two queries, there's a line with only a `;`.
//!
//! - The tables are those of TPC-H. `-- Tables: job` at the top of a file is for the films of the Join Order Benchmark, and `-- Tables: hits` for the visits of ClickBench.
//! - If we differ from DuckDB on purpose, a line before the query says how to write the same for DuckDB: `-- DuckDB: btrim(x, '-') → trim(x, '-')`. If that's not possible,
//!   the query belongs into one of the other tests, with the result that we expect.

use super::common::{check_any_order, results};
use runtime::{Engine, Options};
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
};

/// Splits a query from the lines before it, and returns it for us and for DuckDB.
fn for_both(text: &str) -> [String; 2] {
    let (comments, lines): (Vec<&str>, Vec<&str>) = text.lines().partition(|line| line.starts_with("--"));
    let ours = lines.join("\n").trim().to_string();
    let changes = comments.iter().filter_map(|line| line.strip_prefix("-- DuckDB: "));
    let theirs = changes.fold(ours.clone(), |query, change| {
        let (from, to) = change.split_once(" → ").expect("it says what to replace");
        assert!(query.contains(from), "`{from}` isn't in {query}");
        query.replace(from, to)
    });
    [ours, theirs]
}

/// Makes these tables ready for us, and returns how to do that in DuckDB.
fn open(tables: &str) -> (Engine, String) {
    let data = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().unwrap();
    let files: Vec<PathBuf> = match tables {
        "hits" => vec![data.join("hits/hits_0.parquet")],
        _ => {
            let folder = data.join(if tables == "tpch" { "tpch/tables" } else { tables });
            std::fs::read_dir(folder).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "parquet")).collect()
        }
    };
    let mut engine = Engine::new(Options { threads: 3, ..Default::default() });
    let mut setup = String::new();
    for file in files {
        let name = if tables == "hits" { "hits" } else { file.file_stem().unwrap().to_str().unwrap() };
        engine.add(name, engine.open(&[&file]).unwrap());
        // The texts of ClickBench aren't marked as such.
        setup += &format!("CREATE VIEW {name} AS SELECT * FROM read_parquet('{}', binary_as_string = true);\n", file.display());
    }
    (engine, setup)
}

/// With `BY_HAND=lists`, only one of the files.
#[test]
fn by_hand() {
    let folder = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let only = std::env::var("BY_HAND").ok();
    let mut files: Vec<PathBuf> = std::fs::read_dir(folder.join("tests/queries/by_hand")).unwrap().map(|file| file.unwrap().path()).collect();
    files.retain(|file| only.as_ref().is_none_or(|only| file.file_stem().unwrap() == &only[..]));
    files.sort();
    assert!(!files.is_empty(), "there's no such file");
    let (mut wrong, mut all) = (vec![], HashMap::new());
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let tables = text.lines().find_map(|line| line.strip_prefix("-- Tables: ")).unwrap_or("tpch");
        let (engine, setup) = &*all.entry(tables.to_string()).or_insert_with(|| open(tables));
        let queries: Vec<[String; 2]> = text.split("\n;\n").map(for_both).collect();
        let theirs: Vec<String> = queries.iter().map(|[_, theirs]| theirs.clone()).collect();
        for ([query, _], expected) in queries.iter().zip(results(setup, &theirs)) {
            let compare = || match (engine.query(query), expected) {
                (Ok(ours), Ok(expected)) => check_any_order(query, &ours, &expected),
                (ours, theirs) => panic!("{query}: ours: {:?}, DuckDB: {:?}", ours.err().map(|error| error.to_string()), theirs.err()),
            };
            if let Err(error) = catch_unwind(AssertUnwindSafe(compare)) {
                let error = error.downcast_ref::<String>().cloned().unwrap_or_default();
                wrong.push(format!("{}: {error}", file.file_stem().unwrap().display()));
            }
        }
        println!("{}: {} queries", file.file_stem().unwrap().display(), queries.len());
    }
    assert!(wrong.is_empty(), "{} of them are wrong:\n{}", wrong.len(), wrong.join("\n"));
}
