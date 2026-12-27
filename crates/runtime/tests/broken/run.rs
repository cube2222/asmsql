//! Runs queries over broken files in a process of its own, and finds out how that went.

use crate::{
    common::{Row, cells},
    guard::{self, Side, TOO_MUCH_MEMORY},
    places::{PLACES, Place, SECRET},
    random,
};
use runtime::{BoxFuture, End, Engine, Error, Filtering, Options, Storage};
use std::{
    fmt, io,
    ops::Range,
    os::unix::process::ExitStatusExt,
    panic::{AssertUnwindSafe, catch_unwind, set_hook, take_hook},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};

/// The most seconds that all queries over a file may take.
const TIME_LIMIT: u32 = if cfg!(debug_assertions) { 60 } else { 10 };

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
            let Place { files, queries, is_mapped } = make();
            check(name, &files, &queries, is_mapped, Filtering::Together);
        }
        "file" => check(rest, &[std::fs::read(rest).unwrap()], &[], false, Filtering::Together),
        "random" => {
            let (start, end) = rest.split_once(' ').unwrap();
            for seed in start.parse::<u64>().unwrap()..end.parse().unwrap() {
                let random::File { name, bytes, queries, filtering } = random::file(seed);
                check(&name, &[bytes], &queries, false, filtering);
            }
        }
        _ => unreachable!(),
    }
    std::process::exit(0);
}

static PANIC: Mutex<String> = Mutex::new(String::new());

/// Runs all queries twice. If something is wrong, the process ends.
fn check(name: &str, files: &[Vec<u8>], queries: &[String], is_mapped: bool, filtering: Filtering) {
    println!("{MARK}file {name}");
    unsafe { libc::alarm(TIME_LIMIT) };
    let paths: Vec<PathBuf> = (0..files.len()).map(|i| PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{}-{i}.parquet", std::process::id()))).collect();
    if is_mapped {
        files.iter().zip(&paths).for_each(|(bytes, path)| std::fs::write(path, bytes).unwrap());
    }
    let files: Vec<Arc<Vec<u8>>> = files.iter().cloned().map(Arc::new).collect();
    // From here on, panics are fine, and only go into the report.
    set_hook(Box::new(|info| *PANIC.lock().unwrap() = info.to_string()));
    let mut runs = [(Side::After, 0xc9), (Side::Before, 0x9c)].map(|(side, pattern)| {
        guard::protect(side, pattern);
        let run = if is_mapped { run_mapped(&paths, queries) } else { run(&files, queries, filtering) };
        guard::stop_protecting();
        run
    });
    _ = take_hook();
    if is_mapped {
        paths.iter().for_each(|path| std::fs::remove_file(path).unwrap());
    }
    unsafe { libc::alarm(0) };
    for (query, outcome) in &runs[0] {
        let text = match outcome {
            Outcome::Rows(rows) => format!("{} rows", rows.len()),
            Outcome::Error(error) => format!("error: {error}"),
            Outcome::Panic(panic) => format!("panic: {panic}"),
        };
        println!("{MARK}query {query} -- {}", text.replace('\n', " "));
    }
    let problem = |problem: &str| {
        println!("{MARK}problem {problem}");
        std::process::exit(0);
    };
    // Which kind of error it is can depend on timing.
    let results = runs.each_mut().map(|run| run.iter_mut().map(|(query, outcome)| (query.clone(), if let Outcome::Rows(rows) = outcome { rows.sort(); Some(rows.clone()) } else { None })).collect::<Vec<_>>());
    if let Some(((query, first), (_, second))) = results[0].iter().zip(&results[1]).find(|(first, second)| first != second) {
        let show = |rows: &Option<Vec<Row>>| rows.as_ref().map_or("an error".into(), |rows| format!("{:?}", rows.iter().take(3).collect::<Vec<_>>()).chars().take(300).collect::<String>());
        problem(&format!("two different results of {query}: {} and {}", show(first), show(second)));
    }
    let secret = SECRET.to_string();
    if format!("{:?}", results[0]).contains(&secret) {
        problem("something from another file");
    }
}

/// Runs a function, and turns a panic into an outcome.
fn outcome<T>(run: impl FnOnce() -> Result<T, Error>) -> Result<T, Outcome> {
    match catch_unwind(AssertUnwindSafe(run)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(Outcome::Error(error.to_string())),
        Err(_) => Err(Outcome::Panic(std::mem::take(&mut PANIC.lock().unwrap()))),
    }
}

fn run(files: &[Arc<Vec<u8>>], queries: &[String], filtering: Filtering) -> Vec<(String, Outcome)> {
    // With a single thread, the results don't depend on time.
    let mut engine = Engine::new(Options { threads: 1, query_memory: 512 << 20, enough_known: 0, filtering, ..Default::default() });
    let mut queries = queries.to_vec();
    for (file, name) in files.iter().zip(["t", "u"]) {
        match outcome(|| engine.open_storage(vec![Arc::new(InMemory(file.clone()))])) {
            Ok(table) => {
                if queries.is_empty() {
                    let schema = table.schema();
                    queries = random::queries_for(&schema.names, &schema.facts.columns.iter().map(|column| column.ty).collect::<Vec<_>>(), &mut crate::common::Random(1));
                }
                engine.add(name, table)
            }
            Err(outcome) => return vec![("opening it".into(), outcome)],
        }
    }
    run_queries(&engine, queries)
}

/// The last file is mapped so often that it's also right before the first one.
fn run_mapped(paths: &[PathBuf], queries: &[String]) -> Vec<(String, Outcome)> {
    let mut engine = Engine::new(Options { threads: 1, enough_known: 0, ..Default::default() });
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
    let run = |query: &String| outcome(|| engine.query(query)).and_then(|result| outcome(|| Ok(cells(&result)))).map_or_else(|outcome| outcome, Outcome::Rows);
    queries.into_iter().map(|query| (query.clone(), run(&query))).collect()
}

/// A file that isn't mapped, so that every part of it gets a buffer of its own.
struct InMemory(Arc<Vec<u8>>);

impl Storage for InMemory {
    fn name(&self) -> String {
        "broken.parquet".into()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let end = End { size: self.0.len() as u64, bytes: self.0[self.0.len().saturating_sub(len)..].to_vec() };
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

    /// Whether any query failed, which is fine if the file is broken.
    pub fn fails(&self) -> bool {
        self.queries.iter().any(|query| query.contains(" -- error: ") || query.contains(" -- panic: "))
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
    for line in String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| line.strip_prefix(MARK)) {
        let (kind, text) = line.split_once(' ').unwrap();
        match kind {
            "file" => reports.push(Report { name: text.into(), ..Default::default() }),
            "query" => reports.last_mut().unwrap().queries.push(text.into()),
            _ => reports.last_mut().unwrap().problem = Some(text.into()),
        }
    }
    let errors = String::from_utf8_lossy(&output.stderr);
    let problem = match (output.status.signal(), output.status.code()) {
        (Some(libc::SIGALRM), _) => Some("it doesn't end".to_string()),
        (Some(signal), _) => Some(format!("signal {signal}. {}", errors.trim())),
        (_, Some(TOO_MUCH_MEMORY)) => Some("it needs too much memory".into()),
        (_, Some(0)) => None,
        (_, code) => Some(format!("it ends with {code:?}. {}", errors.trim())),
    };
    assert!(!reports.is_empty(), "{job}: {problem:?}");
    if problem.is_some() {
        reports.last_mut().unwrap().problem = problem;
    }
    reports
}
