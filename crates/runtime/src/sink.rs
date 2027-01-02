//! What happens to the batches of a table.

use crate::{Result, batch::Columns, kernels::compile};
use backend::Kernel;
pub use extension::BATCH;
use compiler::{ColumnBatch, DIVISION_BY_ZERO, DONE, Error, GroupState, MOST_CODES, NOT_FULL, OUT_OF_RANGE, PLACES_IN_MORSEL, Pipeline, PipelineFn, ROWS_PER_STEP, SUM_OVERFLOW, error_at};
use std::{ptr::{null, null_mut}, sync::OnceLock};

/// A thread's end of a scan.
pub trait Sink {
    /// Called before the first morsel of a table, if there are several of them, with its number. Starts with the first one.
    fn start_table(&mut self, _number: usize) {}

    /// Called before the first batch of a morsel, with its number in the order of the table.
    fn start_morsel(&mut self, _number: usize) {}

    /// Called in place of a batch, if nobody needs so many rows of the morsel. They still count, in case somebody looks for the others again.
    fn skip_rows(&mut self, _rows: usize) {}

    /// Takes the next rows. Columns without nulls have a null pointer as their bitmap.
    ///
    /// # Safety
    /// The columns must be readable as [`ColumnBatch`] says, for this many rows.
    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()>;

    /// Whether it needs the rows before one that can't be read, because the error only matters if they aren't enough.
    fn ends_at_errors(&self) -> bool {
        false
    }

    /// Called instead of the next batch, if its first row can't be read. The morsel ends there, unless that's an error for
    /// the whole query.
    fn fail(&mut self, error: crate::Error) -> Result<()> {
        Err(error)
    }

    /// Called after the last batch of a morsel.
    fn end_morsel(&mut self) {}

    /// Called before the entries of all [dictionaries](Columns::dictionary) so far go away. Whoever passes on batches with these also has to pass this on.
    fn end_dictionaries(&mut self) -> Result<()> {
        Ok(())
    }
}

impl<S: Sink + ?Sized> Sink for &mut S {
    fn start_table(&mut self, number: usize) {
        (**self).start_table(number);
    }

    fn start_morsel(&mut self, number: usize) {
        (**self).start_morsel(number);
    }

    fn skip_rows(&mut self, rows: usize) {
        (**self).skip_rows(rows);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        unsafe { (**self).batch(columns, rows) }
    }

    fn ends_at_errors(&self) -> bool {
        (**self).ends_at_errors()
    }

    fn fail(&mut self, error: crate::Error) -> Result<()> {
        (**self).fail(error)
    }

    fn end_morsel(&mut self) {
        (**self).end_morsel();
    }

    fn end_dictionaries(&mut self) -> Result<()> {
        (**self).end_dictionaries()
    }
}

/// The code of a pipeline over batches. Each of its versions is only generated once it's needed.
pub struct BatchKernel<'a> {
    pipeline: &'a Pipeline,
    /// The columns that it needs.
    pub reads: Vec<usize>,
    /// By whether there are nulls, and whether few rows pass the filter.
    versions: [[OnceLock<Kernel>; 2]; 2],
}

/// The bitmap for columns without nulls in batches where others have some.
static ALL_VALID: [u8; BATCH / 8] = [0xff; BATCH / 8];

/// The numbers of all rows in a batch.
static ALL_ROWS: [u32; BATCH + ROWS_PER_STEP] = {
    let (mut rows, mut row) = ([0; _], 0);
    while row < BATCH {
        rows[row] = row as u32;
        row += 1;
    }
    rows
};

impl<'a> BatchKernel<'a> {
    pub fn new(pipeline: &'a Pipeline) -> Self {
        BatchKernel { pipeline, reads: pipeline.reads().into_iter().collect(), versions: Default::default() }
    }

    /// `few_pass` is a version for filters. Only looks at the columns that it needs.
    ///
    /// # Safety
    /// See [`Sink::batch`]. The state has to be what the pipeline needs.
    pub unsafe fn run<S>(&self, columns: &mut [ColumnBatch], rows: usize, few_pass: bool, state: *mut S) -> Result<()> {
        debug_assert!(rows <= BATCH);
        let nulls = self.reads.iter().any(|c| !columns[*c].valid.is_null());
        if nulls {
            self.reads.iter().for_each(|c| if columns[*c].valid.is_null() { columns[*c].valid = ALL_VALID.as_ptr() });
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
        DIVISION_BY_ZERO => Err(Error::DivisionByZero.into()),
        error => Err(unsafe { error_at(error) }.into()),
    }
}

/// The code of a pipeline over groups.
pub struct GroupKernel<'a> {
    pipeline: &'a Pipeline,
    kernel: OnceLock<Kernel>,
    /// See [`Self::run_copying`].
    copying: OnceLock<Kernel>,
}

pub const NO_STATE: GroupState = GroupState {
    slots: null_mut(),
    slots_end: null_mut(),
    shift: 0,
    mask: 0,
    used: 0,
    strides: [0; MOST_CODES - 1],
    partitions: null_mut(),
    partition_shift: 0,
    partition_mask: 0,
    full: NOT_FULL,
    start: 0,
    partition: 0,
    hashes: null_mut(),
    rows: null_mut(),
    buffered: 0,
    passed: 0,
    output: null_mut(),
    bound: null(),
    first: u64::MAX,
    text: [0; _],
    new_texts: null_mut(),
    new_text_count: 0,
    better_texts: null_mut(),
    better_text_count: 0,
    text_rooms: null_mut(),
    text_shift: 0,
    strings: null_mut(),
    valid: null_mut(),
    place: 0,
    left: ALL_ROWS.as_ptr(),
    pieces: null_mut(),
    pieces_end: null_mut(),
    far_pieces: null_mut(),
    piece_shift: PLACES_IN_MORSEL as u64,
    windows: null(),
};

impl<'a> GroupKernel<'a> {
    pub fn new(pipeline: &'a Pipeline) -> Self {
        GroupKernel { pipeline, kernel: OnceLock::new(), copying: OnceLock::new() }
    }

    /// # Safety
    /// There must be this many groups or slots, and the state has to be what the pipeline needs.
    pub unsafe fn run(&self, groups: *const u8, count: usize, state: &mut GroupState) -> Result<()> {
        let kernel = self.kernel.get_or_init(|| compile(|| self.pipeline.generate(false, false)));
        check(unsafe { kernel.function::<PipelineFn>()(groups, count, (&raw mut *state).cast()) })
    }

    /// The same if the strings of the groups are gone soon. Then the state says which ones have to be [copied](crate::text::GroupTexts::finish).
    ///
    /// # Safety
    /// As for [`Self::run`].
    pub unsafe fn run_copying(&self, groups: *const u8, count: usize, state: &mut GroupState) -> Result<()> {
        let kernel = self.copying.get_or_init(|| compile(|| self.pipeline.generate_copying()));
        check(unsafe { kernel.function::<PipelineFn>()(groups, count, (&raw mut *state).cast()) })
    }
}
