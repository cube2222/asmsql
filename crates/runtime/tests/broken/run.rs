//! Runs queries over broken files in a process of its own, and finds out how that went.

use crate::{
    common::{Row, cells, make_engine, with_parquet},
    places::{PLACES, Place, SECRET},
    random,
};
use ::random::guard::{self, Side, TOO_MUCH_MEMORY};
use runtime::{BoxFuture, End, Engine, Error, Filtering, Options, Storage};
use parquet::{ParquetOptions, PartOptions, SkipOptions};
use std::{
    fmt, io,
    ops::Range,
    os::unix::process::ExitStatusExt,
    panic::{AssertUnwindSafe, catch_unwind, set_hook, take_hook},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

/// How many seconds of CPU time all queries over a file may take. A broken file can have 10,000 rows with the same key, and the same text of 3,000 bytes in each of them. Joining them with each other and
/// comparing both texts of each pair takes about 40 seconds.
const TIME_LIMIT: u32 = 60;

/// What starts the lines that are for the parent.
const MARK: &str = "@ ";

// ---- The process that can crash ----

/// How a query went.
#[derive(Clone, Debug, PartialEq)]
enum Outcome {
    Rows(Vec<Row>),
    Error(String),
    Panic(String),
}

pub fn child(job: &str) {
    let (kind, rest) = job.split_once(' ').unwrap();
    println!();
    match kind {
        "place" => {
            let (name, _, make) = PLACES.iter().find(|(name, ..)| *name == rest).unwrap();
            let Place { files, before, queries, is_mapped } = make();
            // Both ways to filter read columns in different ways.
            for filtering in [Filtering::Together, Filtering::First] {
                check(name, &files, &before, &queries, is_mapped, filtering);
            }
        }
        "file" => check(rest, &[std::fs::read(rest).unwrap()], &[], &[], false, Filtering::Together),
        "random" => {
            let (start, end) = rest.split_once(' ').unwrap();
            for seed in start.parse::<u64>().unwrap()..end.parse().unwrap() {
                let random::File { name, bytes, queries, filtering } = random::file(seed);
                check(&name, &[bytes], &[], &queries, false, filtering);
            }
        }
        _ => unreachable!(),
    }
    std::process::exit(0);
}

static PANIC: Mutex<String> = Mutex::new(String::new());

/// What's next to the buffers, and what's in new memory.
const KINDS_OF_MEMORY: [(Side, u8); 2] = [(Side::After, 0xc9), (Side::Before, 0x9c)];

/// With more rows than this, only queries with a limit run, because all others can take long.
const MANY_ROWS: usize = 1_000_000;

/// How often to try again if they lead to different results.
const TRIES: usize = 20;

/// What each query returns, in any order, or `None` if it fails. Which error it is can depend on timing.
type Results = Vec<(String, Option<Vec<Row>>)>;

/// Runs all queries twice. If something is wrong, the process ends.
fn check(name: &str, files: &[Vec<u8>], before: &[String], queries: &[String], is_mapped: bool, filtering: Filtering) {
    println!("{MARK}file {name}");
    let paths: Vec<PathBuf> = (0..files.len()).map(|i| PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{i}.parquet", std::process::id()))).collect();
    let run_all = |(side, pattern): (Side, u8)| {
        // A single file has no secret, but it could have the same bytes by chance.
        let is_other = side == Side::Before && files.len() > 1;
        let files: Vec<Vec<u8>> = files.iter().map(|file| if is_other { with_other_secret(file) } else { file.clone() }).collect();
        if is_mapped {
            files.iter().zip(&paths).for_each(|(bytes, path)| std::fs::write(path, bytes).unwrap());
        }
        let files: Vec<Arc<Vec<u8>>> = files.into_iter().map(Arc::new).collect();
        guard::limit_time(TIME_LIMIT);
        // They only go into the report.
        set_hook(Box::new(|info| *PANIC.lock().unwrap() = info.to_string()));
        guard::protect(side, pattern);
        let run = if is_mapped { run_mapped(&paths, queries) } else { run(&files, before, queries, filtering) };
        guard::stop_protecting();
        _ = take_hook();
        guard::limit_time(0);
        run
    };
    let runs = KINDS_OF_MEMORY.map(run_all);
    for (query, outcome) in &runs[0] {
        let text = match outcome {
            Outcome::Rows(rows) => format!("{} rows", rows.len()),
            Outcome::Error(error) => format!("error: {error}"),
            Outcome::Panic(panic) => format!("panic: {panic}"),
        };
        println!("{MARK}query {query} -- {}", text.replace('\n', " "));
    }
    let first = runs.map(results);
    let problem = difference(&first, || KINDS_OF_MEMORY.map(run_all).map(results));
    if is_mapped {
        paths.iter().for_each(|path| std::fs::remove_file(path).unwrap());
    }
    if let Some(problem) = problem {
        println!("{MARK}problem {problem}");
        std::process::exit(0);
    }
}

fn with_other_secret(file: &[u8]) -> Vec<u8> {
    let mut file = file.to_vec();
    let mut at = 0;
    while let Some(next) = file[at..].windows(8).position(|bytes| bytes == SECRET.to_le_bytes()) {
        file[at + next..][..8].fill(b'_');
        at += next + 8;
    }
    file
}

fn results(run: Vec<(String, Outcome)>) -> Results {
    let result = |outcome| if let Outcome::Rows(mut rows) = outcome { rows.sort(); Some(rows) } else { None };
    run.into_iter().map(|(query, outcome)| (query, result(outcome))).collect()
}

/// Whether something else in memory leads to another result. That can also be a coincidence: which parts of a file are read at all can depend on
/// how soon others are there, for example with `LIMIT`, and only some of them may be broken. But then, each kind of memory can also lead to the
/// result of the other one, if everything runs again.
fn difference(first: &[Results; 2], again: impl Fn() -> [Results; 2]) -> Option<String> {
    let mut different: Vec<usize> = (0..first[0].len().min(first[1].len())).filter(|query| first[0][*query] != first[1][*query]).collect();
    for _ in 0..TRIES {
        if different.is_empty() {
            return None;
        }
        let again = again();
        different.retain(|query| (0..2).all(|kind| again[kind].get(*query) != Some(&first[1 - kind][*query])));
    }
    let show = |(_, rows): &(String, Option<Vec<Row>>)| rows.as_ref().map_or("an error".into(), |rows| format!("{:?}", rows.iter().take(3).collect::<Vec<_>>()).chars().take(300).collect::<String>());
    different.first().map(|query| format!("two different results of {}: {} and {}", first[0][*query].0, show(&first[0][*query]), show(&first[1][*query])))
}

/// Runs a function, and turns a panic into an outcome.
fn outcome<T>(run: impl FnOnce() -> Result<T, Error>) -> Result<T, Outcome> {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(Outcome::Error(error.to_string())),
        Err(_) => Err(Outcome::Panic(std::mem::take(&mut PANIC.lock().unwrap()))),
    }
}

fn run(files: &[Arc<Vec<u8>>], before: &[String], queries: &[String], filtering: Filtering) -> Vec<(String, Outcome)> {
    // With a single thread, the results mostly don't depend on time.
    let skip = SkipOptions { always: true, ..Default::default() };
    let mut engine = with_parquet(Options { threads: 1, query_memory: 512 << 20, enough_known: 0, late_from: 0, filtering, ..Default::default() }, ParquetOptions { skip, parts: PartOptions { rows: 640, ..Default::default() } });
    let mut queries = queries.to_vec();
    for (number, file) in files.iter().enumerate() {
        match outcome(|| engine.open_storage("parquet", &[], vec![Arc::new(InMemory(file.clone()))])) {
            Ok(table) => {
                let schema = table.schema();
                if queries.is_empty() {
                    queries = random::queries_for(&schema.names, &schema.facts.columns.iter().map(|column| column.ty).collect::<Vec<_>>(), &mut crate::common::Random(1));
                }
                // A small file can have any number of rows, also a valid one, if a column has the same value in all of them.
                if schema.facts.most_rows > MANY_ROWS {
                    queries.retain(|query| query.contains("LIMIT"));
                }
                engine.add(if number == 0 { "t".into() } else { format!("t{number}") }, table)
            }
            Err(outcome) => return vec![("opening it".into(), outcome)],
        }
    }
    for query in before {
        engine.query(query).unwrap_or_else(|error| guard::end(&format!("{query}: {error}")));
    }
    run_queries(&engine, queries)
}

/// The last file is mapped so often that it's also right before the first one.
fn run_mapped(paths: &[PathBuf], queries: &[String]) -> Vec<(String, Outcome)> {
    let mut engine = make_engine(Options { threads: 1, enough_known: 0, ..Default::default() });
    let map_others = || paths.iter().skip(1).for_each(|path| (0..20).for_each(|_| std::mem::forget(runtime::LocalFile::open(path))));
    // The memory of the engine's own threads would also be there, so they have to exist already.
    _ = outcome(|| engine.open(&paths[1..]));
    map_others();
    match outcome(|| engine.open(&paths[..1])) {
        Ok(table) => engine.add("t", table),
        Err(outcome) => return vec![("opening it".into(), outcome)],
    }
    map_others();
    run_queries(&engine, queries.to_vec())
}

fn run_queries(engine: &Engine, queries: Vec<String>) -> Vec<(String, Outcome)> {
    let run = |query: &String| {
        println!("{MARK}start {query}");
        outcome(|| engine.query(query)).and_then(|result| outcome(|| Ok(cells(&result)))).map_or_else(|outcome| outcome, Outcome::Rows)
    };
    queries.into_iter().map(|query| (query.clone(), run(&query))).collect()
}

/// A file that isn't mapped, so that every part of it gets a buffer of its own.
struct InMemory(Arc<Vec<u8>>);

impl Storage for InMemory {
    fn name(&self) -> String {
        "broken.parquet".into()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let end = End { size: self.0.len() as u64, bytes: self.0[self.0.len().saturating_sub(len)..].to_vec().into() };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let file = self.0.clone();
        Box::pin(async move {
            for (range, buffer) in &mut ranges {
                let bytes = file.get(range.start as usize..range.end as usize).ok_or(io::ErrorKind::UnexpectedEof)?;
                buffer[..bytes.len()].copy_from_slice(bytes);
            }
            Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect())
        })
    }
}

// ---- The process that looks at the other one ----

/// What happened to a file.
#[derive(Default)]
pub struct Report {
    pub name: String,
    queries: Vec<String>,
    problem: Option<String>,
}

impl Report {
    pub fn problem(&self) -> Option<String> {
        self.problem.clone()
    }

    /// How the queries went, without what's different for each file.
    pub fn outcomes(&self) -> impl Iterator<Item = &str> {
        let outcome = |query: &'_ str| -> usize { query.find(" -- ").map_or(0, |at| at + 4) };
        self.queries.iter().map(move |query| &query[outcome(query)..]).map(|outcome| match outcome.split_once("`: ") {
            Some((_, error)) => error,
            None if outcome.ends_with(" rows") => "rows",
            None => outcome,
        })
    }

    /// Whether all queries failed. Those that only count rows may not even notice that a column is broken.
    pub fn only_fails(&self) -> bool {
        self.queries.iter().all(|query| query.starts_with("SELECT count(*) FROM t -- ") || query.contains(" -- error: ") || query.contains(" -- panic: "))
    }

    /// Whether any query failed, which is fine if the file is broken.
    pub fn fails(&self) -> bool {
        self.queries.iter().any(|query| query.contains(" -- error: ") || query.contains(" -- panic: "))
    }

    /// Whether any query ended with a panic, which would end the whole process of somebody who doesn't expect it.
    pub fn panics(&self) -> bool {
        self.queries.iter().any(|query| query.contains(" -- panic: "))
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.queries.iter().try_for_each(|query| writeln!(f, "    {}", query.chars().take(400).collect::<String>()))
    }
}

/// Does a job in another process, and returns what happened to each of its files. If something is wrong, that's about the last one.
pub fn parent(job: &str) -> Vec<Report> {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["child", "--exact", "--nocapture"]).env("BROKEN_JOB", job).stdin(Stdio::null());
    let output = command.output().unwrap();
    let mut reports: Vec<Report> = vec![];
    // The query that ran last.
    let mut last = String::new();
    for line in String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| line.strip_prefix(MARK)) {
        let (kind, text) = line.split_once(' ').unwrap();
        match kind {
            "file" => {
                reports.push(Report { name: text.into(), ..Default::default() });
                last = "opening it".into();
            }
            "start" => last = text.to_string(),
            "query" => reports.last_mut().unwrap().queries.push(text.into()),
            _ => reports.last_mut().unwrap().problem = Some(text.into()),
        }
    }
    let errors = String::from_utf8_lossy(&output.stderr);
    let problem = match (output.status.signal(), output.status.code()) {
        (Some(signal), _) => Some(guard::without_end(signal).map_or_else(|| format!("signal {signal}: {last}. {}", errors.trim()), |reason| format!("{reason}: {last}"))),
        (_, Some(TOO_MUCH_MEMORY)) => Some(format!("it needs too much memory: {last}")),
        (_, Some(0)) => None,
        (_, code) => Some(format!("it ends with {code:?}. {}", errors.trim())),
    };
    assert!(!reports.is_empty(), "{job}: {problem:?}");
    if problem.is_some() {
        reports.last_mut().unwrap().problem = problem;
    }
    reports
}
