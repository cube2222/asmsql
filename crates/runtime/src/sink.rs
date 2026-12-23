//! What happens to the batches of a table.

use crate::{Result, kernels::compile};
use backend::Kernel;
use compiler::{ColumnBatch, DONE, Error, GroupState, Pipeline, PipelineFn, SUM_OVERFLOW};
use std::{ptr::null_mut, sync::OnceLock};

/// How many rows the generated code gets at once. A multiple of 64, so that batches start at whole
/// words of a bitmap.
pub const BATCH: usize = 2048;

/// A thread's end of a scan.
pub trait Sink {
    /// Takes the next rows. Columns without nulls have a null pointer as their bitmap.
    ///
    /// # Safety
    /// The columns must be readable as [`ColumnBatch`] says, for this many rows.
    unsafe fn batch(&mut self, columns: &mut [ColumnBatch], rows: usize) -> Result<()>;

    /// Called after the last batch of a morsel, which can have up to 2^31 rows.
    fn end_morsel(&mut self) {}
}

/// The code of a pipeline over batches. Each of its versions is only generated once it's needed.
pub struct BatchKernel<'a> {
    pipeline: &'a Pipeline,
    without_nulls: OnceLock<Kernel>,
    with_nulls: OnceLock<Kernel>,
}

/// The bitmap for columns without nulls in batches where others have some.
static ALL_VALID: [u8; BATCH / 8] = [0xff; BATCH / 8];

impl<'a> BatchKernel<'a> {
    pub fn new(pipeline: &'a Pipeline) -> Self {
        BatchKernel { pipeline, without_nulls: OnceLock::new(), with_nulls: OnceLock::new() }
    }

    /// # Safety
    /// See [`Sink::batch`]. The state has to be what the pipeline needs.
    pub unsafe fn run<S>(&self, columns: &mut [ColumnBatch], rows: usize, state: *mut S) -> u64 {
        debug_assert!(rows <= BATCH);
        let nulls = columns.iter().any(|c| !c.valid.is_null());
        if nulls {
            columns.iter_mut().filter(|c| c.valid.is_null()).for_each(|c| c.valid = ALL_VALID.as_ptr());
        }
        let kernel = if nulls { &self.with_nulls } else { &self.without_nulls };
        let kernel = kernel.get_or_init(|| compile(|| self.pipeline.generate(nulls)));
        unsafe { kernel.function::<PipelineFn>()(columns.as_ptr().cast(), rows, state.cast()) }
    }
}

/// The code of a pipeline over groups.
pub struct GroupKernel<'a> {
    pipeline: &'a Pipeline,
    kernel: OnceLock<Kernel>,
}

pub const NO_STATE: GroupState = GroupState {
    slots: null_mut(),
    slots_end: null_mut(),
    shift: 0,
    mask: 0,
    used: 0,
    partitions: null_mut(),
    partition_shift: 0,
    partition_mask: 0,
    partition: 0,
    hashes: null_mut(),
    rows: null_mut(),
    buffered: 0,
    output: null_mut(),
};

impl<'a> GroupKernel<'a> {
    pub fn new(pipeline: &'a Pipeline) -> Self {
        GroupKernel { pipeline, kernel: OnceLock::new() }
    }

    /// # Safety
    /// There must be this many groups or slots, and the state has to be what the pipeline needs.
    pub unsafe fn run(&self, groups: *const u8, count: usize, state: &mut GroupState) -> u64 {
        let kernel = self.kernel.get_or_init(|| compile(|| self.pipeline.generate(false)));
        unsafe { kernel.function::<PipelineFn>()(groups, count, (&raw mut *state).cast()) }
    }

    /// Replaces what's in `rows` with the rows of the result for these groups. `used` is how many of the
    /// slots aren't empty.
    ///
    /// # Safety
    /// See `run`. The pipeline must be one that makes rows of this width.
    pub unsafe fn output(&self, groups: *const u8, count: usize, used: usize, width: usize, rows: &mut Vec<i64>) -> Result<()> {
        rows.clear();
        rows.reserve(used * width);
        let start = rows.as_mut_ptr();
        let mut state = GroupState { output: start, ..NO_STATE };
        match unsafe { self.run(groups, count, &mut state) } {
            SUM_OVERFLOW => return Err(Error::SumOverflow.into()),
            status => assert_eq!(status, DONE),
        }
        unsafe { rows.set_len(state.output.offset_from(start) as usize) };
        Ok(())
    }
}
