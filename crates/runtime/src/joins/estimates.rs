//! Estimates for tables that aren't finished, from a few of their rows. See [`Estimates`].
//!
//! The filter of a table runs on these rows like on all others. Of those that pass, some keys are kept, and looked up in every table
//! that's finished. So conditions that depend on each other aren't a problem, also if they are about several tables.

use super::{Run, find, lookup::KeyKernel};
use crate::{
    Part, Result, Table,
    batch::{Batch, Columns, Filtering, Filters},
    limit::QueryMemory,
    record::{self, Detail},
    schedule::{Cancel, Stop},
    sink::{BATCH, NO_STATE, Sink},
    text::Texts,
};
use compiler::{Bytes, Estimates, Finished, JoinStep, KeyRows, Left, ROWS_PER_STEP, SampledTable, Stage};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap},
    ops::Range,
    sync::Arc,
    time::Instant,
};

/// About how many of the rows that pass a filter have their keys looked up.
const KEPT: usize = 4096;

/// How many times as long a sample takes if the files are somewhere else. That's only a guess.
const REMOTE: usize = 17;

/// How many bytes of compressed strings count as much as storing a row. Reading them takes longer than that, but it's only a guess that
/// it can be avoided. Without this, queries with few rows took up to 1.9 times as long in the Join Order Benchmark, and 1.14 times over
/// synthetic tables with long text. It makes no difference in TPC-H and TPC-DS, or for short text. With 400 or 6400 bytes, it's about as good:
/// single queries differ, in both directions.
const BYTES_PER_ROW: f64 = 1600.0;

/// If nothing was found, that doesn't mean that there's nothing.
const NOTHING: f64 = 0.5;

/// What the rule can ask about the tables of a query.
pub struct Asked<'r, 'a> {
    run: &'r Run<'a>,
    samples: &'r Samples<'a>,
    /// Since then, and what was found out, for the record.
    since: Instant,
    found: RefCell<Vec<(Left, usize)>>,
}

impl<'r, 'a> Asked<'r, 'a> {
    pub fn new(run: &'r Run<'a>, samples: &'r Samples<'a>) -> Self {
        Asked { run, samples, since: Instant::now(), found: RefCell::default() }
    }

    /// Says what was found out, and what that led to.
    pub fn say_picked(&self, step: Option<&JoinStep>) {
        let found = self.found.take();
        let Some(recorder) = self.run.cancel.recorder().filter(|_| !found.is_empty()) else { return };
        let picked: Vec<usize> = match step {
            Some(JoinStep::Store(stages)) => stages.iter().map(|stage| stage.table).collect(),
            Some(JoinStep::Mark(stage) | JoinStep::Last(stage) | JoinStep::ByRow(stage, _)) => vec![stage.table],
            None => vec![],
        };
        let has_choice = found.iter().any(|(left, _)| left.table != found[0].0.table);
        let of_table = |(Left { table, checked }, rows): (Left, usize)| record::RowsLeft { table: self.run.names[table].clone(), after: self.run.names_of(checked), rows, is_picked: has_choice && picked.contains(&table) };
        recorder.between(if step.is_some() { "pick next table" } else { "check filter" }, self.since, Detail::Left(found.into_iter().map(of_table).collect()));
    }
}

/// The samples that were taken so far, by the number of the table. There are several if it's made of others, because these can be very
/// different. Those that couldn't be read aren't tried again: if there's a reason for that, it will be an error once the whole table is read.
#[derive(Default)]
pub struct Samples<'a>(RefCell<BTreeMap<usize, Option<Vec<Sample<'a>>>>>);

/// What's known about a table from some of its rows.
struct Sample<'a> {
    /// How many rows there are where these come from.
    of: usize,
    /// How many it looked at, and how many of them passed the filter.
    rows: usize,
    passed: usize,
    /// How many of the latter are kept, and which of its places each one comes from.
    kept: usize,
    places: Vec<u64>,
    /// By the number of the key.
    keys: HashMap<usize, Keys>,
    /// For each finished table, which rows have a match there.
    matches: HashMap<usize, Vec<bool>>,
    /// What the keys have the addresses of.
    _texts: Vec<Texts<'a>>,
}

/// The values of a key in some rows. If one is null, its numbers don't mean anything.
#[derive(Default)]
struct Keys {
    width: usize,
    numbers: Vec<i64>,
    present: Vec<bool>,
}

impl Keys {
    fn of(&self, row: usize) -> &[i64] {
        &self.numbers[row * self.width..][..self.width]
    }

    /// Two of these are the same if the keys are.
    fn bytes(&self, row: usize) -> Vec<u8> {
        match *self.of(row) {
            [first, rest] => unsafe { Bytes { first: first as u64, rest: rest as u64 }.bytes().to_vec() },
            [number] => number.to_le_bytes().to_vec(),
            _ => unreachable!("only text has two numbers"),
        }
    }
}

impl Estimates for Asked<'_, '_> {
    fn most(&self, Left { table, checked }: &Left) -> usize {
        let Run { tables, joins, finished, .. } = self.run;
        if let Some(rows) = self.run.rows_of(*table) {
            return rows;
        }
        match &*tables[*table] {
            own @ Table::Union(_) => own.needed_rows(&joins.skipping(*table, checked, finished)),
            Table::Files(files) if files.known().is_some() => files.needed_rows(&joins.skipping(*table, checked, finished)),
            _ => joins.tables[*table].facts.estimated_rows.0,
        }
    }

    fn about(&self, left: &[Left]) -> Vec<f64> {
        self.take_samples(left.iter().filter(|left| self.is_missing(left)).cloned());
        let rows = |left: &Left| {
            let most = self.most(left) as f64;
            let mut samples = self.samples.0.borrow_mut();
            let samples = samples.get_mut(&left.table).and_then(Option::as_mut);
            samples.map_or(most, |samples| samples.iter_mut().map(|sample| sample.rows_left(self.run, left.table, &left.checked)).sum::<f64>().min(most))
        };
        let rows: Vec<f64> = left.iter().map(rows).collect();
        if self.run.cancel.recorder().is_some() {
            self.found.borrow_mut().extend(left.iter().cloned().zip(rows.iter().map(|rows| rows.round() as usize)));
        }
        rows
    }

    fn price(&self, left: &[Left]) -> usize {
        let missing = || left.iter().filter(|left| self.is_missing(left)).map(|left| self.run.tables[left.table].is_remote());
        // Those that are somewhere else are read at the same time.
        let times = if missing().any(|is_remote| is_remote) { REMOTE } else { missing().count() };
        times * self.run.engine.options.joins.sample_price
    }

    fn reading_texts(&self, Left { table, checked }: &Left, rows: f64) -> f64 {
        let Run { tables, joins, finished, .. } = self.run;
        let (texts, Table::Files(files)) = (joins.texts_after_filter(*table), &*tables[*table]) else { return 0.0 };
        if texts.is_empty() || self.run.rows_of(*table).is_some() {
            return 0.0;
        }
        let Some(known) = files.known() else { return 0.0 };
        let (parts, bytes) = files.needed(&joins.skipping(*table, checked, finished)).fold((0, 0), |(count, bytes), piece| (count + 1, bytes + known.table.bytes(piece, &texts)));
        // A page is always decompressed as a whole, however few of its strings are needed.
        bytes as f64 * (rows / parts.max(1) as f64).min(1.0) / BYTES_PER_ROW
    }

    fn rows_per_key(&self, table: usize, keys: &BTreeSet<usize>) -> f64 {
        let all = Left { table, checked: vec![] };
        if !self.samples.0.borrow().contains_key(&table) {
            let most = self.most(&all);
            let fewest = most as f64 / keys.iter().map(|key| self.run.joins.different_numbers(table, *key)).product::<f64>();
            if fewest > 1.0 || self.run.engine.options.joins.sample_price > most {
                return fewest.max(1.0);
            }
            self.take_samples([all]);
        }
        self.samples.0.borrow()[&table].iter().flatten().map(|sample| sample.rows_per_key(keys)).fold(1.0, f64::max)
    }

    fn is_remote(&self, table: usize) -> bool {
        self.run.tables[table].is_remote()
    }

    fn is_for_one_thread(&self, Left { table, checked }: &Left) -> bool {
        let Run { tables, joins, finished, .. } = self.run;
        tables[*table].is_for_one_thread(&joins.skipping(*table, checked, finished))
    }
}

impl<'a> Asked<'_, 'a> {
    /// Whether it takes a sample to say something about these rows. If it's all of them, there's no need for that.
    fn is_missing(&self, Left { table, checked }: &Left) -> bool {
        let is_all = checked.is_empty() && !self.run.joins.tables[*table].is_filtered();
        !is_all && self.run.rows_of(*table).is_none() && !self.samples.0.borrow().contains_key(table)
    }

    /// See [`Sample::different_keys`], for a table that was asked about before.
    pub fn different_keys(&self, table: usize, keys: &BTreeSet<usize>) -> Option<usize> {
        let samples = self.samples.0.borrow();
        samples.get(&table)?.as_ref()?.iter().map(|sample| sample.different_keys(keys)).sum()
    }

    /// Of all these tables at the same time. `checked` is only used to leave out what can't have a match.
    fn take_samples(&self, of: impl IntoIterator<Item = Left>) {
        let run = self.run;
        // A cycle can ask for the same table several times.
        let checked: BTreeMap<usize, Vec<usize>> = of.into_iter().map(|Left { table, checked }| (table, checked)).collect();
        let plans: Vec<(usize, SampledTable)> = checked.iter().map(|(table, checked)| (*table, run.joins.sampled(*table, checked, &run.finished))).collect();
        let samples: Vec<Option<Vec<Sample>>> = std::thread::scope(|scope| {
            let threads: Vec<_> = plans.iter().map(|(table, plan)| scope.spawn(|| run.samples(&run.tables[*table], plan).ok())).collect();
            threads.into_iter().map(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
        });
        self.samples.0.borrow_mut().extend(checked.into_keys().zip(samples));
    }
}

impl<'a> Run<'a> {
    /// How many rows of a table are left, if it's stored already.
    fn rows_of(&self, table: usize) -> Option<usize> {
        self.finished.iter().rev().find_map(|finished| match finished {
            Finished { stage: Stage { marks: Some(marked), .. }, .. } if *marked == table => Some(finished.marked),
            Finished { is_stored: true, .. } if finished.stage.table == table => Some(finished.rows),
            _ => None,
        })
    }

    /// One for each table that this one is made of.
    fn samples(&self, table: &Arc<Table>, plan: &SampledTable) -> Result<Vec<Sample<'a>>> {
        match &**table {
            Table::Union(union) => union.parts().map(|part| self.sample(&part.into(), plan)).collect(),
            table => Ok(vec![self.sample(table, plan)?]),
        }
    }

    fn sample(&self, table: &Table, SampledTable { scan, keys }: &SampledTable) -> Result<Sample<'a>> {
        let Run { engine, memory, .. } = *self;
        let kernels: Vec<KeyKernel> = keys.iter().map(|(_, key)| KeyKernel::new(key)).collect();
        let needed = kernels.iter().flat_map(|kernel| kernel.reads().iter().copied());
        let filters = Filters::with_lookups(scan, vec![], &[], needed, Filtering::First, memory);
        let start = || Ok(Worker::new(&kernels, Batch::new(&filters, &scan.columns), memory));
        // An error here mustn't cancel the whole query.
        let cancel = Cancel::new();
        let watch = engine.io.spawn({
            let (query, cancel) = (self.cancel.clone(), cancel.clone());
            async move {
                query.cancelled().await;
                cancel.cancel();
            }
        });
        let stop = Stop::new(&cancel);
        let read = || match engine.io.block_on(table.small_enough())? {
            Some(small) => engine.scan(&small, scan, Part::All, &stop, memory, start),
            None => engine.scan(table, scan, Part::Sample, &stop, memory, start),
        };
        let workers = read();
        watch.abort();
        Ok(Sample::new(table.needed_rows(scan), workers?.into_iter().map(|worker| worker.found).collect(), keys))
    }
}

/// What a thread has found.
struct Found<'a> {
    rows: usize,
    /// For each place, its number and how many rows passed there.
    places: Vec<(u64, usize)>,
    /// Of all these rows.
    keys: Vec<Keys>,
    texts: Texts<'a>,
}

struct Worker<'s, 'm> {
    kernels: &'s [KeyKernel<'s>],
    batch: Batch<'s>,
    /// The number of the next place. They are in the order of the table, so that a sample is the same every time.
    place: u64,
    found: Found<'m>,
    /// Output of the kernels.
    numbers: Vec<i64>,
    rows: Vec<u32>,
}

impl<'s, 'm> Worker<'s, 'm> {
    fn new(kernels: &'s [KeyKernel<'s>], batch: Batch<'s>, memory: &'m QueryMemory) -> Self {
        let keys = kernels.iter().map(|kernel| Keys { width: kernel.rows.width, ..Keys::default() }).collect();
        let found = Found { rows: 0, places: vec![], keys, texts: Texts::new(memory) };
        Worker { kernels, batch, place: 0, found, numbers: vec![], rows: vec![0; BATCH + ROWS_PER_STEP] }
    }

    fn add(&mut self, source: &mut dyn Columns, count: usize) -> Result<()> {
        let Worker { kernels, batch, found, numbers, rows, .. } = self;
        for (kernel, keys) in kernels.iter().zip(&mut found.keys) {
            batch.with_columns(source, kernel.reads(), |columns| unsafe { kernel.run(columns, count, rows, numbers) })?;
            kernel.rows.texts.iter().try_for_each(|at| unsafe { found.texts.keep_all(numbers, keys.width, *at) })?;
            let before = keys.present.len();
            keys.present.resize(before + count, !kernel.rows.can_be_null);
            if !kernel.rows.can_be_null {
                keys.numbers.extend(&*numbers);
                continue;
            }
            keys.numbers.resize((before + count) * keys.width, 0);
            for (row, key) in rows.iter().zip(numbers.chunks_exact(keys.width)) {
                let row = before + *row as usize;
                keys.present[row] = true;
                keys.numbers[row * keys.width..][..keys.width].copy_from_slice(key);
            }
        }
        Ok(())
    }
}

impl Sink for Worker<'_, '_> {
    fn start_morsel(&mut self, number: usize) {
        // For a table in memory, several places in a row can have the same one.
        if self.place >> 32 != number as u64 {
            self.place = (number as u64) << 32;
        }
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            self.add(columns, left)?;
        }
        self.batch.end(left);
        self.found.places.push((self.place, left));
        self.place += 1;
        self.found.rows += rows;
        Ok(())
    }
}

impl<'a> Sample<'a> {
    fn new(of: usize, found: Vec<Found<'a>>, keys: &[(usize, KeyRows)]) -> Self {
        // The places in the order of the table, each with the thread that has it, its first row there, and how many there are.
        let mut all: Vec<(u64, usize, Range<usize>)> = vec![];
        for (thread, Found { places, .. }) in found.iter().enumerate() {
            let mut next = 0;
            all.extend(places.iter().map(|(place, count)| {
                next += count;
                (*place, thread, next - count..next)
            }));
        }
        all.sort_unstable_by_key(|(place, ..)| *place);
        let passed = all.iter().map(|(.., rows)| rows.len()).sum::<usize>();
        // The same share of each one. These are rows that come right after each other, so it's still visible how often keys repeat.
        let share = |rows: Range<usize>| rows.start..rows.start + (rows.len() * KEPT.min(passed)).div_ceil(passed.max(1));
        let kept: Vec<(u64, usize, usize)> = all.into_iter().flat_map(|(place, thread, rows)| share(rows).map(move |row| (place, thread, row))).collect();
        let keys = keys.iter().enumerate().map(|(i, (number, key))| {
            let of = |(_, thread, row): &(u64, usize, usize)| (&found[*thread].keys[i], *row);
            let numbers = kept.iter().map(of).flat_map(|(keys, row)| keys.of(row)).copied().collect();
            (*number, Keys { width: key.width, numbers, present: kept.iter().map(of).map(|(keys, row)| keys.present[row]).collect() })
        });
        let keys = keys.collect();
        Sample {
            of,
            rows: found.iter().map(|found| found.rows).sum(),
            passed,
            kept: kept.len(),
            places: kept.iter().map(|(place, ..)| *place).collect(),
            keys,
            matches: HashMap::new(),
            _texts: found.into_iter().map(|found| found.texts).collect(),
        }
    }

    /// The rows that have all of these keys, and what these are together.
    fn together(&self, keys: &BTreeSet<usize>) -> (Vec<usize>, Vec<i64>) {
        let keys: Vec<&Keys> = keys.iter().map(|key| &self.keys[key]).collect();
        let rows: Vec<usize> = (0..self.kept).filter(|row| keys.iter().all(|key| key.present[*row])).collect();
        let numbers = rows.iter().flat_map(|row| keys.iter().flat_map(|key| key.of(*row))).copied().collect();
        (rows, numbers)
    }

    /// About how many rows of the table pass its filter, and have a match in all of these tables.
    fn rows_left(&mut self, run: &Run, of: usize, checked: &[usize]) -> f64 {
        for table in checked {
            if !self.matches.contains_key(table) {
                let finished = compiler::find_finished(*table, &run.finished);
                // Some of the keys can be from its matches in other tables.
                let has_keys = finished.stage.keys.iter().all(|key| self.keys.contains_key(key));
                let (rows, keys) = if has_keys { self.together(&finished.stage.keys) } else { Default::default() };
                let needs_match = run.joins.needs_match(of, *table).filter(|_| has_keys);
                // If they mustn't have a match, all others are left, and if it doesn't matter, all of them.
                let mut matches = vec![needs_match != Some(true); self.kept];
                if let Some(needs_match) = needs_match {
                    unsafe { find(&run.stored, *table).look_up(&keys, |key, _| matches[rows[key]] = needs_match) };
                }
                self.matches.insert(*table, matches);
            }
        }
        let matches: Vec<&Vec<bool>> = checked.iter().map(|table| &self.matches[table]).collect();
        let count = (0..self.kept).filter(|row| matches.iter().all(|matches| matches[*row])).count();
        let share = |count: usize, of: usize| if of == 0 { 1.0 } else { (count as f64).max(NOTHING) / of as f64 };
        self.of as f64 * share(self.passed, self.rows) * share(count, self.kept)
    }

    /// About how many different values these keys have, if most of them come in several places of the table. Otherwise, there can be far more of them.
    fn different_keys(&self, keys: &BTreeSet<usize>) -> Option<usize> {
        let mut places = HashMap::<Vec<Vec<u8>>, BTreeSet<u64>>::new();
        for row in self.together(keys).0 {
            let key = keys.iter().map(|key| self.keys[key].bytes(row)).collect();
            places.entry(key).or_default().insert(self.places[row]);
        }
        let all: usize = places.values().map(BTreeSet::len).sum();
        (2 * places.len() <= all).then_some(places.len())
    }

    /// About how many rows have the same key as a random one.
    fn rows_per_key(&self, keys: &BTreeSet<usize>) -> f64 {
        let (rows, _) = self.together(keys);
        // How many rows of each place have each key.
        let mut counts = HashMap::<Vec<Vec<u8>>, HashMap<u64, usize>>::new();
        for row in &rows {
            let key = keys.iter().map(|key| self.keys[key].bytes(*row)).collect();
            *counts.entry(key).or_default().entry(self.places[*row]).or_default() += 1;
        }
        let mut in_places = HashMap::<u64, usize>::new();
        rows.iter().for_each(|row| *in_places.entry(self.places[*row]).or_default() += 1);
        // Rows with the same key are often next to each other. So within a place, they only say how many there are around it. For the
        // whole table, what counts is how often two rows from different places have the same key.
        let pairs = |counts: &HashMap<u64, usize>| {
            let square = |count: usize| count as f64 * count as f64;
            square(counts.values().sum()) - counts.values().map(|count| square(*count)).sum::<f64>()
        };
        let share = counts.values().map(pairs).sum::<f64>() / pairs(&in_places).max(1.0);
        let nearby = rows.len() as f64 / counts.values().map(|counts| counts.len()).sum::<usize>().max(1) as f64;
        (self.of as f64 * self.passed as f64 / self.rows.max(1) as f64 * share).max(nearby).max(1.0)
    }
}
