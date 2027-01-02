//! Runs all rounds of a recursion one after the other, without planning any of them, if each row of a round only needs a single one of the round before.
//! That's the case if the second part only filters, calculates, and looks up rows in other tables.
//!
//! Then it makes no difference where a round ends, and all rows so far are a queue:
//!
//! ```text
//!                      ┌──────── new rows ─────────┐
//!                      ↓                           │
//! rows: [ done │ next ones ]  ──→  filters, lookups, calculations
//! ```
//!
//! The other tables are stored once, and so is the code. So what comes next only takes as long as looking at its rows. If they are few, a single thread does
//! that, without waking up others. New rows come in the same order as with rounds.
//!
//! With `UNION`, only rows that aren't there yet get into the queue, see [`Seen`].

use crate::{
    Cancel, Error, Result, Rows,
    batch::{OfTable, TableKernel, TextKernels},
    memory,
    program::Execution,
    record::Scanning,
    rows,
    schedule::{Stop, in_parallel},
    seen::Seen,
    sink::{BATCH, GroupKernel, NO_STATE, Sink},
};
use compiler::{Facts, GroupState, Joins, Kind, Origin, Output, Pipelines, Plan, Planner, Scan, Series, Hashing};
use std::{sync::{Arc, Mutex}, time::Instant};

/// A thread's end of something that makes rows, and has them until somebody takes them.
pub trait MakesRows: Sink + Send {
    /// In the order of each morsel, with its number.
    fn pieces(&self) -> Vec<(usize, &[i64])>;

    /// Forgets the rows, but keeps the memory for the next ones.
    fn forget(&mut self);

    /// The strings that its rows had so far. There are new ones from here on.
    fn take_texts(&mut self) -> Vec<Vec<u8>>;
}

/// Something that has rows for a scan, and takes what's made from them.
pub trait Feeds {
    /// `start` makes the end of a thread.
    fn feed<S: MakesRows>(&mut self, scan: &Scan, output: &Output, stop: &Stop, start: &(impl Fn() -> Result<S> + Sync)) -> Result<()>;
}

/// How the rounds of a recursion run. Anything but the default is only for tests, so that small tables also go every way.
#[derive(Clone, Debug)]
pub struct RoundOptions {
    /// At most this many rows are looked at before the new ones are added, so that these don't need too much memory twice.
    pub batch: usize,
    /// If the next rows probably take less than this many nanoseconds, waking up other threads isn't worth it.
    pub for_one_thread: f64,
    /// About how many nanoseconds a morsel should take.
    pub per_morsel: f64,
    /// How many rows of a series are made before they are added to the others. They should stay in the cache until then.
    pub series: usize,
    /// With `UNION`, all threads find out which rows are known if there are at least this many. With fewer, a single one is faster.
    pub for_all_threads: usize,
    /// How many of these a thread takes at once.
    pub part: usize,
    /// Up to this many rows are added to a table without making tasks for it. There can be millions of rounds with a few rows.
    pub few: usize,
}

impl Default for RoundOptions {
    fn default() -> Self {
        RoundOptions { batch: 1 << 20, for_one_thread: 200_000.0, per_morsel: 50_000.0, series: 1 << 12, for_all_threads: 1 << 15, part: 1 << 13, few: BATCH }
    }
}

/// How many nanoseconds each row probably takes, before anything is measured.
const FIRST_GUESS: f64 = 20.0;

/// Measuring takes longer than what fewer rows are worth.
const ENOUGH_TO_MEASURE: usize = 256;

/// A recursion while it runs.
pub struct Queue<'q, 'a, 'p> {
    pub execution: &'q mut Execution<'a>,
    pub planner: &'q mut Planner<'p>,
    pub cancel: &'q Cancel,
    /// The part that this is, and the one whose result has all rows.
    pub part: usize,
    pub all: usize,
    /// How many of these rows were read already.
    pub done: usize,
    /// Whether rows that are there already are left out.
    pub is_distinct: bool,
    /// With how many rows something could have enough of them.
    pub look_at: Option<usize>,
    /// With how many new rows it certainly never ends.
    pub endless_after: Option<usize>,
    pub new_rows: usize,
    /// Whether everything else is there, so that rows can be added.
    pub has_started: bool,
    /// Whether nobody needs more rows.
    pub is_unneeded: bool,
    /// The result of the statement, if it's there already.
    pub result: Option<(Rows, Vec<String>)>,
}

impl Queue<'_, '_, '_> {
    /// Runs what every round does, until there's nothing new. One of the tables of the plan is the last round. Returns `false` if its rows can't come from
    /// here, before anything has changed.
    pub fn run_plan(&mut self, plan: &Plan, names: &[String]) -> Result<bool> {
        let (engine, memory) = (self.execution.engine(), self.execution.memory());
        // No other part has this number.
        let hashing = Hashing::of_part(u32::MAX as usize, 0, engine.options.groups.hash_mask);
        let is_last = |(origin, _): &(&Origin, &Facts)| matches!(origin, Origin::LastRound(_));
        let last = plan.tables().iter().position(is_last).expect("it reads the last round");
        if let Plan::Join { .. } = plan.source() {
            let mut plan = plan.clone();
            let tables = self.execution.tables_of(&mut plan, &[]);
            // Whatever can fail has to wait for the joins. Trying it without that isn't possible, because rows would be there already.
            let joins = Joins::new(&plan, hashing, false)?.expect("it has a join");
            return engine.feed_joins(&tables, names, &joins, last, memory, self.cancel, self);
        }
        self.cancel.start(|| Scanning { table: names[0].clone(), then: vec![], is_last: true, groups: None });
        if let Some(all) = self.execution.result(self.all).filter(|_| !self.is_distinct)
            && let Some(series) = Series::new(plan, &all.numbers(), &all.facts())
        {
            self.run_series(&series)?;
            return Ok(true);
        }
        let pipelines = Pipelines::new(plan, hashing)?;
        let Kind::Rows(select) = &pipelines.kind else { unreachable!("it has no aggregates") };
        let stop = Stop::new(self.cancel);
        let results = rows::Results::new(&select.output, memory, &stop, None);
        let tables = [OfTable::new(&pipelines.scan, TableKernel::new(&select.rows), [&select.rows], engine.options.filtering, memory)];
        self.feed(&pipelines.scan, &select.output, &stop, &|| Ok(rows::Worker::new(&results, &tables)))?;
        Ok(true)
    }

    /// The same if the second part only filters and calculates. Then generated code goes from one round to the next by itself.
    fn run_series(&mut self, series: &Series) -> Result<()> {
        let (width, kernel) = (series.columns.len(), GroupKernel::new(&series.pipeline));
        let Some(all) = self.execution.result(self.all) else { return Ok(()) };
        // Each row makes one other row at most, so there are never more that weren't read yet.
        let count = all.len() - self.done;
        let size = self.execution.engine().options.rounds.series.max(4 * count);
        let _reservation = self.execution.memory().reserve(size * width * 8)?;
        let mut rows = vec![0; size * width];
        for (number, row) in rows.chunks_exact_mut(width).take(count).enumerate() {
            for (place, value) in series.columns.iter().zip(all.row(self.done + number)) {
                [row[place.value], _] = value.expect("a series has no nulls");
            }
        }
        self.has_started = true;
        let (mut read, mut written) = (0, count);
        while read < written {
            if self.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if written == size {
                rows.copy_within(read * width.., 0);
                (read, written) = (0, written - read);
            }
            let Some(all) = self.execution.result(self.all) else { break };
            let room = (size - written).min(self.look_at.map_or(usize::MAX, |look_at| look_at.saturating_sub(all.len()).max(1)));
            let first = rows.as_mut_ptr();
            let mut state = GroupState { output: unsafe { first.add(written * width) }, ..NO_STATE };
            let result = unsafe { kernel.run(first.add(read * width).cast(), room, &mut state) };
            // If a row fails, those before it are there.
            let end = unsafe { state.output.offset_from(first) } as usize / width;
            self.execution.add_rows(self.all, &[&rows[written * width..end * width]], width, &series.columns)?;
            result?;
            self.count(end - written)?;
            (read, written) = (unsafe { state.slots.cast::<i64>().offset_from(first) } as usize / width, end);
            if self.is_time_to_look() && !self.look()? {
                break;
            }
        }
        Ok(())
    }

    /// Fails if it never ends.
    fn count(&mut self, new_rows: usize) -> Result<()> {
        self.new_rows += new_rows;
        if self.endless_after.is_some_and(|rows| self.new_rows >= rows) { Err(compiler::Error::Endless.into()) } else { Ok(()) }
    }

    /// Whether something could have enough rows by now.
    fn is_time_to_look(&self) -> bool {
        self.look_at.is_some_and(|look_at| self.execution.result(self.all).is_none_or(|all| all.len() >= look_at))
    }

    /// Lets the planner decide whether something that reads the rows can run, now that there are more of them. Returns whether to go on.
    fn look(&mut self) -> Result<bool> {
        let Some(rows) = self.tell() else { return Ok(false) };
        self.look_at = Some(rows.saturating_mul(2));
        while let Some(part) = self.planner.next()? {
            self.result = self.execution.run_part(part, self.planner, &self.cancel.beside())?;
            if self.result.is_some() {
                return Ok(false);
            }
        }
        self.is_unneeded = !self.planner.is_wanted(self.part);
        Ok(!self.is_unneeded)
    }

    /// Tells the planner what's known about the rows by now, and returns how many there are. `None` if nobody needs them anymore.
    pub fn tell(&mut self) -> Option<usize> {
        let facts = self.execution.result(self.all)?.facts();
        let rows = facts.most_rows;
        self.planner.grew(self.part, facts);
        Some(rows)
    }

    /// Keeps the strings of the rows that the threads have made so far.
    fn keep_texts<S: MakesRows>(&mut self, workers: &mut [S]) -> Result<()> {
        let texts: Vec<Vec<u8>> = workers.iter_mut().flat_map(MakesRows::take_texts).collect();
        let size = texts.iter().map(Vec::capacity).sum();
        if size == 0 { Ok(()) } else { self.execution.keep_texts(self.all, Arc::new(texts), size) }
    }

    /// Adds what the threads have made.
    fn add<S: MakesRows>(&mut self, workers: &mut [S], output: &Output, seen: &mut Option<Seen>) -> Result<()> {
        let mut pieces: Vec<(usize, &[i64])> = workers.iter().flat_map(|worker| worker.pieces()).collect();
        if pieces.is_empty() {
            return Ok(());
        }
        pieces.sort_by_key(|(morsel, _)| *morsel);
        let mut pieces: Vec<&[i64]> = pieces.into_iter().map(|(_, piece)| piece).collect();
        let new;
        if let (Some(seen), Some(all)) = (seen, self.execution.result(self.all)) {
            new = seen.add(&pieces, all, &self.execution.engine().options, self.cancel)?;
            pieces = vec![&new];
        }
        self.execution.add_rows(self.all, &pieces, output.width, &output.columns)?;
        workers.iter_mut().for_each(MakesRows::forget);
        Ok(())
    }

    fn run<S: MakesRows>(&mut self, scan: &Scan, output: &Output, stop: &Stop, start: &(impl Fn() -> Result<S> + Sync), workers: &mut Vec<S>) -> Result<()> {
        let kernels = &TextKernels::new(&scan.columns, self.execution.memory());
        let options = &self.execution.engine().options;
        let (threads, rounds) = (options.threads, &options.rounds);
        let mut seen = match self.execution.result(self.all) {
            Some(all) if self.is_distinct => Some(Seen::new(all, output.columns.clone(), output.width, options.groups.hash_mask, self.execution.memory())?),
            _ => None,
        };
        self.has_started = true;
        let (mut next, mut per_row) = (self.done, FIRST_GUESS);
        while let Some(rows) = self.execution.result(self.all).map(|all| all.len()).filter(|rows| next < *rows) {
            if stop.is_stopped() {
                return Err(Error::Cancelled);
            }
            let count = (rows - next).min(rounds.batch);
            let is_for_one = threads == 1 || (count as f64 * per_row) < rounds.for_one_thread;
            if !is_for_one {
                // Whatever fails takes the ends of its threads along, but not the strings of the rows that are there.
                self.keep_texts(workers)?;
            }
            let Some(all) = self.execution.result(self.all) else { break };
            let parts = &all.parts(next..next + count);
            let started = (count >= ENOUGH_TO_MEASURE).then(Instant::now);
            let mut used = 1;
            if is_for_one {
                if workers.is_empty() {
                    workers.push(start()?);
                }
                for (number, part) in parts.iter().enumerate() {
                    memory::run_morsel(part.columns(), number, 0..part.rows, kernels, &mut workers[0], stop)?;
                }
            } else {
                let size = ((rounds.per_morsel / per_row) as usize).clamp(64, memory::MORSEL).next_multiple_of(64);
                let morsels = parts.iter().flat_map(|part| (0..part.rows).step_by(size).map(move |start| (part, start..part.rows.min(start + size)))).enumerate();
                used = threads.min(count.div_ceil(size));
                let idle = Mutex::new(std::mem::take(workers));
                let go_on = || {
                    let worker = idle.lock().unwrap().pop();
                    worker.map_or_else(start, Ok)
                };
                *workers = in_parallel(used, morsels, self.cancel, go_on, |worker, (number, (part, morsel))| memory::run_morsel(part.columns(), number, morsel, kernels, worker, stop))?;
                workers.append(&mut idle.into_inner().unwrap());
            }
            if let Some(started) = started {
                per_row = (started.elapsed().as_nanos() as f64 * used as f64 / count as f64).max(0.1);
            }
            next += count;
            self.add(workers, output, &mut seen)?;
            self.count(self.execution.result(self.all).map_or(0, |all| all.len() - rows))?;
            if self.is_time_to_look() && !self.look()? {
                break;
            }
        }
        Ok(())
    }
}

impl Feeds for Queue<'_, '_, '_> {
    fn feed<S: MakesRows>(&mut self, scan: &Scan, output: &Output, stop: &Stop, start: &(impl Fn() -> Result<S> + Sync)) -> Result<()> {
        let mut workers = vec![];
        let result = self.run(scan, output, stop, start, &mut workers);
        // Also after an error, because the rows before it can be enough.
        let kept = self.keep_texts(&mut workers);
        result.and(kept)
    }
}
