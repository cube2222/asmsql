//! Runs many queries over the same tables, for `scripts/sqlstorm.py`, which chooses them and compares the results with DuckDB.
//!
//! The arguments are a folder with Parquet files, a folder with queries, another one for their results, and how many seconds and GB of
//! memory a query may take. The numbers of the queries come from the standard input. For each of them, it prints its number, the best time in ms, and what
//! happened: `ok` with the number of rows, `slow`, `panic`, or `error` with the message.

#[path = "engines/quiet.rs"]
mod quiet;

use quiet::{MOST_REPEATED, Watch};
use runtime::{Cancel, Engine, Error, Options, QueryResult, give_memory_back, use_large_regions};
use std::{
    fmt::Write,
    io::stdin,
    panic::{AssertUnwindSafe, catch_unwind, set_hook},
    path::{Path, PathBuf},
    sync::mpsc::{RecvTimeoutError, channel},
    thread,
    time::{Duration, Instant},
};

/// Queries that take longer than this many ms run less often. A single run isn't enough, because it depends a lot on how fast the system provides fresh memory.
const LONG: f64 = 300.0;
const RUNS: usize = 3;
const RUNS_IF_LONG: usize = 2;

/// Larger results aren't compared, apart from their number of rows.
const MOST_ROWS: usize = 100_000;

fn main() {
    use_large_regions();
    set_hook(Box::new(|_| {}));
    let args: Vec<String> = std::env::args().skip(1).filter(|arg| !arg.starts_with("--")).collect();
    let [tables, queries, results, seconds, memory] = &args[..] else { panic!("see scripts/sqlstorm.py") };
    let limit = Duration::from_secs_f64(seconds.parse().unwrap());
    let mut engine = Engine::new(Options { query_memory: memory.parse::<usize>().unwrap() << 30, ..Options::default() }).with_format(parquet::ParquetFormat::default());
    for file in std::fs::read_dir(tables).unwrap().map(|file| file.unwrap().path()).filter(|file| file.extension().is_some_and(|extension| extension == "parquet")) {
        engine.add(file.file_stem().unwrap().to_str().unwrap(), engine.open(&[&file]).unwrap());
    }
    for number in stdin().lines().map(Result::unwrap) {
        let sql = std::fs::read_to_string(Path::new(queries).join(format!("{number}.sql"))).unwrap();
        let (mut best, mut outcome) = (f64::MAX, String::new());
        // Without waiting for a quiet machine, times are only rough.
        let repeated = if std::env::var_os("ROUGH").is_some() { 0 } else { MOST_REPEATED };
        for _ in 0..=repeated {
            let watch = Watch::start();
            let (time, new) = run(&engine, sql.trim().trim_end_matches(';'), limit, &Path::new(results).join(format!("{number}.csv")));
            (best, outcome) = (best.min(time), new);
            if watch.is_quiet() {
                break;
            }
        }
        println!("{number}\t{best:.2}\t{outcome}");
        // Otherwise, what the process keeps grows with every new query, up to many GB. This way, each query also starts in the same state.
        give_memory_back();
    }
}

fn run(engine: &Engine, sql: &str, limit: Duration, file: &PathBuf) -> (f64, String) {
    let mut best = f64::MAX;
    for run in 1.. {
        let start = Instant::now();
        let result = catch_unwind(AssertUnwindSafe(|| within(engine, sql, limit)));
        best = best.min(start.elapsed().as_secs_f64() * 1000.0);
        let result = match result {
            Ok(Ok(result)) => result,
            Ok(Err(Error::Cancelled)) => return (best, "slow\t".into()),
            Ok(Err(error)) => return (best, format!("error\t{}", error.to_string().replace(['\n', '\t'], " "))),
            Err(_) => return (best, "panic\t".into()),
        };
        if run == RUNS || run == RUNS_IF_LONG && best > LONG {
            let rows = result.rows.len();
            if rows <= MOST_ROWS {
                std::fs::write(file, csv(&result)).unwrap();
            }
            return (best, format!("ok\t{rows}"));
        }
    }
    unreachable!("it returns after a few runs")
}

/// Cancels a query that takes too long.
fn within(engine: &Engine, sql: &str, limit: Duration) -> runtime::Result<QueryResult> {
    let cancel = Cancel::new();
    let (done, wait) = channel::<()>();
    thread::scope(|scope| {
        let cancel = &cancel;
        scope.spawn(move || {
            if wait.recv_timeout(limit) == Err(RecvTimeoutError::Timeout) {
                cancel.cancel();
            }
        });
        // It's dropped in any case, also if the query panics.
        let _done = done;
        engine.query_with(sql, cancel)
    })
}

fn csv(result: &QueryResult) -> String {
    let mut text = String::new();
    for row in result.rows.iter() {
        for (i, value) in row.enumerate() {
            let comma = if i == 0 { "" } else { "," };
            match value {
                Some(value) => write!(text, "{comma}\"{}\"", value.to_string().replace('"', "\"\"")).unwrap(),
                None => write!(text, "{comma}NULL").unwrap(),
            }
        }
        text.push('\n');
    }
    text
}
