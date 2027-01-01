//! Files with different columns, where all of them say together what the columns are. Compared with DuckDB, which has the same option.

use crate::{common::*, s3_server::{Answer, Server}};
use runtime::{Engine, Options, QueryResult, S3Options};
use ::lines::LineOptions;
use std::time::Duration;

/// Files in folders, on this machine and on S3.
struct Files {
    directory: Directory,
    server: Server,
}

impl Files {
    /// The commands make them, where `~` is their folder. On S3, they are found in steps of `page`.
    fn new(name: &str, commands: &[String], page: usize) -> Files {
        let directory = Directory::new(name);
        let root = directory.0.display().to_string();
        let commands: Vec<String> = commands.iter().map(|command| command.replace('~', &root)).collect();
        for folder in commands.iter().filter_map(|command| Some(command.split_once(&format!("TO '{root}/"))?.1.split_once('\'')?.0.rsplit_once('/')?.0)) {
            std::fs::create_dir_all(directory.0.join(folder)).unwrap();
        }
        outputs("SET TimeZone = 'UTC';", &commands).into_iter().zip(&commands).for_each(|(output, command)| _ = output.unwrap_or_else(|error| panic!("{command}: {error}")));
        let mut files = vec![];
        let mut folders = vec![directory.0.clone()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.push((path.strip_prefix(&directory.0).unwrap().display().to_string(), std::fs::read(&path).unwrap()));
                }
            }
        }
        Files { server: Server::start(files, page), directory }
    }

    fn engine(&self, starts_early: bool) -> Engine {
        let s3 = S3Options { endpoint: Some(self.server.url.clone()), region: Some("here".into()), sign: false, ..Default::default() };
        with_lines(Options { starts_early, s3, ..options() }, LineOptions { piece: 1000, remote_piece: 1000, ..Default::default() })
    }

    /// Compares the results of queries with DuckDB. There, `FROM t` is about these files, such as `a/*.csv`.
    fn check(&self, files: &str, queries: &[String]) -> Vec<String> {
        let function = if files.ends_with(".parquet") { "read_parquet" } else if files.ends_with(".csv") { "read_csv" } else { "read_json" };
        let query = |sql: &str, root: &str| sql.replace("FROM t", &format!("FROM {function}('{root}/{files}', union_by_name = true)"));
        let root = self.directory.0.display().to_string();
        let in_duckdb: Vec<String> = queries.iter().map(|sql| query(sql, &root)).collect();
        let mut wrong = vec![];
        for (sql, expected) in queries.iter().zip(results("SET TimeZone = 'UTC';", &in_duckdb)) {
            let expected = match expected {
                Ok(expected) => expected,
                // In CSV, a column can turn out to be something else than what was written.
                Err(_) if files.ends_with(".csv") => continue,
                Err(error) => {
                    wrong.push(format!("{files}: {sql} doesn't work in DuckDB: {error}"));
                    continue;
                }
            };
            for (engine, root, what) in [(self.engine(false), &root[..], "all files"), (self.engine(true), "s3://bucket", "the first files")] {
                let what = format!("{files}, with {what}: {sql}");
                let same = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_any_order(&what, &engine.query(&query(sql, root)).unwrap_or_else(|error| panic!("{what}: {error}")), &expected)));
                if let Err(error) = same {
                    wrong.push(error.downcast_ref::<String>().cloned().unwrap_or(what));
                }
            }
        }
        wrong
    }
}

fn shown(result: &QueryResult) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = result.rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect()).collect();
    rows.sort();
    rows
}

const TYPES: [(&str, &str); 24] = [
    ("TINYINT", "5"), ("SMALLINT", "300"), ("INTEGER", "70000"), ("BIGINT", "5000000000"), ("UTINYINT", "200"), ("USMALLINT", "60000"), ("UINTEGER", "4000000000"), ("FLOAT", "2.5"), ("DOUBLE", "1e100"),
    ("DECIMAL(5,1)", "17.5"), ("DECIMAL(9,3)", "1.125"), ("BOOLEAN", "true"), ("VARCHAR", "'x'"), ("DATE", "'2024-02-29'"), ("TIMESTAMP", "'2024-02-29 13:14:15.25'"), ("TIMESTAMPTZ", "'2024-02-29 13:14:15+00'"),
    ("TIMESTAMP_NS", "'2024-02-29 13:14:15.123456789'"), ("TIME", "'13:14:15'"), ("JSON", "'{\"a\": 1}'"), ("INTEGER[]", "[1, 2]"), ("BIGINT[]", "[5000000000]"), ("VARCHAR[]", "['x']"),
    ("STRUCT(a INTEGER, b VARCHAR)", "{'a': 1, 'b': 'x'}"), ("STRUCT(b VARCHAR, c DATE)", "{'b': 'y', 'c': DATE '2024-01-01'}"),
];

/// Two files with a column of different types. Mostly, it gets the same one as in DuckDB. If nothing else fits, it's text, where DuckDB only has an error once it finds such a value.
#[test]
fn all_types() {
    let pairs = (0..TYPES.len()).flat_map(|i| (0..TYPES.len()).map(move |j| (i, j))).filter(|(i, j)| i != j);
    // Lists and structs don't become JSON yet.
    let is_nested = |number: usize| TYPES[number].0.ends_with([']', ')']) && !TYPES[number].0.starts_with("DEC");
    let pairs: Vec<_> = pairs.filter(|(i, j)| ![(*i, *j), (*j, *i)].iter().any(|(i, j)| TYPES[*i].0 == "JSON" && is_nested(*j))).collect();
    let copy = |folder: &str, file: usize, (ty, value): (&str, &str), id: usize| format!("COPY (SELECT {id} + range AS id, CASE WHEN range <> 1 THEN ({value})::{ty} END AS a FROM range(3)) TO '~/{folder}/{file}.parquet' (FORMAT parquet)");
    let commands: Vec<String> = pairs.iter().flat_map(|(i, j)| [copy(&format!("{i}-{j}"), 1, TYPES[*i], 0), copy(&format!("{i}-{j}"), 2, TYPES[*j], 10)]).collect();
    let files = Files::new("by-name-types", &commands, 10);
    let root = files.directory.0.display().to_string();
    let source = |(i, j): (usize, usize), root: &str| format!("read_parquet('{root}/{i}-{j}/*.parquet', union_by_name = true)");
    let described: Vec<String> = pairs.iter().map(|pair| format!("SELECT column_type FROM (DESCRIBE SELECT a FROM {})", source(*pair, &root))).collect();
    let rows: Vec<String> = pairs.iter().map(|pair| format!("SELECT id, a FROM {}", source(*pair, &root))).collect();
    let [described, rows] = [described, rows].map(|queries| results("SET TimeZone = 'UTC';", &queries));
    let (mut wrong, mut compared, mut as_text) = (vec![], 0, vec![]);
    for ((pair, ty), rows) in pairs.iter().zip(described).zip(rows) {
        let [first, second] = [pair.0, pair.1].map(|number| TYPES[number].0);
        for (starts_early, root) in [(false, &root[..]), (true, "s3://bucket")] {
            let engine = files.engine(starts_early);
            let (types, ours) = (engine.query(&format!("DESCRIBE SELECT a FROM {}", source(*pair, root))), engine.query(&format!("SELECT id, a FROM {}", source(*pair, root))));
            let what = format!("{first} and {second}");
            let ty = &ty.as_ref().unwrap()[0][0];
            match (types.map(|types| cells(&types)[0][1].clone()), ours, &rows) {
                (Ok(own), Ok(ours), Ok(rows)) => {
                    let is_decimal = |ty: &Option<Cell>| matches!(ty, Some(Cell::Text(ty)) if ty.starts_with("DECIMAL"));
                    // DuckDB loses the nanoseconds or the zone, and any JSON can be text.
                    let is_better = [first, second].contains(&"TIMESTAMPTZ") && [first, second].contains(&"TIMESTAMP_NS") || [first, second].contains(&"JSON");
                    if own != *ty && !(is_decimal(&own) && is_decimal(ty)) {
                        wrong.extend((!is_better).then(|| format!("{what}: {own:?}, and in DuckDB {ty:?}")));
                        continue;
                    }
                    let same = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check_any_order(&what, &ours, rows)));
                    wrong.extend(same.err().map(|error| error.downcast_ref::<String>().cloned().unwrap_or_default()));
                    compared += 1;
                }
                (Err(error), _, Ok(rows)) | (_, Err(error), Ok(rows)) => wrong.push(format!("{what}: {error}, and in DuckDB: {rows:?}")),
                (_, Ok(ours), Err(_)) => as_text.push((what, shown(&ours)[0][1].clone())),
                _ => {}
            }
        }
    }
    wrong.dedup();
    assert!(wrong.is_empty(), "{compared} are the same, but:\n{}", wrong.join("\n"));
    assert!(compared > 300 && as_text.contains(&("INTEGER and DATE".into(), "70000".into())), "{compared} are the same, and these are text: {as_text:?}");
}

/// A column that a random file can have.
fn random_column(random: &mut Random, name: &str, has_nulls: bool) -> String {
    let number = |random: &mut Random| random.pick(&["(range % 100)::TINYINT", "(range * 7)::INTEGER", "range * 1000000", "range / 4", "(range * 3)::SMALLINT", "(range % 7)::DECIMAL(6,2)"]).to_string();
    let any = |random: &mut Random, numbers: bool| if numbers { number(random) } else { random.pick(&["'t' || range % 9", "range::VARCHAR", "repeat('long', range::INT % 9)"]).to_string() };
    let value = match name {
        "n" | "m" => any(random, true),
        "s" => any(random, false),
        "mixed" => {
            let are_numbers = random.below(2) == 0;
            any(random, are_numbers)
        }
        "day" => random.pick(&["DATE '2024-01-01' + (range % 50)::INT", "TIMESTAMP '2024-01-01 10:00:00' + to_hours(range)"]).to_string(),
        "list" => format!("[{}, NULL]", any(random, true)),
        "of" => {
            let fields: Vec<String> = ["a", "b", "c"].iter().filter_map(|field| (random.below(3) > 0).then(|| format!("'{field}': {}", any(random, *field != "b")))).collect();
            if fields.is_empty() { "{'a': range}".into() } else { format!("{{{}}}", fields.join(", ")) }
        }
        _ => format!("MAP {{'k' || range % 3: {}}}", any(random, true)),
    };
    let nulls = if has_nulls { *random.pick(&[0, 0, 3, 1]) } else { 0 };
    if nulls == 0 { value } else { format!("CASE WHEN range % {nulls} > 0 THEN {value} END") }
}

#[test]
fn random_files() {
    let random = &mut Random(41);
    let (mut commands, mut folders) = (vec![], vec![]);
    for folder in 0..60 {
        let ending = ["parquet", "parquet", "csv", "json"][folder % 4];
        let names = ["id", "n", "m", "s", "mixed", "day", "list", "of", "map"];
        let names = if ending == "parquet" { &names[..] } else { &names[..6] };
        // At least one of them has each of these.
        let mut has = vec![false; names.len()];
        for file in 0..2 + random.below(5) {
            let mut columns: Vec<String> = vec![];
            for (number, name) in names.iter().enumerate() {
                if *name == "id" || random.below(3) > 0 {
                    has[number] = true;
                    // In JSON, that would be another field.
                    let written = if random.below(8) == 0 && ending != "json" { name.to_uppercase() } else { name.to_string() };
                    let value = match *name {
                        "id" => format!("range + {}", file * 1000),
                        // Dates and timestamps together are only text in DuckDB.
                        "day" if ending == "json" => "DATE '2024-01-01' + (range % 50)::INT".into(),
                        // Without any value, the type is JSON, and DuckDB can also calculate with that.
                        _ => random_column(random, name, ending != "json"),
                    };
                    columns.insert(random.below(columns.len() + 1), format!("{value} AS {written}"));
                }
            }
            let rows = *random.pick(&[0, 1, 5, 40, 300]);
            let rows = if ending == "parquet" { rows } else { rows.max(1) };
            let options = match ending { "csv" => "FORMAT csv, HEADER", "json" => "FORMAT json", _ => *random.pick(&["FORMAT parquet", "FORMAT parquet, ROW_GROUP_SIZE 50", "FORMAT parquet, PARQUET_VERSION v2"]) };
            commands.push(format!("COPY (SELECT {} FROM range({rows})) TO '~/{folder}/{file}.{ending}' ({options})", columns.join(", ")));
        }
        folders.push((format!("{folder}/*.{ending}"), names.iter().zip(has).filter(|(_, has)| *has).map(|(name, _)| *name).collect::<Vec<_>>()));
    }
    let files = Files::new("by-name-random", &commands, 2);
    let mut wrong = vec![];
    for (folder, names) in &folders {
        let has = |name: &str| names.contains(&name);
        let is_parquet = folder.ends_with(".parquet");
        let mut queries: Vec<String> = vec![format!("SELECT {} FROM t", names.join(", ")), "SELECT count(*), max(id) FROM t".into(), "SELECT id, id % 3 AS k FROM t WHERE id > 1000 ORDER BY id LIMIT 7".into()];
        if is_parquet {
            queries.push("SELECT * FROM t".into());
        }
        if has("n") {
            queries.extend(["SELECT count(n), min(n), max(n) FROM t", "SELECT id, n FROM t WHERE n > 20", "SELECT id FROM t WHERE n IS NULL", "SELECT n, count(*) FROM t GROUP BY n", "SELECT id, n FROM t ORDER BY n DESC NULLS LAST, id LIMIT 9", "SELECT id FROM t WHERE coalesce(n, 5) = 5"].map(Into::into));
        }
        if has("n") && has("m") {
            queries.extend(["SELECT id, n + m FROM t", "SELECT id FROM t WHERE n < m OR m IS NULL", "SELECT sum(n) AS about1 FROM t WHERE m > 10"].map(Into::into));
        }
        if has("s") {
            queries.extend(["SELECT s, count(*), max(id) FROM t GROUP BY s", "SELECT id FROM t WHERE s = 't3'", "SELECT id, length(s) FROM t WHERE s LIKE 't%' OR s IS NULL", "SELECT min(s), max(s) FROM t"].map(Into::into));
        }
        if has("mixed") && is_parquet {
            queries.extend(["SELECT id, mixed FROM t", "SELECT count(DISTINCT mixed) FROM t"].map(Into::into));
        }
        if has("day") {
            queries.push("SELECT id, day FROM t WHERE day > DATE '2024-01-10'".into());
        }
        if has("of") {
            queries.extend(["SELECT id, of FROM t", "SELECT id FROM t WHERE of IS NULL"].map(Into::into));
        }
        if has("list") {
            queries.extend(["SELECT id, len(list), list[1] FROM t", "SELECT id, unnest(list) FROM t"].map(Into::into));
        }
        if has("map") {
            queries.push("SELECT id, map['k1'] FROM t".into());
        }
        wrong.extend(files.check(folder, &queries));
    }
    assert!(wrong.is_empty(), "{} are wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// Which files are opened, and what happens if one of the later ones changes the columns.
#[test]
fn starting_early() {
    let command = |i: usize| format!("COPY (SELECT range + {} AS id, {} AS n{} FROM range(20)) TO '~/a/{i:03}.parquet' (FORMAT parquet)", i * 100, if i == 250 { "range * 5000000000" } else { "range::INTEGER" }, if i == 270 { ", 'late' AS late" } else { "" });
    let mut commands: Vec<String> = (0..300).map(command).collect();
    commands.extend((0..300).map(|i| format!("COPY (SELECT range + {} AS id, {} AS n{} FROM range(20)) TO '~/b/{i:03}.csv' (FORMAT csv, HEADER)", i * 100, if i == 250 { "range + 0.25" } else { "range" }, if i == 270 { ", 'late' AS late" } else { "" })));
    let files = Files::new("by-name-early", &commands, 40);
    files.server.answer(|_| Answer::After(Duration::from_millis(2)));
    let run = |sql: &str, folder: &str| {
        let function = if folder.ends_with("csv") { "read_csv" } else { "read_parquet" };
        let before = files.server.shared.reads.lock().unwrap().len();
        let result = files.engine(true).query(&sql.replace("FROM t", &format!("FROM {function}('s3://bucket/{folder}', union_by_name = true)")));
        (shown(&result.unwrap_or_else(|error| panic!("{sql}: {error}"))), files.server.shared.reads.lock().unwrap().len() - before)
    };
    for folder in ["a/*.parquet", "b/*.csv"] {
        // Only the first ones are needed for that.
        let (rows, requests) = run("SELECT id FROM t WHERE n >= 0 LIMIT 5", folder);
        assert!(rows.len() == 5 && requests < 150, "{folder}: {} rows, {requests} requests", rows.len());
        // A type gets larger along the way.
        let sum = if folder.starts_with('a') { (299 * 190 + 190 * 5_000_000_000u64).to_string() } else { "57005.0".into() };
        assert_eq!(run("SELECT count(*), sum(n) FROM t", folder).0, [["6000".to_string(), sum]], "{folder}");
        assert_eq!(run("SELECT count(*) FROM t WHERE n IS NOT NULL", folder).0, [["6000"]], "{folder}");
        // The first files don't have it, and there's nothing else with that name.
        assert_eq!(run("SELECT count(late), count(*) FROM t", folder).0, [["20", "6000"]], "{folder}");
        assert_eq!(run("SELECT min(id) FROM t WHERE late = 'late'", folder).0, [["27000"]], "{folder}");
        // Here there would be, so all files have to be known.
        assert_eq!(run("SELECT id + 1 AS late, late || '!' AS b FROM t ORDER BY id DESC LIMIT 1", folder).0, [["29920", "NULL"]], "{folder}");
        assert_eq!(run("SELECT 'x' AS late, count(*) FROM t GROUP BY late", folder).0, [["x", "20"], ["x", "5980"]], "{folder}");
        assert_eq!(run("SELECT * FROM t LIMIT 1", folder).0[0].len(), 3, "{folder}");
        // Files that are left out by their names still say what the columns are.
        assert_eq!(run("SELECT count(late), count(*) FROM t WHERE filename LIKE '%/00%'", folder).0, [["0", "200"]], "{folder}");
        assert_eq!(run("SELECT * FROM t WHERE filename LIKE '%/001.%' AND id = 105", folder).0, [["105", if folder.starts_with('a') { "5" } else { "5.0" }, "NULL"]], "{folder}");
    }
}

/// The same as an option for all files, in views, and the errors without it.
#[test]
fn other_ways() {
    let files = Files::new("by-name-ways", &["COPY (SELECT 1 AS a, 'x' AS b) TO '~/1.parquet'", "COPY (SELECT 2.5 AS a, DATE '2024-01-01' AS c) TO '~/2.parquet'", "COPY (SELECT 1 AS a, 'x' AS b) TO '~/1.csv'", "COPY (SELECT 2.5 AS c) TO '~/2.csv'"].map(String::from), 10);
    let root = files.directory.0.display().to_string();
    let engine = make_engine(Options { by_name: true, ..options() });
    let all = [["1.0", "x", "NULL"], ["2.5", "NULL", "2024-01-01"]];
    assert_eq!(shown(&engine.query(&format!("SELECT * FROM '{root}/*.parquet'")).unwrap()), all);
    assert_eq!(shown(&engine.query(&format!("SELECT * FROM '{root}/*.csv'")).unwrap()), [["1", "x", "NULL"], ["NULL", "NULL", "2.5"]]);
    let plain = make_engine(options());
    assert_eq!(shown(&plain.query(&format!("CREATE VIEW v AS SELECT c, a FROM read_parquet('{root}/*.parquet', union_by_name = true); SELECT a, 1 AS one, c FROM v")).unwrap()), [["1.0", "1", "NULL"], ["2.5", "1", "2024-01-01"]]);
    let error = |sql: &str, engine: &Engine| engine.query(&sql.replace('~', &root)).map(|result| shown(&result)).unwrap_err().to_string();
    let missing = error("SELECT b FROM '~/*.parquet'", &plain);
    assert!(missing.contains("2.parquet doesn't have it. The option `union_by_name` allows that"), "{missing}");
    let missing = error("SELECT b FROM '~/*.csv'", &plain);
    assert!(missing.contains("The option `union_by_name` allows that"), "{missing}");
    let missing = error("SELECT a, c FROM read_parquet('~/*.parquet', union_by_name = false)", &engine);
    assert!(missing.contains("`c`"), "{missing}");
}

/// Files can write the same name with other capital letters, also without the option, and in structs.
#[test]
fn capital_letters() {
    let files = Files::new("by-name-letters", &["COPY (SELECT 1 AS ID, {'Name': 'x'} AS s) TO '~/1.parquet'", "COPY (SELECT {'name': 'y'} AS S, 2 AS id) TO '~/2.parquet'", "COPY (SELECT 1 AS ID, 'x' AS s) TO '~/1.csv'", "COPY (SELECT 'y' AS S, 2 AS id) TO '~/2.csv'"].map(String::from), 10);
    let root = files.directory.0.display().to_string();
    let run = |sql: &str| shown(&engine().query(&sql.replace('~', &root)).unwrap());
    for option in ["", ", union_by_name = true"] {
        assert_eq!(run(&format!("SELECT id, s.name FROM read_parquet('~/*.parquet'{option}) WHERE id > 0")), [["1", "x"], ["2", "y"]]);
        assert_eq!(run(&format!("SELECT * FROM read_csv('~/*.csv'{option})")), [["1", "x"], ["2", "y"]]);
    }
}
