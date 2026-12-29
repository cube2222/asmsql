//! `MAP`: making them, looking into them, and everything that a query can do with any value.

use crate::common::*;
use compiler::Error::{NoResult, NotConverted, Unsupported};
use runtime::{Engine, Error::Compiler};
use std::path::Path;

/// From a file that DuckDB has written.
const TABLE: &str = "SELECT i AS id,
    CASE WHEN i % 11 > 0 THEN map(['a', 'b', 'c d', 'e=f'][:i % 5], ([CASE WHEN i % 7 > 0 THEN i * 3 % 100 END, i * 4 % 100, i % 9, NULL]::INTEGER[])[:i % 5]) END AS m,
    map {(i % 3)::INTEGER: {'x': i, 'y': 'z' || i % 4}} AS s,
    CASE WHEN i % 4 > 0 THEN map(['k', 'l'], [[i % 5, NULL], []]::INTEGER[][]) END AS l,
    map(['n' || i % 10, 'm'], [i / 7, 0.5]) AS d,
    map([DATE '2024-01-01', DATE '2024-01-01' + (1 + i % 3)::INTEGER], [i::SMALLINT, 5::SMALLINT]) AS e
    FROM range(2000) r(i)";

fn table(path: &Path) -> String {
    format!("COPY ({TABLE}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE 700);\nCREATE VIEW t AS SELECT * FROM read_parquet('{0}');\n", path.display())
}

#[test]
fn queries() {
    let directory = Directory::new("maps");
    let path = directory.0.join("t.parquet");
    let setup = table(&path);
    let lines = include_str!("maps.sql").lines().filter(|line| !line.starts_with("--"));
    let (ours, theirs): (Vec<&str>, Vec<String>) = lines.map(|line| line.split_once(" -- DuckDB: ").map_or((line, line.to_string()), |(ours, theirs)| (ours, theirs.to_string()))).unzip();
    let expected = results(&setup, &theirs);
    let mut engine = engine();
    engine.add("t", engine.open(&[&path]).unwrap());
    // The same with a file of our own.
    let copied = directory.0.join("copied.parquet");
    engine.query(&format!("COPY t TO '{}'", copied.display())).unwrap();
    let mut other = self::engine();
    other.add("t", other.open(&[&copied]).unwrap());
    let mut wrong = vec![];
    for (sql, expected) in ours.iter().zip(&expected) {
        let expected = expected.as_ref().unwrap_or_else(|error| panic!("{sql}: {error}"));
        for engine in [&engine, &other] {
            let compare = || if sql.contains("ORDER BY") { check(sql, engine.query(sql), expected) } else { check_any_order(sql, &engine.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}")), expected) };
            if let Err(error) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(compare)) {
                wrong.push(error.downcast_ref::<String>().cloned().unwrap_or_default().chars().take(700).collect::<String>());
            }
        }
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// Our files have the same schema as those of DuckDB.
#[test]
fn schema_of_files() {
    let directory = Directory::new("maps-schema");
    let [path, ours] = ["t.parquet", "ours.parquet"].map(|name| directory.0.join(name));
    let setup = table(&path);
    duckdb(&setup);
    let engine = engine();
    engine.query(&format!("COPY (SELECT * FROM '{}') TO '{}'", path.display(), ours.display())).unwrap();
    let schema = |path: &Path| format!("SELECT name, type, repetition_type, num_children, CASE WHEN converted_type NOT IN ('INT_32', 'INT_64') THEN converted_type END FROM parquet_schema('{}') OFFSET 1", path.display());
    let [ours, theirs] = <[Vec<Row>; 2]>::try_from(expected("", &[schema(&ours), schema(&path)])).unwrap_or_else(|_| unreachable!());
    assert_eq!(ours, theirs);
}

#[test]
fn errors() {
    let engine: Engine = engine();
    for (sql, reason) in [
        ("map([1, 1], [2, 3])", "each key of a map has to be another one"),
        ("map {'a': 1, 'a': 2}", "each key of a map has to be another one"),
        ("map([1, NULL], [2, 3])", "the key of a map can't be null"),
        ("map([1, 2], [3])", "a map needs as many values as keys"),
        ("map_from_entries([(1, 2), (1, 3)])", "each key of a map has to be another one"),
        ("map {1.4: 'x', 1.3: 'y'}::MAP(INTEGER, VARCHAR)", "each key of a map has to be another one"),
        ("map {'a': 1}::MAP(INTEGER, INTEGER)", "cannot convert"),
    ] {
        let error = engine.query(&format!("SELECT {sql}")).err().unwrap_or_else(|| panic!("{sql}"));
        assert!(matches!(error, Compiler(NoResult(_) | NotConverted(_))) && error.to_string().to_lowercase().contains(reason), "{sql}: {error}");
    }
    for sql in ["unnest(map {'a': 1})", "len(map {'a': 1})", "map {'a': 1}[1]", "map {'a': 1} + 1", "map {'a': 1} || map {'b': 1}", "map_keys([1])", "map(1, 2)", "map_from_entries([1])", "map {'a': 1}::STRUCT(a INTEGER)", "map {'a': 1} = 1", "sum(map {'a': 1})"] {
        let result = engine.query(&format!("SELECT {sql}"));
        assert!(matches!(result, Err(Compiler(Unsupported(_)))), "{sql}: {:?}", result.map(|result| result.rows.len()));
    }
}
