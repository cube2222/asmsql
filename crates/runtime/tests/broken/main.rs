//! Files that nobody should trust. A query over a broken file may return anything or fail, but it must never use memory that isn't ours, run
//! forever, or crash the process.
//!
//! Each file is read in another process, which can crash. There, every larger buffer is next to memory that can't be accessed. All queries
//! run twice, and before the second time, this memory moves to the other side of the buffers, and new memory is filled with something
//! else. If the results are always different then, some of them came from outside of the file.
//!
//! `scripts/test.sh` compiles this as for a release, because debug assertions can hide the worst cases.
//!
//! - `BROKEN_PLACE` only runs the files from `places.rs` with this in their name.
//! - `BROKEN_SEED` and `BROKEN_FILES` choose the first random file, and how many there are.
//! - `BROKEN_PATH` reads all files in a directory.

#[path = "../queries/changes.rs"]
#[allow(dead_code)]
mod changes;
#[path = "../queries/common.rs"]
#[allow(dead_code)]
mod common;
#[allow(dead_code)]
mod guard;
mod handmade;
#[path = "../queries/parquet_writer.rs"]
#[allow(dead_code)]
mod parquet_writer;
mod places;
mod random;
#[path = "../queries/nested.rs"]
#[allow(dead_code)]
mod nested;
#[path = "../queries/random_columns.rs"]
#[allow(dead_code)]
mod random_columns;
#[path = "../queries/random_snappy.rs"]
#[allow(dead_code)]
mod random_snappy;
#[path = "../queries/random_zstd.rs"]
#[allow(dead_code)]
mod random_zstd;
mod run;

use run::Report;
use places::{Expected, PLACES};
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    env::var,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

#[global_allocator]
static ALLOCATOR: guard::Guard = guard::Guard;

/// How many processes run at the same time.
const PROCESSES: usize = 3;

/// Runs a function for each number, several at the same time, and returns everything that it complains about.
fn for_each(count: usize, check: impl Fn(usize) -> Vec<String> + Sync) -> Vec<String> {
    let (next, problems) = (AtomicUsize::new(0), Mutex::new(vec![]));
    std::thread::scope(|scope| {
        for _ in 0..PROCESSES {
            scope.spawn(|| {
                while let number = next.fetch_add(1, Relaxed)
                    && number < count
                {
                    let found = check(number);
                    problems.lock().unwrap().extend(found);
                }
            });
        }
    });
    problems.into_inner().unwrap()
}

/// What runs in the other process. In a normal run of all tests, it does nothing.
#[test]
fn child() {
    if let Ok(job) = var("BROKEN_JOB") {
        run::child(&job);
    }
}

#[test]
fn places() {
    let only = var("BROKEN_PLACE").ok();
    let places: Vec<_> = PLACES.iter().filter(|(name, ..)| only.as_ref().is_none_or(|only| name.contains(only))).collect();
    let problems = for_each(places.len(), |i| {
        let (name, expected, _) = places[i];
        // One for each way to filter.
        let reports = run::parent(&format!("place {name}"));
        if only.is_some() {
            reports.iter().for_each(|report| println!("{name}: {}\n{report}", report.problem().unwrap_or("safe".into())));
        }
        let problem = |report: &Report| match (expected, report.problem()) {
            (_, Some(problem)) => Some(problem),
            (_, None) if report.panics() => Some("it should be an error, and not a panic".into()),
            (Expected::Works, None) if report.fails() => Some("it's a valid file".into()),
            (Expected::Error, None) if !report.only_fails() => Some("it should be an error".into()),
            (_, None) => None,
        };
        reports.iter().filter_map(|report| Some(format!("{name}: {}\n{report}", problem(report)?))).collect()
    });
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

#[test]
fn random_files() {
    const AT_ONCE: usize = 50;
    // The module has the same name as the crate.
    let seeds = ::random::seeds("BROKEN_SEED", "BROKEN_FILES", 300);
    let (first, count) = (seeds.start as usize, seeds.count());
    let outcomes = Mutex::new(BTreeMap::<String, usize>::new());
    let problems = for_each(count.div_ceil(AT_ONCE), |i| {
        let start = first + i * AT_ONCE;
        let end = (start + AT_ONCE).min(first + count);
        let mut problems = vec![];
        let mut next = start;
        // The process ends at the first file with a problem.
        while next < end {
            let reports = run::parent(&format!("random {next} {end}"));
            next += reports.len();
            let mut outcomes = outcomes.lock().unwrap();
            reports.iter().flat_map(|report| report.outcomes()).for_each(|outcome| *outcomes.entry(outcome.into()).or_default() += 1);
            if let Some((report, problem)) = reports.last().and_then(|report| Some((report, report.problem()?))) {
                problems.push(format!("{}: {problem}\n{report}To repeat this: {}BROKEN_SEED={} BROKEN_FILES=1", report.name, ::random::repeat(), next - 1));
            }
        }
        problems
    });
    // Only visible with `--nocapture`.
    let mut outcomes: Vec<(String, usize)> = outcomes.into_inner().unwrap().into_iter().collect();
    outcomes.sort_by_key(|(_, count)| Reverse(*count));
    outcomes.iter().for_each(|(outcome, count)| println!("{count:8} queries: {outcome}"));
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}

/// Files that others have collected, if there are any.
#[test]
fn collected_files() {
    let Ok(directory) = var("BROKEN_PATH") else { return };
    let mut files: Vec<_> = Path::new(&directory).read_dir().unwrap().map(|file| file.unwrap().path()).collect();
    files.sort();
    let problems = for_each(files.len(), |i| {
        let report = run::parent(&format!("file {}", files[i].display())).swap_remove(0);
        println!("{}\n{report}", files[i].display());
        report.problem().map(|problem| format!("{}: {problem}\n{report}", files[i].display())).into_iter().collect()
    });
    assert!(problems.is_empty(), "\n{}", problems.join("\n"));
}
