//! What happens to the batches of a table.

use crate::{Result, kernels::compile};
use backend::Kernel;
use compiler::{ColumnBatch, DONE, Error, GroupState, OUT_OF_RANGE, Pipeline, PipelineFn, SUM_OVERFLOW};
use std::{ptr::{null, null_mut}, sync::OnceLock};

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
    /// By whether there are nulls, and whether few rows pass the filter.
    versions: [[OnceLock<Kernel>; 2]; 2],
}

/// Whether so few rows of a batch passed the filter that the version for that is better for the next one. Up
/// to about 1%, it's faster, but if 10% pass, it's slower.
pub fn few_pass(passed: usize, rows: usize) -> bool {
    passed * 64 < rows
}

/// The bitmap for columns without nulls in batches where others have some.
static ALL_VALID: [u8; BATCH / 8] = [0xff; BATCH / 8];

impl<'a> BatchKernel<'a> {
    pub fn new(pipeline: &'a Pipeline) -> Self {
        BatchKernel { pipeline, versions: Default::default() }
    }

    /// # Safety
    /// See [`Sink::batch`]. The state has to be what the pipeline needs.
    pub unsafe fn run<S>(&self, columns: &mut [ColumnBatch], rows: usize, few_pass: bool, state: *mut S) -> Result<()> {
        debug_assert!(rows <= BATCH);
        let nulls = columns.iter().any(|c| !c.valid.is_null());
        if nulls {
            columns.iter_mut().filter(|c| c.valid.is_null()).for_each(|c| c.valid = ALL_VALID.as_ptr());
        }
        let kernel = &self.versions[nulls as usize][few_pass as usize];
        let kernel = kernel.get_or_init(|| compile(|| self.pipeline.generate(nulls, few_pass)));
        check(unsafe { kernel.function::<PipelineFn>()(columns.as_ptr().cast(), rows, state.cast()) })
    }
}

/// What the status of a pipeline means.
fn check(status: u64) -> Result<()> {
    match status {
        DONE => Ok(()),
        SUM_OVERFLOW => Err(Error::SumOverflow.into()),
        OUT_OF_RANGE => Err(Error::OutOfRange.into()),
        _ => unreachable!("there are no other statuses"),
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
    passed: 0,
    output: null_mut(),
    bound: null(),
};

impl<'a> GroupKernel<'a> {
    pub fn new(pipeline: &'a Pipeline) -> Self {
        GroupKernel { pipeline, kernel: OnceLock::new() }
    }

    /// # Safety
    /// There must be this many groups or slots, and the state has to be what the pipeline needs.
    pub unsafe fn run(&self, groups: *const u8, count: usize, state: &mut GroupState) -> Result<()> {
        let kernel = self.kernel.get_or_init(|| compile(|| self.pipeline.generate(false, false)));
        check(unsafe { kernel.function::<PipelineFn>()(groups, count, (&raw mut *state).cast()) })
    }
}
