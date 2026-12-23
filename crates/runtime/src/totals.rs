//! Queries without groups.

use crate::{
    Result,
    result::Rows,
    sink::{BatchKernel, GroupKernel, NO_STATE, Sink, check},
};
use compiler::{ColumnBatch, DONE, GroupState, Output, Totals};

/// What a single thread has added up so far.
pub struct Worker<'a> {
    kernel: &'a BatchKernel<'a>,
    state: Vec<i64>,
    /// The same for all morsels that ended. They never overflow.
    totals: Vec<i128>,
}

impl<'a> Worker<'a> {
    pub fn new(query: &Totals, kernel: &'a BatchKernel<'a>) -> Self {
        let fields = query.output.pipeline.layout.fields.len();
        Worker { kernel, state: vec![0; fields], totals: vec![0; fields] }
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut [ColumnBatch], rows: usize) -> Result<()> {
        let status = unsafe { self.kernel.run(columns, rows, self.state.as_mut_ptr()) };
        assert_eq!(status, DONE);
        Ok(())
    }

    fn end_morsel(&mut self) {
        for (total, slot) in self.totals.iter_mut().zip(&mut self.state) {
            *total += std::mem::take(slot) as i128;
        }
    }
}

/// The query's only row, or none if a filter or `OFFSET` removes it.
pub fn finish(query: &Totals, workers: Vec<Worker>) -> Result<Rows> {
    let layout = &query.output.pipeline.layout;
    let mut totals = vec![0; layout.fields.len()];
    for worker in workers {
        totals.iter_mut().zip(worker.totals).for_each(|(total, part)| *total += part);
    }
    for &[low, high] in &query.halves {
        let sum = totals[low] + (totals[high] << 32);
        (totals[low], totals[high]) = (sum & u32::MAX as i128, sum >> 32);
    }
    // Something that says that the group exists.
    totals[layout.marker] = 1;
    let group: Vec<i64> = totals.into_iter().map(|total| total.try_into().expect("even the largest sum has a small high half")).collect();
    let Output { pipeline, columns, width, offset, .. } = &query.output;
    let mut row = Vec::with_capacity(*width);
    let mut state = GroupState { output: row.as_mut_ptr(), ..NO_STATE };
    check(unsafe { GroupKernel::new(pipeline).run(group.as_ptr().cast(), 1, &mut state) })?;
    unsafe { row.set_len(state.output.offset_from(row.as_ptr()) as usize) };
    let parts = if *offset == 0 { vec![row] } else { vec![] };
    Ok(Rows::new(columns.clone(), *width, parts))
}
