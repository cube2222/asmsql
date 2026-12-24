//! Queries without groups.

use crate::{
    Result,
    batch::{Batch, Columns, TableKernel},
    result::Rows,
    sink::{GroupKernel, NO_STATE, Sink},
};
use compiler::{GroupState, Merge, Output, Totals};

/// What a single thread has calculated so far.
pub struct Worker<'a> {
    query: &'a Totals,
    kernels: &'a [TableKernel<'a>],
    batch: Batch<'a>,
    state: Vec<i64>,
    /// The same for all morsels that ended. They never overflow.
    totals: Vec<i128>,
}

impl<'a> Worker<'a> {
    pub fn new(query: &'a Totals, kernels: &'a [TableKernel<'a>], batch: Batch<'a>) -> Self {
        let fields = query.rows.layout.fields.len();
        Worker { query, kernels, batch, state: vec![0; fields], totals: vec![0; fields] }
    }

    /// How many rows of the morsel have passed the filter so far.
    fn passed(&self) -> Option<usize> {
        self.query.passed.map(|field| self.state[field] as usize)
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let before = self.passed();
        if unsafe { self.batch.start(columns, rows, &NO_STATE)? } > 0 {
            for kernel in self.kernels {
                unsafe { self.batch.run(columns, kernel, self.state.as_mut_ptr())? };
            }
        }
        self.batch.end(self.passed().zip(before).map_or(rows, |(after, before)| after - before));
        Ok(())
    }

    fn end_morsel(&mut self) {
        let fields = &self.query.rows.layout.fields;
        for ((total, slot), field) in self.totals.iter_mut().zip(&mut self.state).zip(fields) {
            merge(total, widen(std::mem::take(slot), field.merge), field.merge);
        }
    }
}

/// What a number in a thread's state stands for.
fn widen(part: i64, how: Merge) -> i128 {
    match how {
        Merge::Same | Merge::Add => part as i128,
        Merge::Max => part as u64 as i128,
    }
}

/// The opposite.
fn narrow(total: i128, how: Merge) -> i64 {
    match how {
        Merge::Same | Merge::Add => total.try_into().expect("even the largest sum has a small high half"),
        Merge::Max => total as u64 as i64,
    }
}

fn merge(total: &mut i128, part: i128, how: Merge) {
    match how {
        Merge::Same => {}
        Merge::Add => *total += part,
        Merge::Max => *total = part.max(*total),
    }
}

/// The query's only row, or none if a filter or `OFFSET` removes it.
pub fn finish(query: &Totals, workers: Vec<Worker>) -> Result<Rows> {
    let layout = &query.rows.layout;
    let mut totals = vec![0; layout.fields.len()];
    for worker in workers {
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
    let group: Vec<i64> = totals.into_iter().zip(&layout.fields).map(|(total, field)| narrow(total, field.merge)).collect();
    let Output { columns, width, offset, .. } = &query.output;
    let mut row = Vec::with_capacity(*width);
    let mut state = GroupState { output: row.as_mut_ptr(), ..NO_STATE };
    unsafe { GroupKernel::new(&query.rows).run(group.as_ptr().cast(), 1, &mut state)? };
    unsafe { row.set_len(state.output.offset_from(row.as_ptr()) as usize) };
    let parts = if *offset == 0 { vec![row] } else { vec![] };
    Ok(Rows::new(columns.clone(), *width, parts, vec![]))
}
