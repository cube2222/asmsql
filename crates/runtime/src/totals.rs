//! Queries without groups.

use crate::{
    Result,
    result::Rows,
    sink::{BatchKernel, GroupKernel, NO_STATE, Sink, few_pass},
};
use compiler::{ColumnBatch, GroupState, Merge, Output, Totals};

/// What a single thread has calculated so far.
pub struct Worker<'a> {
    query: &'a Totals,
    kernels: &'a [BatchKernel<'a>],
    few_pass: bool,
    state: Vec<i64>,
    /// The same for all morsels that ended. They never overflow.
    totals: Vec<i128>,
}

impl<'a> Worker<'a> {
    pub fn new(query: &'a Totals, kernels: &'a [BatchKernel<'a>]) -> Self {
        let fields = query.output.pipeline.layout.fields.len();
        Worker { query, kernels, few_pass: false, state: vec![0; fields], totals: vec![0; fields] }
    }

    /// How many rows of the morsel have passed the filter so far.
    fn passed(&self) -> Option<usize> {
        self.query.passed.map(|field| self.state[field] as usize)
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut [ColumnBatch], rows: usize) -> Result<()> {
        let before = self.passed();
        for kernel in self.kernels {
            unsafe { kernel.run(columns, rows, self.few_pass, self.state.as_mut_ptr())? };
        }
        self.few_pass = self.passed().zip(before).is_some_and(|(after, before)| few_pass(after - before, rows));
        Ok(())
    }

    fn end_morsel(&mut self) {
        let fields = &self.query.output.pipeline.layout.fields;
        for ((total, slot), field) in self.totals.iter_mut().zip(&mut self.state).zip(fields) {
            let part = std::mem::take(slot);
            merge(total, if field.merge == Merge::Max { part as u64 as i128 } else { part as i128 }, field.merge);
        }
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
    let layout = &query.output.pipeline.layout;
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
    let group = totals.into_iter().zip(&layout.fields).map(|(total, field)| match field.merge {
        Merge::Max => total as u64 as i64,
        _ => total.try_into().expect("even the largest sum has a small high half"),
    });
    let group: Vec<i64> = group.collect();
    let Output { pipeline, columns, width, offset, .. } = &query.output;
    let mut row = Vec::with_capacity(*width);
    let mut state = GroupState { output: row.as_mut_ptr(), ..NO_STATE };
    unsafe { GroupKernel::new(pipeline).run(group.as_ptr().cast(), 1, &mut state)? };
    unsafe { row.set_len(state.output.offset_from(row.as_ptr()) as usize) };
    let parts = if *offset == 0 { vec![row] } else { vec![] };
    Ok(Rows::new(columns.clone(), *width, parts))
}
