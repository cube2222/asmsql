//! Generates the code of pipelines: `batch.rs` for loops that use SIMD, and `rows.rs` for those that
//! go row by row. `pack.rs` has the steps of both that are for sorting, `floats.rs` those for floats, `texts.rs` those for
//! texts in groups, `division.rs` divides whole numbers, `number_set.rs` looks them up in a list, `calendar.rs` has functions of dates, and `concat.rs` puts text together.

mod batch;
pub mod calendar;
mod concat;
pub mod division;
mod floats;
mod lanes;
mod number_set;
mod number_table;
mod offsets;
mod pack;
mod rows;
mod texts;

pub use batch::active_lanes;
pub use number_set::NumberSet;
pub use number_table::NumberTable;
pub use kernels::generate::zones::OffsetTable;
pub use pack::float_order;
pub use rows::{Scalar, changes_of_products};
pub use concat::{CONCAT_SLACK, TextWriter};
pub use texts::{branch_if_any, branch_if_different, first_bytes};

use crate::{Bytes, ColumnBatch, Comparison, Input, MOST_CODES, Pipeline, PipelineColumn, ROWS_PER_STEP, Step, TEXT_SLACK, WindowState, math, pieces::Piece};
use backend::{Builder, Cond, Function, Label, P, Val, Var, X};
use std::{mem::offset_of, ops::Range};

/// The memory that generated code reads apart from what it gets as arguments.
pub fn constants() -> Vec<Range<usize>> {
    [vec![batch::constants()], math::memory().to_vec(), concat::memory()].concat()
}

/// Memory that pipelines work with. Each one only uses some of it.
#[repr(C)]
#[derive(Debug)]
pub struct GroupState {
    /// A hash table: the start and end of its slots, which are zero if they're empty. The number of
    /// slots is a power of two. There must be more empty ones than the input has rows. After [`Input::Queue`], the first row that wasn't read.
    pub slots: *mut u8,
    pub slots_end: *mut u8,
    /// A group goes to slot `hash >> shift & mask`, or the next one that's free.
    pub shift: u64,
    pub mask: u64,
    /// The number of slots that are taken.
    pub used: u64,
    /// For [`Step::GroupAt`](crate::Step::GroupAt): how many bytes one more in each number after the first one is.
    pub strides: [u64; MOST_CODES - 1],
    /// Where the groups of each partition go.
    pub partitions: *mut PartitionRoom,
    /// A group goes to partition `hash >> partition_shift & partition_mask`.
    pub partition_shift: u64,
    pub partition_mask: u64,
    /// If there's no more room in a partition, that's its number, and otherwise [`NOT_FULL`]. `start` is how many rows are done then. Once there's room, the same call goes on from
    /// there.
    pub full: u64,
    pub start: u64,
    /// Which partition to merge. This is the whole `hash >> partition_shift`.
    pub partition: u64,
    /// Hashes and row numbers, passed from one loop to the next. They need room for 8 more than the batch
    /// has rows.
    pub hashes: *mut u32,
    pub rows: *mut u32,
    /// How many there are.
    pub buffered: u64,
    /// How many rows passed the filter. If there is none, how many were good enough to be sorted.
    pub passed: u64,
    /// Where the next row of the result goes, or the next one to sort. There must be room for the whole
    /// input. For [`Input::Queue`], also after an error.
    pub output: *mut i64,
    /// The largest row that's still good enough to be sorted. Has as many words as there are for keys. If some of these
    /// are text, their strings come after that, with two words each, and all of it is the smallest row that isn't good
    /// enough anymore. [`Bytes::UNKNOWN`](crate::Bytes::UNKNOWN) means that rows are good enough if everything before it is the same.
    pub bound: *const u64,
    /// For [`Step::KeepFirst`](crate::Step::KeepFirst): the largest word of a group that has all of its rows.
    pub first: u64,
    /// Room for the two numbers of a string that a function looks at, and for what it reads after them.
    pub text: [u64; 2 + TEXT_SLACK / 8],
    /// Texts in groups that have an address, but aren't copied yet. There must be room for all texts that the input
    /// could add. In the end, these are the ones for which there was no room.
    pub new_texts: *mut NewText,
    pub new_text_count: u64,
    /// The same for the first two of the fields of a [`Merge::Text`](crate::Merge::Text) that have changed. Nothing copies
    /// these, and some can be there several times.
    pub better_texts: *mut *mut Bytes,
    pub better_text_count: u64,
    /// Where copies go. The texts of a group use number `hash >> text_shift`.
    pub text_rooms: *mut TextRoom,
    pub text_shift: u64,
    /// For [`Step::Concat`](crate::Step::Concat): where new strings go, with room for all of them and for [`CONCAT_SLACK`] bytes more.
    /// The output gets a [`Bytes`] for each row, and `valid` a bit that says whether it isn't null. If none of them can be, nothing is
    /// written there. The same goes for [`Step::Valid`](crate::Step::Valid).
    pub strings: *mut u8,
    pub valid: *mut u64,
    /// For [`Step::Place`](crate::Step::Place): the number of the first row. Later rows of the table always have larger ones.
    pub place: u64,
    /// The numbers of the rows in their batch, if a pipeline only gets those that are [left](crate::OverTable::left). It can also be all of them.
    pub left: *const u32,
    /// Where the next [`Piece`](crate::pieces::Piece) goes. There must be [enough](crate::pieces::least_room) for one with each row or group after the end, and before that,
    /// they can have more room than they need. Then the list of those whose text has to be copied, starting with null.
    pub pieces: *mut u8,
    pub pieces_end: *mut u8,
    pub far_pieces: *mut Piece,
    /// Two rows can be in the same piece if their places are the same after shifting them by this: `PLACES_IN_MORSEL`, or 63 if everything that's added comes
    /// after what's there already.
    pub piece_shift: u64,
    /// For [`Input::Numbered`].
    pub windows: *const WindowState,
}

/// Memory for the groups of a partition: where the next one goes, and the end, which has to come right after one.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PartitionRoom {
    pub next: *mut u8,
    pub end: *mut u8,
}

/// See [`GroupState::full`].
pub const NOT_FULL: u64 = u64::MAX;

/// A text that has to be copied.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct NewText {
    pub text: *mut Bytes,
    pub room: *mut TextRoom,
}

/// Memory for copies of texts.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TextRoom {
    /// Where the next one goes, and where the last one has to end. After that, there must be room for 64 more bytes.
    pub next: *mut u8,
    pub end: *mut u8,
}

/// Generated code for a pipeline. Takes its input, the number of rows or slots in there, and what it
/// changes. The input is one [`ColumnBatch`] per column, or a pointer to groups. What it changes is a
/// slice of sums (`i64`), or a [`GroupState`].
///
/// Returns [`DONE`], or what went wrong. In that case, the state isn't of use anymore. Everything that isn't one of the numbers below is
/// the address of an error for a text that can't be converted, see [`error_at`](crate::error_at).
pub type PipelineFn = unsafe extern "C" fn(input: *const u8, rows: usize, state: *mut u8) -> u64;

pub const DONE: u64 = 0;
/// A sum doesn't fit in 64 bits.
pub const SUM_OVERFLOW: u64 = 1;
/// A calculation or a cast has a result that its type can't have.
pub const OUT_OF_RANGE: u64 = 2;
/// A whole number or a decimal is divided by 0.
pub const DIVISION_BY_ZERO: u64 = 3;

/// Where to go if something fails.
#[derive(Clone, Copy)]
struct Failures {
    sum: Label,
    range: Label,
    zero: Label,
    /// Where to go with the address of an error, if a text can't be converted.
    text: Option<(Label, Var<X>)>,
}

/// The function's parameters.
#[derive(Clone, Copy)]
struct Parameters {
    input: Var<P>,
    rows: Var<X>,
    state: Var<P>,
}

impl Pipeline {
    /// `nulls` says whether batches may contain nulls. Without them, the code is faster.
    ///
    /// `few_pass` is only about speed. If hardly any row passes the filter, it's faster to look whether that
    /// happened before going on with the other columns. Otherwise, the CPU would often guess wrong.
    pub fn generate(&self, nulls: bool, few_pass: bool) -> Function {
        self.generate_with(nulls, few_pass, false)
    }

    /// The same for a pipeline that makes groups of other groups, if the strings of these are gone soon. As for a batch of a table, it writes down where new strings are, so that they can be copied.
    /// Otherwise, the new groups have the same strings.
    pub fn generate_copying(&self) -> Function {
        self.generate_with(false, false, true)
    }

    fn generate_with(&self, nulls: bool, few_pass: bool, copies: bool) -> Function {
        let mut f = Builder::new();
        let parameters = Parameters { input: f.parameter(), rows: f.parameter(), state: f.parameter() };
        let parses = self.loops.iter().flat_map(|l| &l.steps).any(|step| matches!(step, Step::Parsed { .. }));
        let text = parses.then(|| {
            let none = f.mov_x_imm(0);
            (f.label(), f.variable(none))
        });
        let failures = Failures { sum: f.label(), range: f.label(), zero: f.label(), text };
        // If there was no room in a partition, everything before the loop that fills them is done already.
        let filling = self.loops.iter().position(|l| l.fills_partitions());
        let goes_on = filling.filter(|number| *number > 0).map(|_| {
            let (label, start) = (f.label(), f.ldr_x(parameters.state, offset_of!(GroupState, start)));
            f.branch_not_zero(start, label);
            label
        });
        for (number, l) in self.loops.iter().enumerate() {
            if let Some(label) = goes_on.filter(|_| filling == Some(number)) {
                f.place(label);
            }
            match l.input {
                Input::Batch => batch::generate(&mut f, self, l, nulls, few_pass, parameters, failures),
                Input::NewTexts => texts::copy_all(&mut f, parameters.state),
                _ => rows::generate(&mut f, self, l, (nulls, copies), parameters, failures),
            }
        }
        let done = f.mov_x_imm(DONE as usize);
        f.ret(done);
        for (label, status) in [(failures.sum, SUM_OVERFLOW), (failures.range, OUT_OF_RANGE), (failures.zero, DIVISION_BY_ZERO)] {
            f.place(label);
            let failed = f.mov_x_imm(status as usize);
            f.ret(failed);
        }
        if let Some((label, error)) = failures.text {
            f.place(label);
            let error = f.get(error);
            f.ret(error);
        }
        f.finish()
    }
}

/// A pointer and an offset that a load or store of 64 bits can have.
fn address(f: &mut Builder, base: Var<P>, offset: usize) -> (Val<P>, usize) {
    const REACH: usize = 4096 * 8;
    if offset < REACH {
        return (base.fixed(), offset);
    }
    let far = f.constant::<X>((offset - offset % REACH) as u64);
    (f.add_p(base, far), offset % REACH)
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let next = f.add_bytes(pointer, by);
    f.set(pointer, next);
}

/// Loads the pointers to a column's values and, if there can be nulls, to its bitmap.
fn column_pointers(f: &mut Builder, columns: Var<P>, number: usize, column: &PipelineColumn, nulls: bool) -> (Var<P>, Option<Var<P>>) {
    let mut pointer = |field| {
        let (at, offset) = address(f, columns, number * size_of::<ColumnBatch>() + field);
        let pointer = f.ldr_p(at, offset);
        f.variable(pointer)
    };
    let values = pointer(offset_of!(ColumnBatch, values));
    (values, (nulls && column.nullable).then(|| pointer(offset_of!(ColumnBatch, valid))))
}

/// The same comparison for numbers with a sign.
pub fn condition(op: Comparison) -> Cond {
    match op {
        Comparison::Eq => Cond::Eq,
        Comparison::Ne => Cond::Ne,
        Comparison::Lt => Cond::Lt,
        Comparison::Le => Cond::Le,
        Comparison::Gt => Cond::Gt,
        Comparison::Ge => Cond::Ge,
    }
}
