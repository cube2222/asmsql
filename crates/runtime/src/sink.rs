//! What happens to the batches of a table.

use crate::{Result, kernels::compile};
use backend::Kernel;
use compiler::{ColumnBatch, Pipeline, PipelineFn};
use std::sync::OnceLock;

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
