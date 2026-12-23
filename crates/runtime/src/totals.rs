//! Queries without groups.

use crate::{
    Result,
    result::Rows,
    sink::{BatchKernel, Sink},
};
use compiler::{Cell, ColumnBatch, DONE, Totals};

/// What a single thread has added up so far.
pub struct Worker<'a> {
    kernel: &'a BatchKernel<'a>,
    state: Vec<i64>,
    /// The same for all morsels that ended. They never overflow.
    totals: Vec<i128>,
}

impl<'a> Worker<'a> {
    pub fn new(totals: &Totals, kernel: &'a BatchKernel<'a>) -> Self {
        Worker { kernel, state: vec![0; totals.slots], totals: vec![0; totals.slots] }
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

/// The query's only row.
pub fn finish(query: &Totals, workers: Vec<Worker>) -> Result<Rows> {
    let mut totals = vec![0; query.slots];
    for worker in workers {
        totals.iter_mut().zip(worker.totals).for_each(|(total, part)| *total += part);
    }
    let (mut cells, mut row) = (vec![], vec![]);
    for output in &query.outputs {
        let value = output.value(&totals)?;
        cells.push(Cell { value: row.len(), present: Some(row.len() + 1) });
        row.extend([value.unwrap_or(0), value.is_some() as i64]);
    }
    Ok(Rows::new(cells, row.len(), vec![row]))
}
