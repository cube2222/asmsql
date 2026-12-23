//! The compiled code of a query, and the state of the threads that run it.

use backend::{Kernel, Pool};
use compiler::{ColumnBatch, Pipeline, PipelineFn, Plan};
use std::sync::OnceLock;

/// How many rows the generated code gets at once. A multiple of 8, so that batches start at whole
/// bytes of a bitmap.
pub const BATCH: usize = 2048;

pub struct Program {
    pub pipeline: Pipeline,
    without_nulls: Kernel,
    /// Only generated once a batch has nulls.
    with_nulls: OnceLock<Kernel>,
}

fn compile(pipeline: &Pipeline, nulls: bool) -> Kernel {
    Kernel::new(&pipeline.generate(nulls).allocate(Pool::ALL))
}

impl Program {
    pub fn new(plan: &Plan) -> Self {
        let pipeline = Pipeline::new(plan);
        let without_nulls = compile(&pipeline, false);
        Program { pipeline, without_nulls, with_nulls: OnceLock::new() }
    }

    /// The query's only row.
    pub fn finish(&self, totals: &[i128]) -> compiler::Result<Vec<Option<i64>>> {
        self.pipeline.outputs.iter().map(|output| output.value(totals)).collect()
    }
}

/// What a single thread has computed so far.
pub struct Worker<'a> {
    pub program: &'a Program,
    state: Vec<i64>,
    totals: Vec<i128>,
}

/// The bitmap for columns without nulls in batches where others have some.
static ALL_VALID: [u8; BATCH / 8] = [0xff; BATCH / 8];

impl<'a> Worker<'a> {
    pub fn new(program: &'a Program) -> Self {
        let slots = program.pipeline.slots;
        Worker { program, state: vec![0; slots], totals: vec![0; slots] }
    }

    /// Runs the pipeline over a batch. Columns without nulls have a null pointer as their bitmap.
    ///
    /// # Safety
    /// The columns must have at least `rows` rows, rounded up to a multiple of 8.
    pub unsafe fn run(&mut self, columns: &mut [ColumnBatch], rows: usize) {
        debug_assert!(rows <= BATCH);
        let nulls = columns.iter().any(|c| !c.valid.is_null());
        let kernel = if nulls {
            columns.iter_mut().filter(|c| c.valid.is_null()).for_each(|c| c.valid = ALL_VALID.as_ptr());
            self.program.with_nulls.get_or_init(|| compile(&self.program.pipeline, true))
        } else {
            &self.program.without_nulls
        };
        let status = unsafe { kernel.function::<PipelineFn>()(columns.as_ptr(), rows, self.state.as_mut_ptr()) };
        assert_eq!(status, 0);
    }

    /// Moves the state into the totals, which never overflow. Has to be called at least every
    /// 2^31 rows.
    pub fn end_morsel(&mut self) {
        for (total, slot) in self.totals.iter_mut().zip(&mut self.state) {
            *total += std::mem::take(slot) as i128;
        }
    }

    pub fn totals(mut self) -> Vec<i128> {
        self.end_morsel();
        self.totals
    }
}
