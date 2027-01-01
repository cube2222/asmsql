//! Every query that we have, with all stored tables on disk that can be, and with only some of them. They have to return the same as in memory. `scripts/on_disk.py` runs this in several parts,
//! because it takes far too long for the usual tests. These queries have shapes that nobody thinks of when writing random ones.

use crate::common::make_engine;
use super::{
    common::{Cell, TOO_LONG, all_on_disk, cells, check_any_order, options, query_in_time},
    joins::tpch_query,
    orders::{random_rule, with_last},
};
use runtime::{Engine, JoinOptions, Options, QueryResult, SpillOptions, Value, give_memory_back};
use std::{
    collections::BTreeMap,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
};

/// Of larger results, only the number of rows is compared.
const MOST_ROWS: usize = 100_000;
/// The same goes for results with a text that's longer than this, such as from `string_agg` over a whole table.
const LONGEST_TEXT: usize = 1 << 20;

/// The queries of TPC-H that have no file for the benchmark.
const WITHOUT_JOINS: [(&str, &str); 2] = [
    ("Q1", "SELECT l_returnflag, l_linestatus, sum(l_quantity), sum(l_extendedprice), sum(l_extendedprice * (1 - l_discount)), sum(l_extendedprice * (1 - l_discount) * (1 + l_tax)), avg(l_quantity),
        avg(l_extendedprice), avg(l_discount), count(*) FROM lineitem WHERE l_shipdate <= DATE '1998-09-02' GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus"),
    ("Q6", "SELECT sum(l_extendedprice * l_discount) FROM lineitem WHERE l_shipdate >= DATE '1994-01-01' AND l_shipdate < DATE '1995-01-01' AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24"),
];

fn data() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../local/data").canonicalize().unwrap()
}

/// The queries of a set with their names, and the folder with its tables. Of SQLStorm, it's only the open tenth.
fn queries_of(set: &str) -> (Vec<(String, String)>, PathBuf) {
    let in_folder = |folder: PathBuf| {
        let files = std::fs::read_dir(folder).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "sql"));
        let mut queries: Vec<(String, String)> = files.map(|file| (file.file_stem().unwrap().to_str().unwrap().to_string(), std::fs::read_to_string(&file).unwrap())).collect();
        queries.sort();
        queries
    };
    let storm = data().parent().unwrap().join("sqlstorm/open");
    match set {
        // There are two other files, which make tables and indexes.
        "job" => (in_folder(data().join("job/queries")).into_iter().filter(|(name, _)| name.starts_with(|char: char| char.is_ascii_digit())).collect(), data().join("job")),
        "tpcds" => {
            let parts = include_str!("tpcds.sql").split("-- query ").skip(1).map(|part| part.split_once('\n').unwrap());
            (parts.map(|(number, sql)| (number.to_string(), sql.to_string())).collect(), data().join("tpcds/export"))
        }
        "tpch" => {
            let own = WITHOUT_JOINS.map(|(name, sql)| (name.to_string(), sql.to_string())).into_iter();
            (own.chain((2..=22).filter(|number| *number != 6).map(tpch_query)).collect(), data().join("tpch/tables"))
        }
        "storm-job" => (in_folder(storm.join("job")), data().join("job")),
        "storm-tpcds" => (in_folder(storm.join("tpcds")), data().join("tpcds/export")),
        "storm-tpch" => (in_folder(storm.join("tpch")), data().join("tpch/tables")),
        _ => panic!("there's no such set: {set}"),
    }
}

/// The rows in any order, where texts only have their letters, also in any order. If nobody says in which order `string_agg` puts its texts together, that can change.
fn letters(result: &QueryResult) -> Vec<Vec<String>> {
    let cell = |cell: Option<Cell>| match cell {
        Some(Cell::Text(text)) if text.contains(['.', 'e']) && let Ok(number) = text.parse::<f64>() => format!("{number:.7e}"),
        Some(Cell::Text(text)) => {
            let mut letters: Vec<char> = text.chars().collect();
            letters.sort_unstable();
            letters.into_iter().collect()
        }
        Some(cell) => format!("{cell:?}"),
        None => "null".to_string(),
    };
    let mut rows: Vec<Vec<String>> = cells(result).into_iter().map(|row| row.into_iter().map(cell).collect()).collect();
    rows.sort();
    rows
}

/// The query without the `LIMIT` at its end, which can leave out other rows if some count as the same.
fn without_limit(sql: &str) -> Option<&str> {
    let at = sql.to_lowercase().rfind("limit")?;
    sql[at + 5..].chars().all(|char| char.is_ascii_digit() || char.is_whitespace()).then_some(&sql[..at])
}

#[test]
#[ignore = "it takes long, and `scripts/on_disk.py` runs it"]
fn every_query_on_disk() {
    let set = std::env::var("QUERIES").unwrap_or("tpch".into());
    // Such as 2/5 for the second of five parts.
    let part = std::env::var("PART").unwrap_or("1/1".into());
    let (part, parts): (usize, usize) = part.split_once('/').map(|(part, parts)| (part.parse().unwrap(), parts.parse().unwrap())).unwrap();
    let only = std::env::var("ONLY").ok();
    let seen = std::env::var("SEEN").unwrap_or_default();
    let (queries, folder) = queries_of(&set);
    let queries: Vec<(String, String)> = queries.into_iter().skip(part - 1).step_by(parts).filter(|(name, _)| only.as_ref().is_none_or(|only| only.split(',').any(|only| only == name))).collect();
    let with_tables = |options: Options| {
        let mut engine = make_engine(Options { query_memory: 2 << 30, ..options });
        for file in std::fs::read_dir(&folder).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "parquet")) {
            engine.add(file.file_stem().unwrap().to_str().unwrap(), engine.open(&[&file]).unwrap());
        }
        engine
    };
    let in_memory = with_tables(options());
    let seed = random::number("ON_DISK", 1);
    let on_disk = |some: Option<u64>| {
        let joins = JoinOptions { on_disk: some, largest_round: 300_000, ..Default::default() };
        with_tables(Options { joins, spill: SpillOptions { block: 16 << 10..=64 << 10, ..all_on_disk(1 << 20) }, record: true, ..options() })
    };
    let ways = [("all tables on disk".to_string(), on_disk(None)), (format!("some on disk with {seed}"), on_disk(Some(seed))), (format!("some on disk with {}", seed + 1), on_disk(Some(seed + 1)))];
    // To find out whether a result is always the same.
    let rules = [with_last(0), with_last(1), with_last(2), random_rule(5), random_rule(6)];
    let others: Vec<Engine> = rules.into_iter().enumerate().map(|(number, rule)| with_tables(Options { threads: 1 + number, joins: JoinOptions { rule, ..Default::default() }, ..options() })).collect();
    let [next, compared, waited, in_parts, skipped, large] = [(); 6].map(|()| AtomicUsize::new(0));
    let (other_ways, failed) = (Mutex::new(BTreeMap::<&str, Vec<String>>::new()), Mutex::new(vec![]));
    let message = |panic: Box<dyn std::any::Any + Send>| panic.downcast_ref::<String>().cloned().unwrap_or_default();
    let check = |(name, sql): &(String, String)| {
        let sql = sql.trim().trim_end_matches(';');
        let Ok(Ok(expected)) = catch_unwind(AssertUnwindSafe(|| query_in_time(&in_memory, sql, 10))) else {
            skipped.fetch_add(1, Relaxed);
            return;
        };
        let count = expected.rows.len();
        // Each comparison has several copies of all texts.
        let has_long_texts = || expected.rows.iter().any(|row| row.flatten().any(|value| matches!(value, Value::Text(text) if text.len() > LONGEST_TEXT)));
        let is_large = count > MOST_ROWS || has_long_texts();
        large.fetch_add(is_large as usize, Relaxed);
        let rows = if is_large { vec![] } else { cells(&expected) };
        // It can have GBs of texts.
        drop(expected);
        let same = |result: &QueryResult| {
            if is_large {
                assert_eq!(result.rows.len(), count, "the number of rows");
            } else {
                check_any_order("it", result, &rows);
            }
        };
        for (way, engine) in &ways {
            let compare = || {
                let result = query_in_time(engine, sql, 60).unwrap_or_else(|error| panic!("fails: {error}"));
                let loaded: Vec<&str> = result.record.iter().filter_map(|note| note.text.split_once("which are loaded: ")).map(|(_, tables)| tables).collect();
                waited.fetch_add(!loaded.is_empty() as usize, Relaxed);
                in_parts.fetch_add(loaded.iter().flat_map(|tables| tables.split(", ")).any(|table| !table.ends_with(" in 1 parts")) as usize, Relaxed);
                same(&result);
            };
            let Err(panic) = catch_unwind(AssertUnwindSafe(compare)) else {
                compared.fetch_add(1, Relaxed);
                continue;
            };
            let error = message(panic);
            let ask = |engine: &Engine, sql: &str| catch_unwind(AssertUnwindSafe(|| query_in_time(engine, sql, 60))).ok().and_then(Result::ok);
            // Only one of the results is there at a time.
            let letters_of = |engine: &Engine, sql: &str| ask(engine, sql).filter(|result| result.rows.len() <= 3 * MOST_ROWS).map(|result| letters(&result));
            let same_letters = |sql: &str| letters_of(&in_memory, sql).is_some_and(|expected| letters_of(engine, sql) == Some(expected));
            let is_stable = || {
                let expected = letters_of(&in_memory, sql);
                others.iter().filter_map(|other| letters_of(other, sql)).all(|result| Some(result) == expected)
            };
            let reason = match without_limit(sql) {
                _ if error.starts_with("fails: ") || error.starts_with(TOO_LONG) => None,
                _ if is_large => None,
                _ if same_letters(sql) => Some("texts in another order"),
                Some(all) if same_letters(all) => Some("other rows of a LIMIT"),
                _ if !is_stable() => Some("other results in memory, too"),
                _ => None,
            };
            // Somebody has looked at these, and knows why they can return different rows. That can also be far more of them, and then they need too much memory.
            let was_seen = !error.starts_with(TOO_LONG) && seen.split(',').any(|seen| seen == format!("{set}/{name}"));
            let reason = reason.or(was_seen.then_some("a known reason"));
            match reason {
                Some(reason) => other_ways.lock().unwrap().entry(reason).or_default().push(format!("{name} with {way}")),
                None => failed.lock().unwrap().push(format!("{set}/{name}, {way}: {}", error.chars().take(3000).collect::<String>())),
            }
        }
        give_memory_back();
    };
    std::thread::scope(|scope| {
        for _ in 0..random::number("AT_ONCE", 2) {
            scope.spawn(|| while let Some(query) = queries.get(next.fetch_add(1, Relaxed)) { check(query) });
        }
    });
    let (other_ways, failed) = (other_ways.into_inner().unwrap(), failed.into_inner().unwrap());
    let counts: Vec<String> = other_ways.iter().map(|(reason, all)| format!(", {} had {reason}", all.len())).collect();
    println!("not decided: {other_ways:#?}");
    println!(
        "RESULT {set} {part}/{parts}: {} queries, {} not compared because they have no result in memory within 10 s and 2 GB, {} only by their number of rows, {} comparisons were the same, {} had rows that waited, {} loaded a table in several parts, {} failed{}",
        queries.len(), skipped.into_inner(), large.into_inner(), compared.into_inner(), waited.into_inner(), in_parts.into_inner(), failed.len(), counts.concat(),
    );
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
