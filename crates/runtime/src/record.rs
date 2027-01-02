//! How a statement ran, for whoever wants to see that: its steps in the order in which they started, with what was decided meanwhile. Without anyone, nothing of it costs anything.
//!
//! Everything that runs has a [`Cancel`](crate::Cancel), and with that it also gets to the record. So it only says that a step starts, and what there is to say about it. What belongs to what is
//! up to the [`Recorder`].

mod layout;

pub use layout::{Line, lines};

use compiler::{Decision, Description};
use extension::{Share, counted, grouped, megabytes};
use std::{
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// A part of a statement, a step of it, or something between steps.
#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: EntryKind,
    /// How many rows came out of it, if that's known.
    pub rows: Option<usize>,
    /// After the start of the statement.
    pub start: Duration,
    pub time: Duration,
    pub details: Vec<Detail>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EntryKind {
    /// Something that runs on its own, such as a subquery. All steps after it belong to it, up to the next one. `plan` is all of it in one line.
    Part { title: String, plan: String },
    /// Reading a table, or something that happens after that, such as sorting. `then` is what happens with its rows.
    Step { scan: Option<String>, then: Vec<String> },
    /// Such as planning.
    Between(&'static str),
}

/// A line about a step.
#[derive(Clone, Debug)]
pub enum Detail {
    Scan(extension::Detail),
    Planner(Decision),
    /// A table of a join was stored: how many rows there are at most with the same key, and how they are sorted.
    Keys { most_rows: usize, sorted: Option<Sorted> },
    /// About how many rows are left of some tables, to find out which one comes next.
    Left(Vec<RowsLeft>),
    /// How many rows looked for their matches, and how long that took for each of them in nanoseconds.
    Probed { rows: usize, time: Option<f64> },
    /// The same for those that were grouped before that.
    GroupedFirst { rows: usize, time: Option<f64> },
    /// Aggregates over ranges, without going through all pairs of rows.
    RunningTotals { table: String, is_between: bool },
    /// Something didn't fit into memory. `written` and `before` are all bytes so far, with and without compression, and `limit` is how much memory was in use, and how much there is.
    Spilled { what: &'static str, parts: Share, before: u64, written: u64, limit: Option<[usize; 2]> },
    /// What was on disk was still too large, and became smaller parts.
    SplitAgain { what: &'static str, rows: usize, parts: usize },
    /// Rows whose matches are on disk, and in how many parts these tables are loaded.
    Waiting { rows: usize, tables: Vec<(String, usize)> },
    /// Not all threads had enough memory for reading. Each needs so many bytes.
    FewerThreads { threads: Share, memory: usize },
    /// How often others that had nothing to do helped with a part of a file.
    Helped(usize),
    /// Decimals have 128 bits because there can be so many rows.
    LargeDecimals { rows: usize },
    /// Files of a table that weren't opened because of their names.
    SkippedFiles { table: String, files: Share },
    /// Files were read in some batches before all of them were found.
    WhileListing { files: usize, batches: usize },
    /// What a scalar subquery stands for.
    Value(String),
    /// Something else failed or wasn't possible, so this happens now.
    Retry(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Sorted {
    /// By the start of ranges.
    Ranges,
    /// The same if no two of them with the same key overlap.
    SeparateRanges,
}

#[derive(Clone, Debug)]
pub struct RowsLeft {
    pub table: String,
    /// The tables that have filtered it before.
    pub after: Vec<String>,
    pub rows: usize,
    pub is_picked: bool,
}

impl Detail {
    /// `written` is how many bytes went to disk so far, and how many that were before compressing them.
    pub fn spilled(what: &'static str, parts: Share, [written, before]: [u64; 2]) -> Detail {
        Detail::Spilled { what, parts, before, written, limit: None }
    }
}

impl From<extension::Detail> for Detail {
    fn from(detail: extension::Detail) -> Self {
        Detail::Scan(detail)
    }
}

impl From<Decision> for Detail {
    fn from(decision: Decision) -> Self {
        Detail::Planner(decision)
    }
}

impl fmt::Display for EntryKind {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            EntryKind::Part { title, .. } => f.write_str(title),
            EntryKind::Step { scan, then } => {
                let scan = scan.as_ref().map(|table| format!("scan {table}"));
                f.write_str(&scan.iter().chain(then).map(|step| &step[..]).collect::<Vec<_>>().join(" → "))
            }
            EntryKind::Between(name) => f.write_str(name),
        }
    }
}

impl fmt::Display for Detail {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let each = |time: &Option<f64>| time.map_or(" (not measured)".into(), |time| format!(", {time:.1} ns each"));
        let in_mb = |bytes: usize| bytes.div_ceil(1 << 20);
        match self {
            Detail::Scan(detail) => detail.fmt(f),
            Detail::Planner(decision) => decision.fmt(f),
            Detail::Keys { most_rows, sorted } => {
                write!(f, "max {} per key", counted(*most_rows, "row"))?;
                f.write_str(match sorted {
                    None => "",
                    Some(Sorted::Ranges) => ", sorted by range",
                    Some(Sorted::SeparateRanges) => ", sorted by range, no overlaps",
                })
            }
            Detail::Left(tables) => {
                let of_table = |RowsLeft { table, after, rows, is_picked }: &RowsLeft| {
                    let after = if after.is_empty() { String::new() } else { format!(" after {}", after.join(", ")) };
                    format!("{table}{after} ~{}{}", counted(*rows, "row"), if *is_picked { " (picked)" } else { "" })
                };
                f.write_str(&tables.iter().map(of_table).collect::<Vec<_>>().join(", "))
            }
            Detail::Probed { rows, time } => write!(f, "{} probes{}", grouped(*rows), each(time)),
            Detail::GroupedFirst { rows, time } => write!(f, "{} rows pre-aggregated{}", grouped(*rows), each(time)),
            Detail::RunningTotals { table, is_between } => write!(f, "running totals per row of {table}, {}", if *is_between { "first to last match" } else { "from first match" }),
            Detail::Spilled { what, parts, before, written, limit } => {
                write!(f, "spilled {parts} {what}, {} ({} compressed)", megabytes(*before), megabytes(*written))?;
                limit.iter().try_for_each(|[used, limit]| write!(f, ", at {}/{} MB memory", in_mb(*used), in_mb(*limit)))
            }
            Detail::SplitAgain { what, rows, parts } => write!(f, "split {what} of {} rows into {parts}", grouped(*rows)),
            Detail::Waiting { rows, tables } => {
                let tables: Vec<String> = tables.iter().map(|(table, parts)| format!("{table} in {}", counted(*parts, "part"))).collect();
                write!(f, "{} rows deferred, loaded {}", grouped(*rows), tables.join(", "))
            }
            Detail::FewerThreads { threads, memory } => write!(f, "{threads} threads, {} MB each", in_mb(*memory)),
            Detail::Helped(times) => write!(f, "row groups shared with {}", counted(*times, "idle thread")),
            Detail::LargeDecimals { rows } => write!(f, "128-bit decimals, up to {} rows", grouped(*rows)),
            Detail::SkippedFiles { table, files } => write!(f, "skipped {files} files of {table} by name"),
            Detail::WhileListing { files, batches } => write!(f, "read {} while listing, in {}", counted(*files, "file"), counted(*batches, "batch").replace("batchs", "batches")),
            Detail::Value(value) => write!(f, "value {value}"),
            Detail::Retry(what) => f.write_str(what),
        }
    }
}

/// The record of a statement while it runs.
pub struct Record {
    start: Instant,
    written: Mutex<Written>,
}

#[derive(Default)]
struct Written {
    entries: Vec<Entry>,
    /// What was said before the first entry.
    early: Vec<Detail>,
    /// For `EXPLAIN ANALYZE`, the plan before it has started.
    tree: Option<Vec<String>>,
}

const PLAN: &str = "plan";

/// An entry that takes longer than that says so, also if there's nothing else to say about it.
const WORTH_SAYING: Duration = Duration::from_millis(1);

/// This has started, but isn't done yet.
const OPEN: Duration = Duration::MAX;

impl Record {
    pub fn new() -> Arc<Record> {
        Arc::new(Record { start: Instant::now(), written: Mutex::default() })
    }

    /// Whatever isn't done yet has failed just now.
    pub fn take(&self) -> Vec<Entry> {
        let now = self.start.elapsed();
        let Written { mut entries, early, .. } = std::mem::take(&mut *self.written.lock().unwrap());
        entries.iter_mut().filter(|entry| entry.time == OPEN).for_each(|entry| entry.time = now - entry.start);
        // Planning the next part usually takes no time.
        let is_worth_saying = |entry: &Entry| entry.kind != EntryKind::Between(PLAN) || entry.start == Duration::ZERO || entry.time > WORTH_SAYING || !entry.details.is_empty();
        entries.retain(is_worth_saying);
        if !early.is_empty() {
            entries.insert(0, Entry { kind: EntryKind::Between(PLAN), rows: None, start: Duration::ZERO, time: now, details: early });
        }
        entries
    }

    pub fn set_tree(&self, tree: Vec<String>) {
        self.written.lock().unwrap().tree = Some(tree);
    }

    pub fn take_tree(&self) -> Vec<String> {
        self.written.lock().unwrap().tree.take().unwrap_or_default()
    }
}

/// Writes to a record, for everything that runs one after the other. What runs at the same time needs another one.
#[derive(Clone)]
pub struct Recorder {
    record: Arc<Record>,
    track: Arc<Mutex<Track>>,
}

/// Where it is right now.
#[derive(Clone, Default)]
struct Track {
    part: Option<usize>,
    step: Option<usize>,
    /// What happens with the rows of the last table, and with the result. See [`Description`].
    while_reading: Vec<String>,
    afterwards: Vec<String>,
    groups: Option<usize>,
    /// Whether the rows of all tables are there.
    is_afterwards: bool,
}

/// A step that reads a table.
pub struct Scanning {
    pub table: String,
    pub then: Vec<String>,
    /// Whether the rest of the part happens with its rows. Groups can be made by something else than the keys of the statement.
    pub is_last: bool,
    pub groups: Option<String>,
}

impl Recorder {
    pub fn new(record: Arc<Record>) -> Recorder {
        Recorder { record, track: Arc::default() }
    }

    /// For steps of the same part that run next to others.
    pub fn beside(&self) -> Recorder {
        let track = self.track.lock().unwrap().clone();
        // These steps are the end of planning, if nothing has run yet. But a step that others run within goes on.
        if let Some(step) = track.step {
            let entry = &mut self.record.written.lock().unwrap().entries[step];
            if let EntryKind::Between(_) = entry.kind {
                entry.finish(self.record.start.elapsed(), None);
            }
        }
        let track = Track { step: None, is_afterwards: false, ..track };
        Recorder { record: self.record.clone(), track: Arc::new(Mutex::new(track)) }
    }

    /// Adds something to the current step, or to what comes first.
    pub fn note(&self, detail: Detail) {
        let (track, mut written) = (self.track.lock().unwrap(), self.record.written.lock().unwrap());
        match track.step.or(track.part) {
            Some(step) => written.entries[step].details.push(detail),
            None => written.early.push(detail),
        }
    }

    /// A part starts, after it was planned.
    pub fn start_part(&self, Description { title, plan, while_reading, afterwards, groups }: Description, decisions: Vec<Decision>) {
        let (mut track, mut written) = (self.track.lock().unwrap(), self.record.written.lock().unwrap());
        let ends = written.entries.iter().filter(|entry| entry.time != OPEN).map(|entry| entry.start + entry.time);
        let start = ends.max().unwrap_or_default();
        *track = Track { part: Some(written.entries.len()), while_reading, afterwards, groups, ..Track::default() };
        let details = std::mem::take(&mut written.early).into_iter().chain(decisions.into_iter().map(Detail::from)).collect();
        written.entries.push(Entry { kind: EntryKind::Part { title, plan }, rows: None, start, time: OPEN, details: vec![] });
        // It ends with the first step.
        track.step = Some(written.entries.len());
        written.entries.push(Entry { kind: EntryKind::Between(PLAN), rows: None, start, time: OPEN, details });
    }

    pub fn start(&self, Scanning { table, mut then, is_last, groups }: Scanning) {
        let mut track = self.track.lock().unwrap();
        if is_last {
            let named = |(number, step): (usize, &String)| groups.as_ref().filter(|_| track.groups == Some(number)).map_or(step.clone(), |groups| format!("group by {groups}"));
            then.extend(track.while_reading.iter().enumerate().map(named));
        }
        track.is_afterwards = false;
        self.add(&mut track, EntryKind::Step { scan: Some(table), then }, None);
    }

    /// The same step goes on with another table.
    pub fn go_on_with(&self, table: String) {
        let mut track = self.track.lock().unwrap();
        let Some(step) = track.step else { return };
        let EntryKind::Step { then, .. } = self.record.written.lock().unwrap().entries[step].kind.clone() else { return };
        self.add(&mut track, EntryKind::Step { scan: Some(table), then }, None);
    }

    /// All tables of the part were read, and so many rows are left for whatever comes after that. If there's nothing, it's still the same step.
    pub fn finish_reading(&self, rows: usize) {
        let mut track = self.track.lock().unwrap();
        if !track.afterwards.is_empty() && !track.is_afterwards {
            track.is_afterwards = true;
            let then = track.afterwards.clone();
            self.add(&mut track, EntryKind::Step { scan: None, then }, Some(rows));
        }
    }

    fn add(&self, track: &mut Track, kind: EntryKind, rows_before: Option<usize>) {
        let mut written = self.record.written.lock().unwrap();
        let now = self.record.start.elapsed();
        track.step.iter().for_each(|step| written.entries[*step].finish(now, rows_before));
        track.step = Some(written.entries.len());
        written.entries.push(Entry { kind, rows: None, start: now, time: OPEN, details: vec![] });
    }

    /// The step is done, and has so many rows.
    pub fn finish(&self, rows: Option<usize>) {
        let (track, mut written) = (self.track.lock().unwrap(), self.record.written.lock().unwrap());
        track.step.iter().for_each(|step| written.entries[*step].finish(self.record.start.elapsed(), rows));
    }

    /// The same for the part. Its last step has the same rows. Returns the number of this step.
    pub fn finish_part(&self, rows: Option<usize>) -> usize {
        self.finish(rows);
        let (mut track, mut written) = (self.track.lock().unwrap(), self.record.written.lock().unwrap());
        // With a limit, rows are already sorted while they are read.
        if let (Some(_), Some(step), false) = (rows, track.step, std::mem::replace(&mut track.is_afterwards, true))
            && let EntryKind::Step { then, .. } = &mut written.entries[step].kind
        {
            then.extend(track.afterwards.iter().cloned());
        }
        track.part.iter().for_each(|part| written.entries[*part].finish(self.record.start.elapsed(), rows));
        let last = track.step.unwrap_or(written.entries.len() - 1);
        written.entries[..=last].iter().filter(|entry| matches!(entry.kind, EntryKind::Step { .. })).count()
    }

    /// Something has happened between two steps.
    pub fn between(&self, name: &'static str, start: Instant, detail: Detail) {
        let (track, mut written) = (self.track.lock().unwrap(), self.record.written.lock().unwrap());
        let (start, now) = (start.duration_since(self.record.start), self.record.start.elapsed());
        // That's planning if nothing has run yet.
        track.step.iter().for_each(|step| written.entries[*step].finish(start, None));
        written.entries.push(Entry { kind: EntryKind::Between(name), rows: None, start, time: now - start, details: vec![detail] });
    }

    pub fn set_tree(&self, tree: Vec<String>) {
        self.record.set_tree(tree);
    }
}

impl Entry {
    /// Only the first time counts.
    fn finish(&mut self, now: Duration, rows: Option<usize>) {
        if self.time == OPEN {
            (self.time, self.rows) = (now - self.start, rows);
        }
    }
}
