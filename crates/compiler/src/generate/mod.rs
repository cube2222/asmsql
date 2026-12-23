//! Generates the code of pipelines: `batch.rs` for loops that use SIMD, and `rows.rs` for those that
//! go row by row. `pack.rs` has the steps of both that are for sorting.

mod batch;
mod pack;
mod rows;

pub use batch::constants;

use crate::{Input, Pipeline, PipelineColumn};
use backend::{Builder, Function, P, Var, X};
use std::mem::offset_of;

pub const ROWS_PER_STEP: usize = 8;

/// One column of a batch.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ColumnBatch {
    /// A value for each row, with anything in place of nulls. They don't have to be aligned, and
    /// it must be possible to read up to the next multiple of [`ROWS_PER_STEP`].
    pub values: *const u8,
    /// A bit for each row, set if it isn't null. Only used by the code for batches with nulls. It must
    /// be possible to read up to the next multiple of 64 rows.
    pub valid: *const u8,
}

/// Memory that pipelines work with. Each one only uses some of it.
#[repr(C)]
#[derive(Debug)]
pub struct GroupState {
    /// A hash table: the start and end of its slots, which are zero if they're empty. The number of
    /// slots is a power of two. There must be more empty ones than the input has rows.
    pub slots: *mut u8,
    pub slots_end: *mut u8,
    /// A group goes to slot `hash >> shift & mask`, or the next one that's free.
    pub shift: u64,
    pub mask: u64,
    /// The number of slots that are taken.
    pub used: u64,
    /// For each partition, where its next group goes. All of them need room for the whole input.
    pub partitions: *mut *mut u8,
    /// A group goes to partition `hash >> partition_shift & partition_mask`.
    pub partition_shift: u64,
    pub partition_mask: u64,
    /// Which partition to merge. This is the whole `hash >> partition_shift`.
    pub partition: u64,
    /// Hashes and row numbers, passed from one loop to the next. They need room for 8 more than the batch
    /// has rows.
    pub hashes: *mut u32,
    pub rows: *mut u32,
    /// How many there are, so how many rows passed the filter.
    pub buffered: u64,
    /// Where the next row of the result goes, or the next one to sort. There must be room for the whole
    /// input.
    pub output: *mut i64,
    /// The largest row that's still good enough to be sorted. Has as many words as there are for keys.
    pub bound: *const u64,
}

/// Generated code for a pipeline. Takes its input, the number of rows or slots in there, and what it
/// changes. The input is one [`ColumnBatch`] per column, or a pointer to groups. What it changes is a
/// slice of sums (`i64`), or a [`GroupState`].
///
/// Returns [`DONE`] or [`SUM_OVERFLOW`].
pub type PipelineFn = unsafe extern "C" fn(input: *const u8, rows: usize, state: *mut u8) -> u64;

pub const DONE: u64 = 0;
pub const SUM_OVERFLOW: u64 = 1;

/// The function's parameters.
#[derive(Clone, Copy)]
struct Parameters {
    input: Var<P>,
    rows: Var<X>,
    state: Var<P>,
}

impl Pipeline {
    /// `nulls` says whether batches may contain nulls. Without them, the code is faster.
    pub fn generate(&self, nulls: bool) -> Function {
        let mut f = Builder::new();
        let parameters = Parameters { input: f.parameter(), rows: f.parameter(), state: f.parameter() };
        let overflow = f.label();
        for l in &self.loops {
            match l.input {
                Input::Batch => batch::generate(&mut f, self, &l.steps, nulls, parameters),
                _ => rows::generate(&mut f, self, l, nulls, parameters, overflow),
            }
        }
        let done = f.mov_x_imm(DONE as usize);
        f.ret(done);
        f.place(overflow);
        let failed = f.mov_x_imm(SUM_OVERFLOW as usize);
        f.ret(failed);
        f.finish()
    }
}

/// Loads the pointers to a column's values and, if there can be nulls, to its bitmap.
fn column_pointers(f: &mut Builder, columns: Var<P>, number: usize, column: &PipelineColumn, nulls: bool) -> (Var<P>, Option<Var<P>>) {
    let mut pointer = |field| {
        let pointer = f.ldr_p(columns, number * size_of::<ColumnBatch>() + field);
        f.variable(pointer)
    };
    let values = pointer(offset_of!(ColumnBatch, values));
    (values, (nulls && column.nullable).then(|| pointer(offset_of!(ColumnBatch, valid))))
}
