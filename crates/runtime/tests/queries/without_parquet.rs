//! An engine without Parquet, which isn't a part of it. Whoever makes one can leave it out.

use crate::{common::{Directory, options}, conveniences::rows};
use runtime::{Engine, Options};

#[test]
fn other_files_work() {
    let directory = Directory::new("without-parquet");
    let path = |name: &str| directory.0.join(name).display().to_string();
    let (csv, json, parquet) = (path("orders.csv"), path("people.json"), path("orders.parquet"));
    let engine = Engine::new(Options { threads: 2, ..options() });
    for (query, file) in [("SELECT i AS id, i % 7 AS person, i * 0.5 AS price FROM range(5000) AS r(i)", &csv), ("SELECT i AS person, 'person ' || i AS name FROM range(7) AS r(i)", &json)] {
        engine.query(&format!("COPY ({query}) TO '{file}'")).unwrap();
    }
    let joined = format!("SELECT name, count(*), sum(price) FROM '{csv}' JOIN '{json}' USING (person) WHERE id >= 7 GROUP BY name ORDER BY name LIMIT 2");
    assert_eq!(rows(&engine, &joined).unwrap().1, ["person 0 714 893392.5", "person 1 714 893749.5"]);
    // Writing it is a part of the engine.
    engine.query(&format!("COPY (SELECT 1 AS a) TO '{parquet}'")).unwrap();
    let error = |sql: String| rows(&engine, &sql).unwrap_err().to_string();
    assert_eq!(error(format!("SELECT * FROM '{parquet}'")), format!("`{parquet}` is a file, but there's no format for its ending. There are some for .json, .jsonl, .ndjson, .csv, .tsv"));
    assert_eq!(error(format!("SELECT * FROM '{}'", path("nothing.parquet"))), format!("there is no table `{}`", path("nothing.parquet")));
    assert!(engine.open(&[&parquet]).is_err_and(|error| error.to_string().contains("there's no format for files with this ending")));
    println!("{}", error(format!("SELECT * FROM read_parquet('{parquet}')")));
    // The same engine with it.
    let engine = Engine::new(options()).with_format(parquet::ParquetFormat::default());
    assert_eq!(rows(&engine, &format!("SELECT * FROM '{parquet}'")).unwrap().1, ["1"]);
}
