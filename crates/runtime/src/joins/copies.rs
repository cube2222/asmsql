//! Makes the rows of a join: every combination of a row of the last table and its matches in the stored ones. They go to the rest
//! of the query in batches, like the rows of a single table that has the columns of all.
//!
//! For outer joins, rows without a match are combined with one that stands for that. If they are rows of a stored table, they come at the
//! very end, once it's known which ones these are.

use super::{
    JoinOptions, Stored,
    check::{Check, Checker},
    find,
    joined::{Combinations, JoinedBatch, Matches, Sources, pick},
    marks::Marks,
    position,
    table::{StoredColumn, StoredTable},
};
use crate::{
    Error, Result,
    batch::{Batch, Columns, Picked, TextKernels},
    limit::QueryMemory,
    recursion::MakesRows,
    schedule::Stop,
    sink::{NO_STATE, Sink},
};
use compiler::{CopiedLink, LastStage, RunningStage};
use std::{
    slice::from_raw_parts,
    sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::{Duration, Instant},
};

/// What all threads share.
pub struct Copies<'a> {
    /// The tables whose rows are needed, in the order in which their matches are copied. If rows without a match have to be added at the
    /// end, their table is the first one.
    branches: Vec<Branch<'a>>,
    sources: Sources<'a>,
    /// Which rows of the first table have a match, if the others have to be added.
    pub marks: Option<Arc<Marks<'a>>>,
    /// If each key of the only table that's looked up is needed just once, those that were there already.
    seen: Option<Marks<'a>>,
    /// How many rows there were so far, if there mustn't be more than some number.
    most_rows: Option<usize>,
    count: Arc<AtomicUsize>,
    /// The number of the largest morsel so far.
    last_morsel: AtomicUsize,
    /// If it stops once it's clear that there will be far too many pairs.
    pairs: Option<Arc<PairCount>>,
}

/// When a join has so many pairs that something else may be faster.
#[derive(Clone, Copy, Debug)]
pub struct ManyPairs {
    /// With fewer pairs than this, it doesn't look.
    pub enough: usize,
    /// There have to be this many times as many pairs as rows of the last table.
    pub far_more: usize,
    /// What's left has to take this many times as long as everything so far, because all of that was in vain then. That includes storing the other tables, and waiting for slow
    /// files.
    pub far_longer: f64,
}

impl Default for ManyPairs {
    fn default() -> Self {
        ManyPairs { enough: 1 << 25, far_more: 8, far_longer: 4.0 }
    }
}

/// How many pairs a thread has before it tells the others.
const PAIRS_AT_ONCE: usize = 1 << 17;

/// One row with many pairs says nothing about the others, so there have to be a few. But each of them can have hundreds of millions, so it doesn't wait for them any longer than this.
const ENOUGH_ROWS: usize = 64;
const LONG_ENOUGH: Duration = Duration::from_millis(300);

/// How many pairs there were so far, and for how many rows of the last table.
pub struct PairCount {
    options: ManyPairs,
    /// About how many rows the table has. If some of them wait for tables on disk, these are the ones that do.
    all_rows: AtomicUsize,
    pairs: AtomicUsize,
    rows: AtomicUsize,
    /// When all of the joins have started, and when the last table has.
    started: Instant,
    last_started: Instant,
}

impl PairCount {
    pub fn new(options: ManyPairs, all_rows: usize, started: Instant) -> Self {
        PairCount { options, all_rows: all_rows.into(), pairs: AtomicUsize::new(0), rows: AtomicUsize::new(0), started, last_started: Instant::now() }
    }

    /// Has to be told before each round of waiting rows how many still wait, because some of them do so several times.
    pub fn start_round(&self, left: usize) {
        self.all_rows.store(self.rows.load(Relaxed) + left, Relaxed);
    }

    /// For rows that are stored with each of their matches, which takes far longer than only going through these.
    pub fn stored(options: ManyPairs, all_rows: usize, started: Instant) -> Self {
        PairCount::new(ManyPairs { enough: options.enough / 16, ..options }, all_rows, started)
    }

    fn add(&self, pairs: usize, rows: usize) -> Result<()> {
        // The row that a thread is at counts as a whole, so there can only be more than expected.
        let rows = self.rows.fetch_add(rows, Relaxed) + rows;
        let pairs = self.pairs.fetch_add(pairs, Relaxed) + pairs;
        let ManyPairs { enough, far_more, far_longer } = self.options;
        if pairs < enough || pairs < rows.saturating_mul(far_more) || rows < ENOUGH_ROWS && self.last_started.elapsed() < LONG_ENOUGH {
            return Ok(());
        }
        // How many times as much as so far is left.
        let times = self.all_rows.load(Relaxed).saturating_sub(rows) as f64 / rows.max(1) as f64;
        if self.last_started.elapsed().as_secs_f64() * times < far_longer * self.started.elapsed().as_secs_f64() {
            return Ok(());
        }
        Err(Error::ManyPairs(compiler::ManyPairs { all: pairs as f64 * (1.0 + times), counted: vec![] }))
    }
}

/// What a thread has counted, and the others don't know about yet.
#[derive(Default)]
pub struct OwnPairs {
    pairs: usize,
    rows: usize,
    /// How many rows the current batch has, how many of these are left after filtering, and how many of all rows are counted already. A single one can have millions of pairs.
    all: usize,
    left: usize,
    counted: usize,
}

impl OwnPairs {
    pub fn start(&mut self, all: usize, left: usize) {
        (self.all, self.left, self.counted) = (all, left, 0);
    }

    /// Has to be called after the batch.
    pub fn end(&mut self) {
        self.rows += self.all - self.counted;
        self.counted = self.all;
    }

    /// Adds some pairs, where the last one is of this row among those that are left.
    pub fn add(&mut self, pairs: usize, last: Option<u32>, to: &PairCount) -> Result<()> {
        self.pairs += pairs;
        if self.pairs < PAIRS_AT_ONCE.min(to.options.enough) {
            return Ok(());
        }
        if let Some(last) = last {
            let done = (self.all * (last as usize + 1)).div_ceil(self.left.max(1)).clamp(self.counted, self.all);
            self.rows += done - self.counted;
            self.counted = done;
        }
        to.add(std::mem::take(&mut self.pairs), std::mem::take(&mut self.rows))
    }
}

struct Branch<'a> {
    table: &'a StoredTable<'a>,
    first: First<'a>,
    /// What a match has to pass, apart from having the same key.
    check: Option<Check<'a>>,
    /// Whether rows without a match stay.
    keeps_all: bool,
    /// Whether several matches are an error.
    is_single: bool,
    /// If only the ends of the range are needed, which ones these are.
    running: Option<RunningStage>,
}

/// Where the number of the key is that matches in a table.
#[derive(Clone, Copy)]
enum First<'a> {
    /// The scan has it at this position.
    Scan(usize),
    /// Another table has stored it, given the number of its branch.
    Branch(usize, &'a StoredColumn),
}

impl<'a> Copies<'a> {
    /// `functions` are those of the query after the joins.
    pub fn new(plan: &'a LastStage, functions: &TextKernels, stored: &'a Stored, options: &JoinOptions, memory: &'a QueryMemory) -> Result<Self> {
        let LastStage { scan, sources, matches, links, rest_of, running, once, most_rows, .. } = plan;
        // The tables that are looked up by those that have a branch.
        let mut next: Vec<(usize, First)> = matches.iter().map(|(table, source)| (*table, First::Scan(position(scan, *source)))).collect();
        next.retain(|(table, _)| find(stored, *table).is_needed || Some(*table) == *rest_of);
        let (mut tables, mut firsts): (Vec<usize>, Vec<First>) = (vec![], vec![]);
        // Those with the fewest matches first, so that there are fewer rows for as long as possible. But conditions of outer joins can
        // need rows of other tables.
        let waits = |table: usize, tables: &[usize]| links.iter().filter(|link| link.table == table).flat_map(|link| &link.condition).any(|condition| {
            let sources = condition.range.iter().flat_map(|range| &range.sources).chain(condition.filter.iter().flat_map(|filter| &filter.sources));
            let others = sources.filter_map(|source| if let compiler::ColumnSource::Stored { table, .. } = source { Some(*table) } else { None });
            others.into_iter().any(|other| other != table && !tables.contains(&other))
        });
        while let Some(best) = (0..next.len()).min_by(|a, b| {
            let order = |i: usize| (Some(next[i].0) != *rest_of, waits(next[i].0, &tables));
            let matches = |i: usize| find(stored, next[i].0).matches_per_key();
            order(*a).cmp(&order(*b)).then(matches(*a).total_cmp(&matches(*b)))
        }) {
            let (number, first) = next.remove(best);
            next.extend(find(stored, number).matches.iter().map(|(other, column)| (*other, First::Branch(tables.len(), column))));
            tables.push(number);
            firsts.push(first);
        }
        let branch = |(i, (table, first)): (usize, (&usize, First<'a>))| {
            let link = links.iter().find(|link| link.table == *table);
            let check = link.and_then(|link| link.condition.as_ref()).map(|condition| Check::new(condition, find(stored, *table), scan, &tables[..=i], stored, options, memory)).transpose()?;
            let (keeps_all, is_single) = link.map_or((false, false), |CopiedLink { keeps_all, is_single, .. }| (*keeps_all, *is_single));
            let running = running.filter(|running| running.table == *table);
            Ok(Branch { table: find(stored, *table), first, check, keeps_all, is_single, running })
        };
        let branches = tables.iter().zip(firsts).enumerate().map(branch).collect::<Result<Vec<Branch>>>()?;
        let sources = Sources::new(sources, functions, scan.columns.len(), &tables, stored, memory)?;
        let seen = branches.first().filter(|_| *once).map(|branch| Marks::new(branch.table, None, memory)).transpose()?;
        Ok(Copies { branches, sources, marks: None, seen, most_rows: *most_rows, count: Arc::default(), last_morsel: AtomicUsize::new(0), pairs: None })
    }

    /// Goes on for other rows of the last table, with other parts of the tables that are looked up.
    pub fn go_on(self, before: &Copies) -> Self {
        Copies { count: before.count.clone(), ..self }
    }

    /// Room for which rows of the first table have a match.
    pub fn new_marks<'m>(&self, memory: &'m QueryMemory) -> Result<Arc<Marks<'m>>> {
        let first = &self.branches[0];
        Marks::new(first.table, first.check.as_ref(), memory).map(Arc::new)
    }

    /// Writes that down.
    pub fn marking(self, marks: Option<Arc<Marks<'a>>>) -> Self {
        Copies { marks, ..self }
    }

    pub fn counting(self, pairs: Option<Arc<PairCount>>) -> Self {
        Copies { pairs, ..self }
    }

    /// What is needed after all filters, by its position in the scan.
    pub fn reads(&self) -> Vec<usize> {
        let firsts = self.branches.iter().filter_map(|branch| if let First::Scan(position) = branch.first { Some(position) } else { None });
        let checks = self.branches.iter().flat_map(|branch| &branch.check).flat_map(|check| check.reads());
        firsts.chain(checks).chain(self.sources.reads()).collect()
    }

    /// The number of the first morsel after all others.
    pub fn next_morsel(&self) -> usize {
        self.last_morsel.load(Relaxed) + 1
    }
}

/// A thread's end of the scan of the last table. The rest of the query is behind another sink.
pub struct Worker<'a, S> {
    shared: &'a Copies<'a>,
    pub batch: Batch<'a>,
    stop: &'a Stop,
    morsel: usize,
    /// The combinations before the matches of each branch are copied, and after all of them.
    steps: Vec<Combinations>,
    /// What's needed for each branch.
    branches: Vec<BranchBuffers<'a>>,
    picked: Vec<Picked>,
    positions: Vec<u32>,
    pairs: OwnPairs,
    pub inner: S,
}

struct BranchBuffers<'a> {
    /// The numbers of the keys that the combinations match. If only a part of the rows can match, these are other ones, and this has the first ones.
    keys: Vec<u32>,
    whole: Vec<u32>,
    matches: Matches,
    checker: Option<Checker<'a>>,
    /// How many matches each of them has that pass everything, or 2 if there are more.
    passed: Vec<u8>,
    left: Vec<u32>,
    unused: Vec<u32>,
}

/// If there's nothing to read.
struct NoColumns;

impl Columns for NoColumns {
    fn all(&mut self, _: usize) -> Result<compiler::ColumnBatch> {
        unreachable!("rows without a match only have columns of stored tables")
    }

    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<compiler::ColumnBatch>> {
        unreachable!("rows without a match only have columns of stored tables")
    }
}

impl<'a, S: Sink> Worker<'a, S> {
    pub fn new(shared: &'a Copies<'a>, batch: Batch<'a>, stop: &'a Stop, inner: S) -> Self {
        let count = shared.branches.len();
        let steps = (0..=count).map(|_| Combinations { rows: vec![vec![]; count], ..Default::default() }).collect();
        let picked = (0..shared.sources.len()).map(|_| Picked::default()).collect();
        let buffers = |branch: &'a Branch<'a>| BranchBuffers {
            keys: vec![],
            whole: vec![],
            matches: Matches::default(),
            checker: branch.check.as_ref().map(Checker::new),
            passed: vec![],
            left: vec![],
            unused: vec![],
        };
        Worker { shared, batch, stop, morsel: 0, steps, branches: shared.branches.iter().map(buffers).collect(), picked, positions: vec![], pairs: OwnPairs::default(), inner }
    }

    /// Adds rows of a stored table without one of the table that was scanned. They are a morsel of their own. If they are alone, it's about
    /// the table of which every row needs only one match, and there's no row of any other table. Otherwise, it's the first branch, and the
    /// others can have matches.
    pub fn add_rest(&mut self, morsel: usize, rows: impl Iterator<Item = Vec<u32>>, are_alone: bool) -> Result<()> {
        self.start_morsel(morsel);
        for rows in rows {
            if self.is_done() {
                break;
            }
            if are_alone {
                let last = self.steps.last_mut().expect("there's always one");
                (last.count, last.scanned, last.without_scanned, last.sign) = (rows.len(), None, true, 0);
                for (branch, own) in self.shared.branches.iter().zip(&mut last.rows) {
                    own.clear();
                    match branch.running {
                        Some(_) => own.extend_from_slice(&rows),
                        None => own.resize(rows.len(), branch.table.rows as u32),
                    }
                }
                self.pass_on(&mut NoColumns)?;
            } else if !rows.is_empty() {
                let first = &mut self.steps[1];
                (first.count, first.scanned, first.without_scanned) = (rows.len(), None, true);
                first.rows[0] = rows;
                self.copy(&mut NoColumns, 1)?;
            }
        }
        self.end_morsel();
        Ok(())
    }

    /// Copies the matches of a branch and of all after it. If there are many, this happens in several parts, so that each step never
    /// has more than a batch.
    fn copy(&mut self, source: &mut dyn Columns, number: usize) -> Result<()> {
        let Some(Branch { table, first, check, keeps_all, is_single, running }) = self.shared.branches.get(number) else { return self.pass_on(source) };
        self.find_keys(source, number, *first)?;
        if let Some(seen) = self.shared.seen.as_ref().filter(|_| number == 0) {
            // Nothing else of these rows is needed.
            let keys = &mut self.branches[number].keys;
            keys.retain(|key| seen.is_first(*key));
            if keys.is_empty() {
                return Ok(());
            }
            self.steps[number].count = keys.len();
        }
        let marks = self.shared.marks.as_ref().filter(|_| number == 0);
        let is_checked = check.is_some() || *is_single && table.starts().is_some();
        // Without this, it's enough to know how many rows match.
        let has_gaps = check.as_ref().is_some_and(|check| check.has_gaps());
        let is_counted = check.as_ref().is_some_and(|check| check.has_filter()) || *keeps_all || *is_single || marks.is_some();
        if let Some(marks) = marks.filter(|_| !is_checked) {
            marks.add(&self.branches[number].keys, table.no_match());
        }
        if is_checked {
            self.branches[number].passed.clear();
            self.branches[number].passed.resize(self.steps[number].count, 0);
        }
        // If the rows with each key are sorted, only a part of them can match.
        let mut starts = table.starts();
        let ranges;
        let BranchBuffers { keys, whole, checker, .. } = &mut self.branches[number];
        if running.is_some_and(|running| running.is_between) {
            whole.clone_from(keys);
        }
        if let Some(checker) = checker {
            let (keys, batch) = (std::mem::take(keys), &mut self.batch);
            let in_range = checker.candidates(&mut |position| batch.column(source, position), &self.steps[number], &keys)?;
            self.branches[number].keys = match in_range {
                Some(found) => {
                    ranges = found.starts;
                    starts = Some(&ranges);
                    found.keys
                }
                None => keys,
            };
        }
        if let Some(RunningStage { descending, is_between, .. }) = running {
            let (starts, of_keys) = (starts.expect("it's sorted"), table.starts().expect("it's sorted"));
            for sign in if *is_between { &[1, -1][..] } else { &[1] } {
                let BranchBuffers { keys, whole, left, .. } = &mut self.branches[number];
                let [before, after] = &mut self.steps[number..number + 2] else { unreachable!("there's a step after each branch") };
                let mut found = std::mem::take(&mut after.rows[number]);
                left.clear();
                found.clear();
                for (row, key) in keys.iter().enumerate() {
                    let (start, end) = (starts[*key as usize], starts[*key as usize + 1]);
                    let place = match sign {
                        1 if *descending => end.wrapping_sub(1),
                        1 => start,
                        _ => end,
                    };
                    // If it counts for all rows up to the last one with its key, there's nothing to subtract it from.
                    if start < end && (*sign > 0 || end < of_keys[whole[row] as usize + 1]) {
                        left.push(row as u32);
                        found.push(place);
                    }
                }
                after.pick(before, left, 0..number);
                (after.rows[number], after.sign) = (found, *sign);
                if after.count > 0 {
                    self.copy(source, number + 1)?;
                }
            }
            return Ok(());
        }
        match starts {
            None => {
                // Keys have the numbers of their rows.
                let [before, after] = &mut self.steps[number..number + 2] else { unreachable!("there's a step after each branch") };
                if is_checked {
                    let BranchBuffers { keys, matches, .. } = &mut self.branches[number];
                    matches.of_rows(keys);
                    matches.leave_out(table.rows as u32);
                    after.pick(before, &matches.copies, 0..number);
                    std::mem::swap(&mut after.rows[number], &mut matches.rows);
                    self.check(source, number)?;
                } else {
                    std::mem::swap(before, after);
                    std::mem::swap(&mut after.rows[number], &mut self.branches[number].keys);
                }
                if self.steps[number + 1].count > 0 {
                    self.copy(source, number + 1)?;
                }
            }
            Some(starts) => {
                let BranchBuffers { keys, matches, passed, .. } = &mut self.branches[number];
                if is_checked && !has_gaps {
                    for (key, passed) in keys.iter().zip(passed) {
                        let (start, end) = (starts[*key as usize], starts[*key as usize + 1]);
                        *passed = (end - start).min(2) as u8;
                        if *is_single && *passed > 1 {
                            return Err(compiler::Error::SeveralRows.into());
                        }
                        if let Some(marks) = marks {
                            marks.add_range(start, end);
                        }
                    }
                }
                matches.start(keys, starts);
                while !self.is_done() {
                    let BranchBuffers { keys, matches, checker, .. } = &mut self.branches[number];
                    let has_more = if let Some(checker) = checker { checker.next(matches, keys, starts, |_| false) } else { matches.next(keys, starts) };
                    if !has_more {
                        break;
                    }
                    if check.as_ref().is_some_and(|check| check.finds_missing()) {
                        matches.leave_out(table.rows as u32);
                    }
                    let [before, after] = &mut self.steps[number..number + 2] else { unreachable!("there's a step after each branch") };
                    after.pick(before, &matches.copies, 0..number);
                    std::mem::swap(&mut after.rows[number], &mut matches.rows);
                    if has_gaps && is_counted {
                        self.check(source, number)?;
                    }
                    if self.steps[number + 1].count > 0 {
                        self.copy(source, number + 1)?;
                    }
                }
            }
        }
        if is_checked && *keeps_all && !self.is_done() {
            let BranchBuffers { passed, left, .. } = &mut self.branches[number];
            left.clear();
            left.extend(passed.iter().enumerate().filter(|(_, passed)| **passed == 0).map(|(i, _)| i as u32));
            if !left.is_empty() {
                let [before, after] = &mut self.steps[number..number + 2] else { unreachable!("there's a step after each branch") };
                after.pick(before, left, 0..number);
                after.rows[number].clear();
                after.rows[number].resize(left.len(), table.rows as u32);
                self.copy(source, number + 1)?;
            }
        }
        Ok(())
    }

    /// Only keeps the matches of a branch that pass its condition.
    fn check(&mut self, source: &mut dyn Columns, number: usize) -> Result<()> {
        let is_single = self.shared.branches[number].is_single;
        let BranchBuffers { matches, checker, passed, unused, .. } = &mut self.branches[number];
        let after = &mut self.steps[number + 1];
        let (batch, checker) = (&mut self.batch, checker.as_mut().expect("there's a condition"));
        let rows = checker.run(&mut |position| batch.column(source, position), after)?;
        let marks = self.shared.marks.as_ref().filter(|_| number == 0);
        for row in rows {
            let copy = matches.copies[*row as usize] as usize;
            passed[copy] = (passed[copy] + 1).min(2);
            if is_single && passed[copy] > 1 {
                return Err(compiler::Error::SeveralRows.into());
            }
            if let Some(marks) = marks {
                marks.add_row(after.rows[number][*row as usize]);
            }
        }
        if rows.len() < after.count {
            after.keep(rows, 0..number + 1, unused);
        }
        Ok(())
    }

    /// Whether no more rows of the morsel are needed.
    fn is_done(&self) -> bool {
        self.stop.is_stopped() || !self.stop.needs(self.morsel)
    }

    fn find_keys(&mut self, source: &mut dyn Columns, number: usize, first: First) -> Result<()> {
        let Combinations { count, scanned, without_scanned, rows, .. } = &self.steps[number];
        let keys = &mut self.branches[number].keys;
        match first {
            First::Scan(_) if *without_scanned => {
                keys.clear();
                keys.resize(*count, self.shared.branches[number].table.no_match());
            }
            First::Scan(position) => {
                let matches = self.batch.column(source, position)?.values.cast::<u32>();
                match scanned {
                    Some(scanned) => unsafe { pick(keys, matches, scanned) },
                    None => {
                        keys.clear();
                        keys.extend_from_slice(unsafe { from_raw_parts(matches, *count) });
                    }
                }
            }
            First::Branch(other, column) => unsafe { pick(keys, column.all().values.cast(), &rows[other]) },
        }
        Ok(())
    }

    fn pass_on(&mut self, source: &mut dyn Columns) -> Result<()> {
        let Worker { shared, batch, steps, picked, positions, inner, .. } = self;
        let rows = steps.last().expect("there's always one");
        if let Some(pairs) = &shared.pairs {
            self.pairs.add(rows.count, rows.scanned.as_ref().and_then(|scanned| scanned.last().copied()), pairs)?;
        }
        if let Some(most) = shared.most_rows
            && shared.count.fetch_add(rows.count, Relaxed) + rows.count > most
        {
            return Err(compiler::Error::Unsupported(format!("this query if there are more than {most} rows after joining")).into());
        }
        let mut joined = JoinedBatch { sources: &shared.sources, scan: &mut |position| batch.column(source, position), rows, picked, positions };
        unsafe { inner.batch(&mut joined, rows.count) }
    }
}

impl<S: MakesRows> MakesRows for Worker<'_, S> {
    fn pieces(&self) -> Vec<(usize, &[i64])> {
        self.inner.pieces()
    }

    fn forget(&mut self) {
        self.inner.forget();
    }

    fn take_texts(&mut self) -> Vec<Vec<u8>> {
        self.inner.take_texts()
    }
}

impl<S: Sink> Sink for Worker<'_, S> {
    fn start_morsel(&mut self, number: usize) {
        self.morsel = number;
        self.shared.last_morsel.fetch_max(number, Relaxed);
        self.inner.start_morsel(number);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        self.pairs.start(rows, left);
        if left > 0 {
            let first = &mut self.steps[0];
            (first.count, first.scanned, first.without_scanned) = (left, None, false);
            self.copy(columns, 0)?;
        }
        self.pairs.end();
        self.batch.end(left);
        Ok(())
    }

    fn ends_at_errors(&self) -> bool {
        self.inner.ends_at_errors()
    }

    fn fail(&mut self, error: crate::Error) -> Result<()> {
        self.inner.fail(error)
    }

    fn end_morsel(&mut self) {
        self.inner.end_morsel();
    }
}
