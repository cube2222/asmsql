//! Parquet files where a column has another type than in the first one, or is missing. As in DuckDB, the first file says what the type is, and only values that can't be converted to it are
//! errors.

use crate::{common::*, s3_server::Server};
use runtime::{Engine, Options, S3Options};

/// Types with several values each. In DuckDB, `1::DATE` is an error, so not all of them can be converted to all others.
const TYPES: [&str; 23] = [
    "TINYINT", "SMALLINT", "INTEGER", "BIGINT", "UTINYINT", "UINTEGER", "UBIGINT", "FLOAT", "DOUBLE", "DECIMAL(5,1)", "DECIMAL(15,3)", "BOOLEAN", "VARCHAR", "DATE", "TIMESTAMP", "TIMESTAMPTZ",
    "TIMESTAMP_NS", "TIME", "JSON", "INTEGER[]", "BIGINT[]", "VARCHAR[]", "DOUBLE[]",
];
const VALUES: [&str; 14] =
    ["0", "1", "17", "100", "2.5", "-3", "70000", "5000000000", "true", "2024-02-29", "2024-02-29 13:14:15.25", "13:14:15", "[1, 2, 300]", "[]"];

/// An engine that knows all files, and one that starts before that. For the latter, the files are `s3://bucket/<folder>/*.parquet`.
struct Both {
    directory: Directory,
    server: Server,
}

impl Both {
    fn new(directory: Directory, folders: &[String]) -> Both {
        let names = |folder: &String| -> Vec<String> {
            let files = std::fs::read_dir(directory.0.join(folder)).unwrap();
            files.map(|file| format!("{folder}/{}", file.unwrap().file_name().display())).collect()
        };
        let files = folders.iter().flat_map(names).map(|name| (name.clone(), std::fs::read(directory.0.join(&name)).unwrap())).collect::<Vec<_>>();
        Both { server: Server::start(files, if folders.len() > 1 { 1 } else { 10 }), directory }
    }

    /// The results of the same query from both.
    fn query(&self, folder: &str, sql: &str) -> [runtime::Result<runtime::QueryResult>; 2] {
        let engine = |starts_early: bool| {
            let s3 = S3Options { endpoint: Some(self.server.url.clone()), region: Some("here".into()), sign: false, ..Default::default() };
            Engine::new(Options { starts_early, s3, ..options() })
        };
        let table = |root: String| sql.replace("FROM t", &format!("FROM '{root}/{folder}/*.parquet'"));
        [engine(false).query(&table(self.directory.0.display().to_string())), engine(true).query(&table("s3://bucket".into()))]
    }
}

#[test]
fn all_types() {
    let directory = Directory::new("other-types");
    let root = directory.0.display().to_string();
    let values = VALUES.map(|value| format!("('{value}')")).join(", ");
    // The second file only has values that can be converted.
    let pairs: Vec<(&str, &str, String)> = TYPES.iter().enumerate().flat_map(|(i, from)| TYPES.iter().enumerate().filter(move |(j, _)| *j != i).map(move |(j, to)| (*from, *to, format!("{j:02}-{i:02}")))).collect();
    let setup = format!("SET TimeZone = 'UTC';\nCREATE TABLE v AS SELECT row_number() OVER () AS id, x FROM (VALUES {values}, (NULL)) AS v(x);\n");
    let mut copies = vec![];
    for (from, to, folder) in &pairs {
        std::fs::create_dir_all(directory.0.join(folder)).unwrap();
        let as_before = format!("CASE WHEN x IS NULL OR TRY_CAST(x AS {from}) IS NOT NULL THEN 1 END = 1");
        let fits = format!("(x IS NULL OR TRY_CAST(TRY_CAST(x AS {from}) AS {to}) IS NOT NULL)");
        copies.push(format!("COPY (SELECT id + 100 AS id, TRY_CAST(x AS {to}) AS a, 's' AS s FROM v) TO '{root}/{folder}/1.parquet' (FORMAT parquet)"));
        copies.push(format!("COPY (SELECT id, 7 AS more, x::{from} AS a, 't' AS s FROM v WHERE {as_before} AND {fits}) TO '{root}/{folder}/2.parquet' (FORMAT parquet)"));
    }
    // For some types, there's no cast at all, and only null is left.
    outputs(&setup, &copies).into_iter().for_each(|copied| _ = copied.unwrap());
    let has_values: Vec<String> = pairs.iter().map(|(.., folder)| format!("SELECT count(a) FROM '{root}/{folder}/2.parquet'")).collect();
    let pairs: Vec<_> = pairs.into_iter().zip(results("", &has_values)).filter(|(_, count)| count.as_ref().unwrap()[0][0] > Some(Cell::Number(0))).map(|(pair, _)| pair).collect();
    assert!(pairs.len() > 200, "only {} pairs can be converted", pairs.len());
    let folders: Vec<String> = pairs.iter().map(|(.., folder)| folder.clone()).collect();
    let both = Both::new(directory, &folders);
    let queries = |to: &str| {
        let mut queries = vec!["SELECT id, a, s FROM t".to_string(), "SELECT id FROM t WHERE a IS NOT NULL AND s = 't'".into(), "SELECT count(a), count(*) FROM t".into()];
        if !to.ends_with(']') {
            queries.push("SELECT min(a), max(a) FROM t".into());
            queries.push("SELECT a, count(*), sum(id) FROM t GROUP BY a".into());
            queries.push("SELECT id, a FROM t WHERE a = (SELECT max(a) FROM t WHERE id < 50)".into());
            queries.push("SELECT a, id FROM t ORDER BY a DESC NULLS LAST, id LIMIT 5".into());
        }
        if !to.ends_with(']') && (to.contains("INT") || to.contains("DEC") || to == "DOUBLE") {
            queries.extend(["SELECT sum(a) FROM t WHERE a > 2", "SELECT id, a + 1 FROM t WHERE a BETWEEN 1 AND 20", "SELECT id FROM t WHERE a = 17"].map(Into::into));
        }
        if to == "VARCHAR" {
            queries.extend(["SELECT length(a), id FROM t", "SELECT id FROM t WHERE a LIKE '1%'", "SELECT id FROM t WHERE a = '17' OR a = '100'", "SELECT upper(a) AS u, count(*) FROM t GROUP BY u"].map(Into::into));
        }
        queries
    };
    let all: Vec<(&(&str, &str, String), String)> = pairs.iter().flat_map(|pair| queries(pair.1).into_iter().map(move |query| (pair, query))).collect();
    let in_duckdb: Vec<String> = all.iter().map(|((.., folder), sql)| sql.replace("FROM t", &format!("FROM '{root}/{folder}/*.parquet'"))).collect();
    let is_list = |ty: &str| ty.ends_with(']');
    let mut wrong = vec![];
    for ((pair, sql), expected) in all.iter().zip(results("SET TimeZone = 'UTC';", &in_duckdb)) {
        let (from, to, folder) = pair;
        // For DuckDB, a date also has a time, but only as text in a file. And it rounds 2.5 down in JSON, but only for this type.
        if [("VARCHAR", "TIME"), ("JSON", "UBIGINT")].contains(&(*from, *to)) {
            continue;
        }
        // These are too different.
        let is_possible = *to != "JSON" && is_list(from) == is_list(to) || (*from, *to) == ("VARCHAR", "JSON");
        for (ours, mode) in both.query(folder, sql).into_iter().zip(["all files", "the first files"]) {
            let what = format!("{from} as {to}, with {mode}: {sql}");
            match (&expected, ours) {
                (_, ours) if !is_possible => {
                    // Without its values, nothing is wrong.
                    let error = ours.map(|_| ()).map_err(|error| error.to_string());
                    if !error.as_ref().is_err_and(|error| error.contains("column `a`, which isn't the same in all files")) {
                        wrong.push(format!("{what} should be an error, but it's {error:?}"));
                    }
                }
                (Ok(expected), Ok(ours)) => {
                    let same = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_any_order(&what, &ours, expected)));
                    if let Err(error) = same {
                        wrong.push(error.downcast_ref::<String>().cloned().unwrap_or(what));
                    }
                }
                (Ok(_), Err(error)) => wrong.push(format!("{what}: {error}")),
                (Err(error), Ok(_)) => wrong.push(format!("{what} works, but in DuckDB: {}", error.lines().next().unwrap_or(""))),
                (Err(_), Err(_)) => {}
            }
        }
    }
    let count = wrong.len();
    // One for each pair of types is enough to see what's wrong.
    wrong.dedup_by_key(|wrong| wrong.split(',').next().unwrap().to_string());
    assert!(wrong.is_empty(), "{count} of {} are wrong:\n{}", 2 * all.len(), wrong.join("\n"));
}

/// The error says which files are different, and which value is the problem. Queries that don't need it still work.
#[test]
fn values_that_do_not_fit() {
    let directory = Directory::new("other-types-too-large");
    let root = directory.0.display().to_string();
    let cases = [
        ("INTEGER", "5", "BIGINT", "5000000000", "column `a` is INTEGER in A, and BIGINT in B, but not all of its values fit. The option `union_by_name` allows that, and a filter about `filename` can leave out files like that"),
        ("SMALLINT", "5", "INTEGER", "70000", "column `a` is SMALLINT in A, and INTEGER in B, but a number doesn't fit in SMALLINT"),
        ("UTINYINT", "5", "SMALLINT", "-1", "column `a` is UTINYINT in A, and SMALLINT in B, but a number doesn't fit in UTINYINT"),
        ("INTEGER", "5", "VARCHAR", "'x'", "column `a` is INTEGER in A, and VARCHAR in B, but converting 'x' to INTEGER isn't possible"),
        ("INTEGER", "5", "DOUBLE", "1e10", "column `a` is INTEGER in A, and DOUBLE in B, but not all of its values fit"),
        ("DATE", "'2024-01-01'", "VARCHAR", "'soon'", "column `a` is DATE in A, and VARCHAR in B, but converting 'soon' to DATE isn't possible"),
        ("BIGINT[]", "[5]", "VARCHAR[]", "['x']", "column `a` is BIGINT[] in A, and VARCHAR[] in B, but converting 'x' to BIGINT isn't possible"),
        ("DECIMAL(4,1)", "5", "DECIMAL(9,2)", "12345.67", "column `a` is DECIMAL(4, 1) in A, and DECIMAL(9, 2) in B, but not all of its values fit"),
    ];
    let mut script = String::new();
    for (i, (first, fits, other, large, _)) in cases.iter().enumerate() {
        std::fs::create_dir(directory.0.join(i.to_string())).unwrap();
        script += &format!("COPY (SELECT r AS id, ({fits})::{first} AS a FROM range(3000) t(r)) TO '{root}/{i}/1.parquet' (FORMAT parquet);\n");
        script += &format!("COPY (SELECT 3000 + r AS id, CASE WHEN r = 2500 THEN ({large})::{other} END AS a FROM range(3000) t(r)) TO '{root}/{i}/2.parquet' (FORMAT parquet);\n");
    }
    duckdb(&script);
    let folders: Vec<String> = (0..cases.len()).map(|i| i.to_string()).collect();
    let both = Both::new(directory, &folders);
    for ((.., message), folder) in cases.iter().zip(&folders) {
        for (sql, count) in [("SELECT count(*) FROM t WHERE id % 2 = 0", 3000), ("SELECT id, a FROM t LIMIT 2000", 2000), ("SELECT a, id FROM t WHERE id < 3000", 3000)] {
            for ours in both.query(folder, sql) {
                let rows = cells(&ours.unwrap());
                assert!(rows.len() == count || rows == [[Some(Cell::Number(count as i128))]], "{folder}: {sql}");
            }
        }
        for sql in ["SELECT id, a FROM t", "SELECT count(*) FROM t WHERE a IS NOT NULL AND id % 2 = 0", "SELECT a, count(*) FROM t GROUP BY a"] {
            for (ours, root) in both.query(folder, sql).into_iter().zip([&root[..], "s3://bucket"]) {
                let message = message.replace("in A", &format!("in {root}/{folder}/1.parquet")).replace("in B", &format!("in {root}/{folder}/2.parquet"));
                let error = ours.map(|_| ()).unwrap_err().to_string();
                assert!(error.contains(&message), "{sql}: {error}");
            }
        }
    }
}

/// Many files, each with one of a few types. Only some of them have nulls or large numbers, which isn't known when the first ones are read.
#[test]
fn many_files() {
    let directory = Directory::new("other-types-of-many");
    let root = directory.0.display().to_string();
    std::fs::create_dir_all(directory.0.join("f")).unwrap();
    let random = &mut Random(5);
    let file = |i: usize| {
        let ty = if i == 0 { "INTEGER" } else { *random.pick(&["INTEGER", "INTEGER", "BIGINT", "SMALLINT", "VARCHAR", "DOUBLE", "DECIMAL(12,1)"]) };
        let (nulls, large) = (i > 20 && random.below(3) == 0, i > 30 && ty != "SMALLINT" && random.below(3) == 0);
        let value = format!("CASE WHEN {nulls} AND r % 5 = 2 THEN NULL ELSE r * {} END", if large { 100_000 } else { 3 });
        let list = format!("[({value})::{}, NULL]", if ty == "SMALLINT" { "INTEGER" } else { ty });
        format!("COPY (SELECT {i} * 1000 + r AS id, ({value})::{ty} AS a, {list} AS l, {{'x': ({value})::{ty}, 'y': r}} AS s FROM range({}) t(r)) TO '{root}/f/{i:03}.parquet' (FORMAT parquet);\n", 1 + random.below(900))
    };
    duckdb(&(0..80).map(file).collect::<String>());
    let both = Both::new(directory, &["f".into()]);
    let queries = [
        "SELECT id, a FROM t",
        "SELECT id, l, l[1], s.x FROM t WHERE a > 5",
        "SELECT count(*), count(a), sum(a), sum(s.x + 1), sum(l[1]) FROM t WHERE id % 3 = 1",
        "SELECT a, count(*) FROM t GROUP BY a",
        "SELECT a % 10 AS k, count(*), sum(id) FROM t WHERE a IS NOT NULL GROUP BY k",
        "SELECT id, a FROM t WHERE a IS NULL",
        "SELECT id, a FROM t ORDER BY a DESC NULLS LAST, id LIMIT 20",
        "SELECT min(a), max(a), count(a) FROM t",
        "SELECT t.id, o.id FROM t JOIN (SELECT * FROM t WHERE id < 1000) o ON t.a = o.a WHERE t.id > 70000",
        "SELECT id, row_number() OVER (PARTITION BY a ORDER BY id) AS n FROM t WHERE id % 100 = 0",
    ];
    let in_duckdb: Vec<String> = queries.iter().map(|sql| sql.replace("FROM t", &format!("FROM '{root}/f/*.parquet'"))).map(|sql| sql.replace("parquet' JOIN", "parquet' AS t JOIN")).collect();
    for ((sql, own), expected) in queries.iter().zip(&in_duckdb).zip(expected("", &in_duckdb)) {
        let sql = if own.contains("AS t JOIN") { sql.replacen("FROM t", "FROM t AS t", 1) } else { sql.to_string() };
        for ours in both.query("f", &sql) {
            check(&sql, ours, &expected);
        }
    }
}
