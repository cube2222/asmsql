//! Queries without groups.

use crate::{
    Options, Result,
    batch::{Batch, Columns, TableKernel},
    group_table,
    limit::QueryMemory,
    result::Rows,
    schedule::{Cancel, Stop},
    sink::{BATCH, GroupKernel, NO_STATE, Sink},
    text::{self, GroupTexts},
};
use compiler::{GroupState, Merge, Output, Totals};
use std::cmp::Ordering;

/// The code of a query, which all threads share.
pub struct Kernels<'a> {
    aggregates: Vec<TableKernel<'a>>,
    texts: Option<TableKernel<'a>>,
}

impl<'a> Kernels<'a> {
    pub fn new(query: &'a Totals) -> Self {
        Kernels { aggregates: query.aggregates.iter().map(TableKernel::new).collect(), texts: query.texts.as_ref().map(TableKernel::new) }
    }
}

/// How many rows a state may have. With joins, there can be any number of them in a morsel, and up to 2^31 of them never overflow.
const MOST_ROWS: usize = 1 << 30;

/// What a single thread has calculated so far.
pub struct Worker<'a> {
    query: &'a Totals,
    kernels: &'a Kernels<'a>,
    batch: Batch<'a>,
    state: Vec<i64>,
    /// How many rows it has seen.
    rows: usize,
    /// The same for all states before. They never overflow. Texts stay in the state.
    totals: Vec<i128>,
    texts: GroupTexts<'a>,
    /// Row numbers, passed from one loop to the next.
    numbers: Vec<u32>,
}

impl<'a> Worker<'a> {
    pub fn new(query: &'a Totals, kernels: &'a Kernels<'a>, memory: &'a QueryMemory, batch: Batch<'a>) -> Self {
        let layout = &query.rows.layout;
        let fields = layout.fields.len();
        let numbers = if kernels.texts.is_some() { vec![0; BATCH + 8] } else { vec![] };
        Worker { query, kernels, batch, state: vec![0; fields], rows: 0, totals: vec![0; fields], texts: GroupTexts::new(layout, memory), numbers }
    }

    /// How many rows of the state have passed the filter.
    fn passed(&self) -> Option<usize> {
        self.query.passed.map(|field| self.state[field] as usize)
    }

    /// Adds the state to the totals, and starts a new one.
    fn finish_state(&mut self) {
        self.rows = 0;
        let fields = &self.query.rows.layout.fields;
        for ((total, slot), field) in self.totals.iter_mut().zip(&mut self.state).zip(fields) {
            if let Merge::Text { .. } | Merge::Rest = field.merge {
                continue;
            }
            merge(total, widen(std::mem::take(slot), field.merge), field.merge);
        }
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let before = self.passed();
        if unsafe { self.batch.start(columns, rows, &NO_STATE)? } > 0 {
            for kernel in &self.kernels.aggregates {
                unsafe { self.batch.run(columns, kernel, self.state.as_mut_ptr())? };
            }
            if let Some(kernel) = &self.kernels.texts {
                let mut state = GroupState { slots: self.state.as_mut_ptr().cast(), rows: self.numbers.as_mut_ptr(), ..NO_STATE };
                self.texts.start(&mut state, None);
                unsafe {
                    self.batch.run(columns, kernel, &raw mut state)?;
                    self.texts.finish(&state)?;
                }
            }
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
        Merge::Max | Merge::AddFloats => part as u64 as i128,
        Merge::Text { .. } | Merge::Rest => unreachable!("texts are merged separately"),
    }
}

/// The opposite.
fn narrow(total: i128, how: Merge) -> i64 {
    match how {
        Merge::Same | Merge::Add => total.try_into().expect("even the largest sum has a small high half"),
        Merge::Max | Merge::AddFloats => total as u64 as i64,
        // They are taken over from the texts.
        Merge::Text { .. } | Merge::Rest => 0,
    }
}

fn merge(total: &mut i128, part: i128, how: Merge) {
    match how {
        Merge::Same | Merge::Text { .. } | Merge::Rest => {}
        Merge::Add => *total += part,
        Merge::Max => *total = part.max(*total),
        Merge::AddFloats => *total = (f64::from_bits(*total as u64) + f64::from_bits(part as u64)).to_bits() as i128,
    }
}

/// The query's only row, or none if a filter or `OFFSET` removes it.
pub fn finish(query: &Totals, workers: Vec<Worker>, memory: &QueryMemory, options: &Options, stop: &Stop, cancel: &Cancel) -> Result<Rows> {
    let layout = &query.rows.layout;
    let mut totals = vec![0; layout.fields.len()];
    let (mut best_texts, mut texts) = (vec![0; layout.fields.len()], vec![]);
    for worker in workers {
        merge_texts(&mut best_texts, &worker.state, query);
        texts.append(&mut worker.texts.into_chunks());
        for ((total, part), field) in totals.iter_mut().zip(worker.totals).zip(&layout.fields) {
            merge(total, part, field.merge);
        }
    }
    for &[low, high] in &query.halves {
        let sum = totals[low] + (totals[high] << 32);
        (totals[low], totals[high]) = (sum & u32::MAX as i128, sum >> 32);
    }
    // Something that says that the group exists.
    totals[layout.marker] = 1;
    let mut group: Vec<i64> = totals.into_iter().zip(&layout.fields).map(|(total, field)| narrow(total, field.merge)).collect();
    layout.texts.iter().for_each(|&at| group[at..at + 3].copy_from_slice(&best_texts[at..at + 3]));
    let kernel = GroupKernel::new(&query.rows);
    if let Some(table) = &query.table {
        let ending = group_table::Ending::new(table, &query.output, memory, stop);
        let mut worker = group_table::Worker::new(&ending);
        unsafe { worker.add(&kernel, group.as_ptr().cast(), 1, NO_STATE)? };
        return ending.finish(vec![worker], options, cancel);
    }
    let Output { columns, width, offset, .. } = &query.output;
    let mut row = Vec::with_capacity(*width);
    let mut state = GroupState { output: row.as_mut_ptr(), ..NO_STATE };
    unsafe { kernel.run(group.as_ptr().cast(), 1, &mut state)? };
    unsafe { row.set_len(state.output.offset_from(row.as_ptr()) as usize) };
    let parts = if *offset == 0 { vec![row] } else { vec![] };
    Ok(Rows::new(columns.clone(), *width, parts, texts))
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
