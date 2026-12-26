//! Keeps the times of the other engines. They take over 90% of the time of a benchmark, but don't change as long as the engine, the query and the data
//! are the same.

use super::{RUNS, Times, WARMUP, data};
use std::{
    collections::HashMap,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::Write,
    path::PathBuf,
};

/// Queries that take longer than this many ms run less often.
const LONG: f64 = 1000.0;
const RUNS_IF_LONG: usize = 3;

pub struct Others {
    file: PathBuf,
    /// By a hash of everything that they depend on, apart from the data. `None` if the engine can't run the query.
    stored: HashMap<u64, Option<Times>>,
    /// Whether to measure all of them again.
    again: bool,
}

impl Others {
    pub fn open(again: bool) -> Self {
        let file = data().join("bench/others.tsv");
        let line = |line: &str| {
            let cells: Vec<&str> = line.split('\t').collect();
            let [hash, _, _, best, median] = cells[..] else { panic!("not a line of times: {line}") };
            let times = best.parse().ok().map(|best| Times { best, median: median.parse().unwrap() });
            (u64::from_str_radix(hash, 16).unwrap(), times)
        };
        let stored = fs::read_to_string(&file).unwrap_or_default().lines().map(line).collect();
        Others { file, stored, again }
    }

    /// The times of a query, and whether they were stored already. `text` is what the engine gets, without how often it runs. `run` gets the number of runs,
    /// and returns the ms of each. It returns `None` if that's not possible.
    pub fn times(&mut self, engine: &str, query: &str, text: &str, run: impl Fn(usize) -> Option<Vec<f64>>) -> (Option<Times>, bool) {
        let program = fs::metadata(data().join("../tools/bin").join(engine)).unwrap();
        let mut hasher = DefaultHasher::new();
        (engine, program.len(), program.modified().unwrap(), text).hash(&mut hasher);
        let hash = hasher.finish();
        if !self.again && let Some(times) = self.stored.get(&hash) {
            return (*times, true);
        }
        let times = run(1).and_then(|first| measure(first[0], run));
        self.stored.insert(hash, times);
        let numbers = times.map_or("-\t-".into(), |Times { best, median }| format!("{best}\t{median}"));
        let mut file = fs::OpenOptions::new().create(true).append(true).open(&self.file).unwrap();
        writeln!(file, "{hash:016x}\t{engine}\t{query}\t{numbers}").unwrap();
        (times, false)
    }
}

/// Runs a query that took this many ms at first a few times more. The first ones don't count.
pub fn measure(first: f64, run: impl Fn(usize) -> Option<Vec<f64>>) -> Option<Times> {
    let (runs, warmups) = (if first > LONG { RUNS_IF_LONG } else { RUNS }, (WARMUP * 1000.0 / first.max(1.0)).ceil() as usize);
    run(warmups + runs).map(|times| Times::new(&times[warmups..]))
}
