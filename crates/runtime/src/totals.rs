//! Queries without groups.
//!
//! If a query only asks for the smallest and largest values of some columns, threads tell each other the best ones so far. Then parts of the table that can't have
//! a better one aren't needed.

use crate::{
    Options, Result,
    batch::{Batch, Columns, OfTable, TableKernel},
    bound::{Bound, TextBound},
    group_table,
    limit::{QueryMemory, Reservation},
    quantiles::Sample,
    result::Rows,
    rows::{Results, Writer, collect},
    schedule::{Cancel, Stop},
    sink::{BATCH, GroupKernel, NO_STATE, Sink},
    text::{self, GroupTexts},
};
use compiler::{Bytes, ExtremeOfColumn, OverTable, GroupState, Merge, Sketch, Totals, Distances, merge_spreads, multiplied};
use std::{cmp::Ordering, collections::{BTreeMap, btree_map::Entry}};

/// The code of a query, which all threads share.
pub struct Kernels<'a> {
    aggregates: Vec<TableKernel<'a>>,
    texts: Vec<TableKernel<'a>>,
    sketches: Vec<TableKernel<'a>>,
    samples: Vec<TableKernel<'a>>,
}

impl<'a> Kernels<'a> {
    pub fn new(query: &'a Totals) -> Self {
        let all = |tables: &'a [OverTable]| tables.iter().map(TableKernel::new).collect();
        Kernels { aggregates: all(&query.aggregates), texts: all(&query.texts), sketches: all(&query.sketches), samples: query.samples.iter().map(|sample| TableKernel::new(&sample.values)).collect() }
    }
}

/// How many rows a state may have. With joins, there can be any number of them in a morsel, and up to 2^31 of them never overflow.
const MOST_ROWS: usize = 1 << 30;

/// What a single thread has calculated so far.
pub struct Worker<'a> {
    query: &'a Totals,
    tables: &'a [OfTable<'a, Kernels<'a>>],
    kernels: &'a Kernels<'a>,
    batch: Batch<'a>,
    state: Vec<i64>,
    /// Where the spreads are that don't know yet what's close to their values, see [`Merge::Spread`].
    without_start: Vec<usize>,
    /// How many rows it has seen.
    rows: usize,
    /// The same for all states before. They never overflow. Texts stay in the state.
    totals: Vec<i128>,
    texts: GroupTexts<'a>,
    /// Whose addresses are in these fields of the state.
    sketches: Vec<(usize, Box<Sketch>)>,
    samples: Vec<Sample>,
    /// For each of the extremes, what the others know about it: the distance, or both numbers of the text.
    told: Vec<[i64; 2]>,
    stop: &'a Stop,
    /// Row numbers and hashes, passed from one loop to the next.
    numbers: Vec<u32>,
    hashes: Vec<u32>,
    _reservation: Reservation<'a>,
}

impl<'a> Worker<'a> {
    /// The query can be the one of any table.
    pub fn new(query: &'a Totals, tables: &'a [OfTable<'a, Kernels<'a>>], memory: &'a QueryMemory, stop: &'a Stop, threads: usize) -> Result<Self> {
        let (kernels, batch) = (&tables[0].kernels, tables[0].batch());
        let layout = &query.rows.layout;
        let fields = layout.fields.len();
        let buffer = |is_needed: bool| if is_needed { vec![0; BATCH + 8] } else { vec![] };
        let (numbers, hashes) = (buffer(!kernels.texts.is_empty() || !kernels.sketches.is_empty() || !kernels.samples.is_empty()), buffer(!kernels.sketches.is_empty()));
        let mut sketches: Vec<(usize, Box<Sketch>)> = (0..fields).filter(|field| layout.fields[*field].merge == Merge::Sketch).map(|field| (field, Sketch::new())).collect();
        let samples: Vec<Sample> = kernels.samples.iter().map(|_| Sample::new(threads)).collect();
        let reservation = memory.reserve(sketches.len() * size_of::<Sketch>() + samples.len() * (Sample::most(threads) + BATCH) * size_of::<i64>())?;
        let mut state = vec![0; fields];
        sketches.iter_mut().for_each(|(field, sketch)| state[*field] = &raw mut **sketch as i64);
        let without_start = (0..fields).filter(|field| layout.fields[*field].merge.is_spread()).collect();
        let (texts, told) = (GroupTexts::new(layout, None, memory), vec![[0; 2]; query.extremes.len()]);
        Ok(Worker { query, tables, kernels, batch, state, without_start, rows: 0, totals: vec![0; fields], texts, sketches, samples, told, stop, numbers, hashes, _reservation: reservation })
    }

    /// How many rows of the state have passed the filter.
    fn passed(&self) -> Option<usize> {
        self.query.passed.map(|field| self.state[field] as usize)
    }

    /// Adds the state to the totals, and starts a new one.
    fn finish_state(&mut self) {
        self.rows = 0;
        let fields = &self.query.rows.layout.fields;
        for (at, field) in fields.iter().enumerate() {
            match field.merge {
                Merge::Text { .. } | Merge::Sketch | Merge::Pieces | Merge::Rest | Merge::OfSpread => {}
                Merge::Spread(kind) => {
                    let part = at..at + kind.fields();
                    merge_spread(kind, &mut self.totals[part.clone()], &self.state[part.clone()].iter().map(|field| *field as i128).collect::<Vec<_>>());
                    // The next values are measured from the same numbers.
                    self.state[at] = 0;
                    self.state[at + 1 + kind.values()..part.end].fill(0);
                }
                how => merge(&mut self.totals[at], widen(std::mem::take(&mut self.state[at]), how), how),
            }
        }
    }

    /// Tells the others about values that are better than all before.
    fn tell_extremes(&mut self) {
        for (number, (ExtremeOfColumn { key, field, start, largest }, told)) in self.query.extremes.iter().zip(&mut self.told).enumerate() {
            if key.text.is_none() {
                let distance = self.state[*field];
                if distance as u64 <= told[0] as u64 {
                    continue;
                }
                *told = [distance, 0];
                let value = if *largest { start.wrapping_add(distance) } else { start.wrapping_sub(distance) };
                self.stop.tighten(number, key.better_than(value).map(|word| Bound { word, text: None }));
                continue;
            }
            let [first, rest, room] = self.state[*field..][..3] else { unreachable!("a text has three fields") };
            if room == 0 || *told == [first, rest] {
                continue;
            }
            *told = [first, rest];
            let text = Bytes { first: first as u64, rest: rest as u64 };
            let text = unsafe { text.bytes() };
            let [(word, _), _] = key.first_texts(Some([Some(text); 2]), false);
            self.stop.tighten(number, Some(Bound { word, text: Some(TextBound { text: text.into(), descending: *largest, included: false }) }));
        }
    }

    /// Adds some of the rows to each sample.
    ///
    /// # Safety
    /// See [`Sink::batch`].
    unsafe fn take_samples(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        for (kernel, sample) in self.kernels.samples.iter().zip(&mut self.samples) {
            let count = sample.choose(rows, &mut self.numbers);
            if count == 0 {
                continue;
            }
            sample.values.reserve(count);
            let end = unsafe { sample.values.as_mut_ptr().add(sample.values.len()) };
            let mut state = GroupState { rows: self.numbers.as_mut_ptr(), buffered: count as u64, output: end, ..NO_STATE };
            unsafe {
                self.batch.run(columns, kernel, &raw mut state)?;
                sample.values.set_len(sample.values.len() + state.output.offset_from_unsigned(end));
            }
            sample.shrink();
        }
        Ok(())
    }

    /// Runs the code for aggregates that aren't text.
    ///
    /// # Safety
    /// See [`Sink::batch`].
    unsafe fn aggregate(&mut self, columns: &mut dyn Columns) -> Result<()> {
        self.kernels.aggregates.iter().try_for_each(|kernel| unsafe { self.batch.run(columns, kernel, self.state.as_mut_ptr()) })
    }

    /// The same for the first batches. Once there are values, their average is a good number to measure all others from, but these have to
    /// be measured again. That happens twice, so that it's exactly the value if all of them are the same. Then all distances are 0.
    ///
    /// # Safety
    /// See [`Sink::batch`].
    unsafe fn aggregate_first(&mut self, columns: &mut dyn Columns) -> Result<()> {
        let mut before = self.state.clone();
        unsafe { self.aggregate(columns)? };
        let with_values = self.without_start.extract_if(.., |at| self.state[*at] > 0);
        let starts: Vec<usize> = with_values.collect();
        if starts.is_empty() {
            return Ok(());
        }
        for _ in 0..2 {
            for &at in &starts {
                let Merge::Spread(kind) = self.query.rows.layout.fields[at].merge else { unreachable!("it's a spread") };
                let values = kind.values();
                for start in at + 1..at + 1 + values {
                    let float = |field: usize| f64::from_bits(self.state[field] as u64);
                    before[start] = (float(start) + float(start + values) / self.state[at] as f64).to_bits() as i64;
                }
            }
            self.state = before.clone();
            unsafe { self.aggregate(columns)? };
        }
        Ok(())
    }
}

impl Sink for Worker<'_> {
    fn start_table(&mut self, number: usize) {
        (self.kernels, self.batch) = (&self.tables[number].kernels, self.tables[number].batch());
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let before = self.passed();
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            if self.without_start.is_empty() {
                unsafe { self.aggregate(columns)? };
            } else {
                unsafe { self.aggregate_first(columns)? };
            }
            for kernel in &self.kernels.texts {
                let mut state = GroupState { slots: self.state.as_mut_ptr().cast(), rows: self.numbers.as_mut_ptr(), ..NO_STATE };
                self.texts.start(&mut state, None);
                unsafe {
                    self.batch.run(columns, kernel, &raw mut state)?;
                    self.texts.finish(&state)?;
                }
            }
            for kernel in &self.kernels.sketches {
                let mut state = GroupState { slots: self.state.as_mut_ptr().cast(), rows: self.numbers.as_mut_ptr(), hashes: self.hashes.as_mut_ptr(), ..NO_STATE };
                unsafe { self.batch.run(columns, kernel, &raw mut state)? };
            }
            unsafe { self.take_samples(columns, left)? };
            self.tell_extremes();
        }
        self.batch.end(self.passed().zip(before).map_or(rows, |(after, before)| after - before));
        self.rows += rows;
        if self.rows >= MOST_ROWS {
            self.finish_state();
        }
        Ok(())
    }

    fn end_morsel(&mut self) {
        self.finish_state();
    }
}

/// What a number in a thread's state stands for.
fn widen(part: i64, how: Merge) -> i128 {
    match how {
        Merge::Same | Merge::Add => part as i128,
        Merge::Max | Merge::AddFloats | Merge::MultiplyFloats | Merge::Or | Merge::Xor => part as u64 as i128,
        Merge::Text { .. } | Merge::Sketch | Merge::Pieces | Merge::Rest | Merge::Spread(_) | Merge::OfSpread => unreachable!("these are merged separately"),
        Merge::Best | Merge::BestText | Merge::OfBest => unreachable!("queries with these have groups"),
    }
}

/// The opposite.
fn narrow(total: i128, how: Merge) -> i64 {
    match how {
        // Even the largest sum has a small high half, unless a file is wrong about how large its values are. Then the sum is wrong as well.
        Merge::Same | Merge::Add | Merge::Sketch | Merge::Spread(_) | Merge::OfSpread => total as i64,
        Merge::Max | Merge::AddFloats | Merge::MultiplyFloats | Merge::Or | Merge::Xor => total as u64 as i64,
        // They are taken over from the texts.
        Merge::Text { .. } | Merge::Pieces | Merge::Rest => 0,
        Merge::Best | Merge::BestText | Merge::OfBest => unreachable!("queries with these have groups"),
    }
}

fn merge(total: &mut i128, part: i128, how: Merge) {
    match how {
        Merge::Same | Merge::Text { .. } | Merge::Sketch | Merge::Pieces | Merge::Rest | Merge::Spread(_) | Merge::OfSpread | Merge::Best | Merge::BestText | Merge::OfBest => {}
        Merge::Add => *total += part,
        Merge::Max => *total = part.max(*total),
        Merge::MultiplyFloats => *total = multiplied(*total as u64 as i64, part as u64 as i64) as u64 as i128,
        Merge::Or => *total |= part,
        Merge::Xor => *total ^= part,
        Merge::AddFloats => *total = (f64::from_bits(*total as u64) + f64::from_bits(part as u64)).to_bits() as i128,
    }
}

/// Merges the numbers of a [`Merge::Spread`].
fn merge_spread(kind: Distances, totals: &mut [i128], more: &[i128]) {
    let [mut fields, more] = [&*totals, more].map(|fields| fields.iter().map(|field| *field as i64).collect::<Vec<_>>());
    merge_spreads(kind, &mut fields, &more);
    totals.iter_mut().zip(fields).for_each(|(total, field)| *total = field as i128);
}

/// The query's only row, or none if a filter or `OFFSET` removes it.
pub fn finish(query: &Totals, workers: Vec<Worker>, memory: &QueryMemory, options: &Options, stop: &Stop, cancel: &Cancel) -> Result<Rows> {
    let layout = &query.rows.layout;
    let mut totals = vec![0; layout.fields.len()];
    let (mut best_texts, mut texts) = (vec![0; layout.fields.len()], vec![]);
    let mut sketches: BTreeMap<usize, Box<Sketch>> = BTreeMap::new();
    let mut samples: Vec<Sample> = vec![];
    for worker in workers {
        if samples.is_empty() {
            samples = worker.samples;
        } else {
            samples.iter_mut().zip(worker.samples).for_each(|(all, sample)| all.merge(sample));
        }
        merge_texts(&mut best_texts, &worker.state, query);
        texts.append(&mut worker.texts.into_chunks());
        for (at, sketch) in worker.sketches {
            match sketches.entry(at) {
                Entry::Occupied(all) => all.into_mut().merge(&sketch),
                Entry::Vacant(none) => _ = none.insert(sketch),
            }
        }
        for (at, field) in layout.fields.iter().enumerate() {
            match field.merge {
                Merge::Spread(kind) => merge_spread(kind, &mut totals[at..at + kind.fields()], &worker.totals[at..at + kind.fields()]),
                how => merge(&mut totals[at], worker.totals[at], how),
            }
        }
    }
    for &[low, high] in &query.halves {
        let sum = totals[low] + (totals[high] << 32);
        (totals[low], totals[high]) = (sum & u32::MAX as i128, sum >> 32);
    }
    sketches.into_iter().for_each(|(at, sketch)| totals[at] = sketch.estimate() as i128);
    for (sample, compiler::Sample { field, ranks, .. }) in samples.into_iter().zip(&query.samples) {
        totals[*field..].iter_mut().zip(sample.finish(ranks)).for_each(|(total, number)| *total = number as i128);
    }
    // Something that says that the group exists.
    totals[layout.marker] = 1;
    let mut group: Vec<i64> = totals.into_iter().zip(&layout.fields).map(|(total, field)| narrow(total, field.merge)).collect();
    layout.texts.iter().for_each(|&at| group[at..at + 3].copy_from_slice(&best_texts[at..at + 3]));
    let kernel = GroupKernel::new(&query.rows);
    if let Some(table) = &query.table {
        let ending = group_table::Ending::new(table, &query.output, memory, stop, None, None);
        let mut worker = group_table::Worker::new(&ending);
        unsafe { worker.add(&kernel, group.as_ptr().cast(), 1, NO_STATE)? };
        return ending.finish(vec![worker], options, cancel);
    }
    let results = Results::of_groups(&query.output, memory, stop, true);
    let mut writer = Writer::new(&results);
    let mut state = writer.state(1)?;
    unsafe { kernel.run(group.as_ptr().cast(), 1, &mut state)? };
    writer.add(&state)?;
    collect(&results, vec![writer], options, cancel)?.keep_texts(1, texts, memory)
}

/// Takes over the texts of a thread that are larger or smaller than the ones so far.
fn merge_texts(best: &mut [i64], state: &[i64], query: &Totals) {
    let layout = &query.rows.layout;
    for &at in &layout.texts {
        let Merge::Text { largest } = layout.fields[at].merge else { unreachable!("there are no keys") };
        let (best, text) = (&mut best[at..at + 3], &state[at..at + 3]);
        let better = if largest { Ordering::Greater } else { Ordering::Less };
        if text[2] != 0 && (best[2] == 0 || unsafe { text::compare(text, best) } == better) {
            best.copy_from_slice(text);
        }
    }
}
