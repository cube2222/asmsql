//! Estimates for tables that aren't finished, from a few of their rows. See [`Estimates`].
//!
//! The filter of a table runs on these rows like on all others. Of those that pass, some keys are kept, and looked up in every table
//! that's finished. So conditions that depend on each other aren't a problem, also if they are about several tables.

use super::{Run, find, lookup::KeyKernel};
use crate::{
    Part, Result, Table,
    batch::{Batch, Columns, Filtering, Filters},
    limit::QueryMemory,
    sample::pick,
    schedule::{Cancel, Stop},
    sink::{BATCH, NO_STATE, Sink},
    text::Texts,
};
use compiler::{Estimates, KeyRows, ROWS_PER_STEP, SampledTable, Scan, Text};
use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

/// How many of the rows that pass a filter have their keys looked up.
const KEPT: usize = 4096;

/// How many times as long a sample takes if the files are somewhere else.
const REMOTE: usize = 50;

/// If nothing was found, that doesn't mean that there's nothing.
const NOTHING: f64 = 0.5;

/// What the rule can ask about the tables of a query.
pub struct Asked<'r, 'a> {
    pub run: &'r Run<'a>,
    pub samples: &'r Samples<'a>,
}

/// The samples that were taken so far, by the number of the table.
#[derive(Default)]
pub struct Samples<'a>(RefCell<HashMap<usize, Sample<'a>>>);

/// What's known about a table from some of its rows.
struct Sample<'a> {
    /// How many rows there are where these come from.
    of: usize,
    /// How many it looked at, and how many of them passed the filter.
    rows: usize,
    passed: usize,
    /// How many of the latter are kept, and which of its places each one comes from.
    kept: usize,
    places: Vec<u32>,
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
            [first, rest] => unsafe { Text { first: first as u64, rest: rest as u64 }.bytes().to_vec() },
            [number] => number.to_le_bytes().to_vec(),
            _ => unreachable!("only text has two numbers"),
        }
    }
}

impl Estimates for Asked<'_, '_> {
    fn most_rows(&self, table: usize, checked: &[usize]) -> usize {
        let Run { tables, joins, finished, .. } = self.run;
        rows_to_read(&tables[table], &joins.sampled(table, checked, finished).scan)
    }

    fn rows_left(&self, asked: &[(usize, Vec<usize>)]) -> Vec<f64> {
        self.take_samples(asked);
        let rows = |(table, checked): &(usize, Vec<usize>)| {
            let most = self.most_rows(*table, checked) as f64;
            let mut samples = self.samples.0.borrow_mut();
            samples.get_mut(table).map_or(most, |sample| sample.rows_left(self.run, checked).min(most))
        };
        asked.iter().map(rows).collect()
    }

    fn rows_per_key(&self, table: usize, keys: &BTreeSet<usize>) -> f64 {
        // There can't be more different keys than numbers between the smallest and the largest.
        let schema = &self.run.joins.tables[table].schema;
        let numbers = |key: &usize| {
            let bounds = self.run.joins.keys[*key].of[&table].bounds(&|column| schema.columns[column].bounds());
            (bounds.max as f64 - bounds.min as f64 + 1.0).max(1.0)
        };
        let fewest = self.most_rows(table, &[]) as f64 / keys.iter().map(numbers).product::<f64>();
        if fewest > 1.0 || self.price(&[table]) > self.most_rows(table, &[]) {
            return fewest.max(1.0);
        }
        self.take_samples(&[(table, vec![])]);
        self.samples.0.borrow_mut().get_mut(&table).map_or(1.0, |sample| sample.rows_per_key(keys))
    }

    fn price(&self, tables: &[usize]) -> usize {
        let samples = self.samples.0.borrow();
        let missing = || tables.iter().filter(|table| !samples.contains_key(table)).map(|table| self.run.tables[*table].is_remote());
        // Those that are somewhere else are read at the same time.
        let times = if missing().any(|is_remote| is_remote) { REMOTE } else { missing().count() };
        times * self.run.engine.options.joins.sample_price
    }
}

impl<'a> Asked<'_, 'a> {
    /// For all tables that have none yet, at the same time. If one can't be read, it stays without: the same will happen again once
    /// it's really needed, and is an error then.
    fn take_samples(&self, asked: &[(usize, Vec<usize>)]) {
        let run = self.run;
        let missing = asked.iter().filter(|(table, _)| !self.samples.0.borrow().contains_key(table));
        let plans: Vec<(usize, SampledTable)> = missing.map(|(table, checked)| (*table, run.joins.sampled(*table, checked, &run.finished))).collect();
        let samples: Vec<Result<Sample>> = std::thread::scope(|scope| {
            let threads: Vec<_> = plans.iter().map(|(table, plan)| scope.spawn(|| run.sample(*table, plan))).collect();
            threads.into_iter().map(|thread| thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))).collect()
        });
        let samples = plans.iter().zip(samples).filter_map(|((table, _), sample)| Some((*table, sample.ok()?)));
        self.samples.0.borrow_mut().extend(samples);
    }
}

impl<'a> Run<'a> {
    fn sample(&self, table: usize, SampledTable { scan, keys }: &SampledTable) -> Result<Sample<'a>> {
        let Run { engine, memory, .. } = *self;
        let kernels: Vec<KeyKernel> = keys.iter().map(|(_, key)| KeyKernel::new(key)).collect();
        let needed = kernels.iter().flat_map(|kernel| kernel.reads().iter().copied());
        let filters = Filters::with_lookups(scan, vec![], needed, Filtering::First);
        let place = AtomicU32::new(0);
        let start = || Ok(Worker::new(&kernels, Batch::new(&filters, &scan.columns), &place, memory));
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
        let read = || match &*self.tables[table] {
            Table::Lines(lines) => {
                let lines = Table::Lines(engine.io.block_on(lines.sample())?);
                engine.scan(&lines, scan, Part::All, &stop, start)
            }
            table => engine.scan(table, scan, Part::Sample, &stop, start),
        };
        let workers = read();
        watch.abort();
        let of = rows_to_read(&self.tables[table], scan);
        Ok(Sample::new(of, workers?.into_iter().map(|worker| worker.found).collect(), keys))
    }
}

/// How many rows of a table a scan can't leave out.
fn rows_to_read(table: &Table, scan: &Scan) -> usize {
    match table {
        Table::Parquet(table) => table.needed_rows(scan),
        table => table.schema().estimated_rows,
    }
}

/// What a thread has found.
struct Found<'a> {
    rows: usize,
    passed: usize,
    places: Vec<u32>,
    keys: Vec<Keys>,
    texts: Texts<'a>,
}

struct Worker<'s, 'm> {
    kernels: &'s [KeyKernel<'s>],
    batch: Batch<'s>,
    /// How many places all threads together have seen.
    place: &'s AtomicU32,
    found: Found<'m>,
    /// Output of the kernels.
    numbers: Vec<i64>,
    rows: Vec<u32>,
}

impl<'s, 'm> Worker<'s, 'm> {
    fn new(kernels: &'s [KeyKernel<'s>], batch: Batch<'s>, place: &'s AtomicU32, memory: &'m QueryMemory) -> Self {
        let keys = kernels.iter().map(|kernel| Keys { width: kernel.rows.width, ..Keys::default() }).collect();
        let found = Found { rows: 0, passed: 0, places: vec![], keys, texts: Texts::new(memory) };
        Worker { kernels, batch, place, found, numbers: vec![], rows: vec![0; BATCH + ROWS_PER_STEP] }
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
    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            self.add(columns, left)?;
        }
        self.batch.end(left);
        let place = self.place.fetch_add(1, Relaxed);
        self.found.places.extend(std::iter::repeat_n(place, left));
        self.found.rows += rows;
        self.found.passed += left;
        Ok(())
    }
}

impl<'a> Sample<'a> {
    fn new(of: usize, found: Vec<Found<'a>>, keys: &[(usize, KeyRows)]) -> Self {
        let sum = |count: fn(&Found) -> usize| found.iter().map(count).sum::<usize>();
        let (rows, passed) = (sum(|found| found.rows), sum(|found| found.passed));
        // Some from everywhere.
        let kept: Vec<usize> = pick(passed, KEPT).collect();
        let some = |all: &mut dyn Iterator<Item = u32>| kept.iter().scan(0, |next, row| {
            let value = all.nth(row - *next);
            *next = row + 1;
            value
        }).collect::<Vec<u32>>();
        let places = some(&mut found.iter().flat_map(|found| found.places.iter().copied()));
        let keys = keys.iter().enumerate().map(|(i, (number, key))| {
            let width = key.width;
            let all: Vec<i64> = found.iter().flat_map(|found| &found.keys[i].numbers).copied().collect();
            let present: Vec<bool> = found.iter().flat_map(|found| &found.keys[i].present).copied().collect();
            let numbers = kept.iter().flat_map(|row| &all[row * width..][..width]).copied().collect();
            (*number, Keys { width, numbers, present: kept.iter().map(|row| present[*row]).collect() })
        });
        Sample { of, rows, passed, kept: kept.len(), places, keys: keys.collect(), matches: HashMap::new(), _texts: found.into_iter().map(|found| found.texts).collect() }
    }

    /// The rows that have all of these keys, and what these are together.
    fn together(&self, keys: &BTreeSet<usize>) -> (Vec<usize>, Vec<i64>) {
        let keys: Vec<&Keys> = keys.iter().map(|key| &self.keys[key]).collect();
        let rows: Vec<usize> = (0..self.kept).filter(|row| keys.iter().all(|key| key.present[*row])).collect();
        let numbers = rows.iter().flat_map(|row| keys.iter().flat_map(|key| key.of(*row))).copied().collect();
        (rows, numbers)
    }

    /// About how many rows of the table pass its filter, and have a match in all of these tables.
    fn rows_left(&mut self, run: &Run, checked: &[usize]) -> f64 {
        for table in checked {
            if !self.matches.contains_key(table) {
                let finished = run.finished.iter().find(|finished| finished.stage.table == *table).expect("it's finished");
                let (rows, keys) = self.together(&finished.stage.keys);
                let mut matches = vec![false; self.kept];
                unsafe { find(&run.stored, *table).look_up(&keys, &mut vec![], |key, _| matches[rows[key]] = true) };
                self.matches.insert(*table, matches);
            }
        }
        let matches: Vec<&Vec<bool>> = checked.iter().map(|table| &self.matches[table]).collect();
        let count = (0..self.kept).filter(|row| matches.iter().all(|matches| matches[*row])).count();
        let share = |count: usize, of: usize| if of == 0 { 1.0 } else { (count as f64).max(NOTHING) / of as f64 };
        self.of as f64 * share(self.passed, self.rows) * share(count, self.kept)
    }

    /// About how many rows have the same key as a random one.
    fn rows_per_key(&mut self, keys: &BTreeSet<usize>) -> f64 {
        let (rows, _) = self.together(keys);
        let mut same = HashMap::<Vec<Vec<u8>>, Vec<u32>>::new();
        for row in &rows {
            let key = keys.iter().map(|key| self.keys[key].bytes(*row)).collect();
            same.entry(key).or_default().push(self.places[*row]);
        }
        // Rows with the same key are often next to each other. So within a place, they only say how many there are around it. For the
        // whole table, what counts is how often two places have the same key.
        same.values_mut().for_each(|places| {
            places.sort_unstable();
            places.dedup();
        });
        let pairs = |count: usize| count as f64 * (count as f64 - 1.0) / 2.0;
        let different: usize = same.values().map(|places| places.len()).sum();
        let nearby = rows.len() as f64 / different.max(1) as f64;
        let share = same.values().map(|places| pairs(places.len())).sum::<f64>() / pairs(different).max(1.0);
        (self.of as f64 * self.passed as f64 / self.rows.max(1) as f64 * share).max(nearby).max(1.0)
    }
}
