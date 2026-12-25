//! Kernels for the frames of window functions, where neither end ever moves backwards from one row to the next.
//!
//! [`slide`] merges the records of each frame. Nothing can be taken away again from most of them, such as the smallest value, or a sum of floats
//! without errors that add up. So frames are split at a row, the pivot. What comes before it was added up going backwards, from the pivot to every
//! row, and what comes after it grows with the frame:
//!
//! ```text
//! rows        1   2   3   4   5   6   7
//! before      ←───────────|
//! after                   |───→
//! frame           ├───────────┤                  before[2] + after
//! ```
//!
//! Once a frame starts at the pivot or after it, its end becomes the next one. So each record is merged about twice, no matter how large frames
//! are, and whether all of them have the same size.
//!
//! [`search`] finds the ends of frames that depend on the values of the key.

use crate::{Merge, windows::{Sum, load_p, load_x}};
use backend::{Builder, Cond, Function, P, Var, X};
use std::mem::offset_of;

/// What [`slide`] works with.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct SlideState {
    /// The record of the row with the number 0. Frames have such numbers.
    pub records: *const i64,
    /// Where the merged records go, one for each frame.
    pub output: *mut i64,
    /// Room for records: for one more than there are rows from the start of the first frame to `middle[0]`, and also than from `middle[1]` to the
    /// end of the last frame.
    pub before: *mut i64,
    /// Rows that belong to all frames, and what their records add up to. The second one is the first pivot, and if it's known what's in the middle,
    /// large frames that share it don't have to start with all of their rows.
    pub middle: [u64; 2],
    pub sums: *const i64,
}

/// Takes the frames, which are pairs of the number of the first row and the one after the last, how many there are, and everything else.
pub type SlideFn = unsafe extern "C" fn(frames: *const [u64; 2], count: usize, state: *const SlideState) -> u64;

/// Merges the records of each frame. All fields have 64 bits, and all of them are 0 if there are no rows.
pub fn slide(fields: &[Merge]) -> Function {
    let mut f = Builder::new();
    let (frame, left, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let done = f.label();
    f.branch_zero(left, done);
    let [records, output, room, sums] =
        [offset_of!(SlideState, records), offset_of!(SlideState, output), offset_of!(SlideState, before), offset_of!(SlideState, sums)].map(|offset| load_p(&mut f, state, offset));
    let [from, pivot] = [0, 8].map(|half| load_x(&mut f, state, offset_of!(SlideState, middle) + half));
    let size = fields.len() * 8;
    // The others belong to the one before them.
    let fields: Vec<(usize, Merge)> = fields.iter().copied().enumerate().filter(|(_, merge)| !matches!(merge, Merge::Rest | Merge::OfSpread)).collect();
    let before: Vec<Sum> = fields.iter().map(|(field, merge)| Sum::load(&mut f, *merge, sums, *field)).collect();
    let after: Vec<Sum> = fields.iter().map(|(_, merge)| Sum::empty(&mut f, *merge)).collect();
    let [start, end] = [0, 8].map(|half| load_x(&mut f, frame, half));
    let at = |f: &mut Builder, first: Var<P>, row: Var<X>| {
        let size = f.constant::<X>(size as u64);
        let record = f.madd_p(first, row, size);
        f.variable(record)
    };
    let next = f.get(pivot);
    let next = f.variable(next);
    // Where the sum from the row with the number 0 would be.
    let first = f.uninitialized::<P>();

    // ---- Backwards from the pivot ----
    let again = f.place_here();
    let bytes = f.constant::<X>(size as u64);
    let skipped = f.mul_x(start, bytes);
    let place = f.sub_p(room, skipped);
    f.set(first, place);
    let to = at(&mut f, first, from);
    let record = at(&mut f, records, from);
    let (store, is_ready) = (f.place_here(), f.label());
    for ((field, _), sum) in fields.iter().zip(&before) {
        sum.store(&mut f, to, *field);
    }
    f.branch_x(from, Cond::BelowEq, start, is_ready);
    for (pointer, by) in [(to, size), (record, size)] {
        let earlier = f.sub_p_imm(pointer, by);
        f.set(pointer, earlier);
    }
    let earlier = f.sub_x_imm(from, 1);
    f.set(from, earlier);
    for ((field, _), sum) in fields.iter().zip(&before) {
        sum.add(&mut f, record, *field);
    }
    f.jump(store);
    f.place(is_ready);
    let new = at(&mut f, records, next);

    // ---- Each frame ----
    let row = f.place_here();
    let (grow, has_all) = (f.place_here(), f.label());
    f.branch_x(next, Cond::AboveEq, end, has_all);
    for ((field, _), sum) in fields.iter().zip(&after) {
        sum.add(&mut f, new, *field);
    }
    let more = f.add_x_imm(next, 1);
    f.set(next, more);
    let more = f.add_bytes(new, size);
    f.set(new, more);
    f.jump(grow);
    f.place(has_all);
    let suffix = at(&mut f, first, start);
    for ((field, _), sum) in fields.iter().zip(&after) {
        let both = sum.copy(&mut f);
        both.add(&mut f, suffix, *field);
        both.store(&mut f, output, *field);
    }
    for (pointer, by) in [(output, size), (frame, 16)] {
        let after = f.add_bytes(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_zero(left, done);
    for (variable, half) in [(start, 0), (end, 8)] {
        let number = f.ldr_x(frame, half);
        f.set(variable, number);
    }
    f.branch_x(start, Cond::Below, pivot, row);

    // ---- The next pivot ----
    let larger = f.select_x(start, Cond::Above, end, start.fixed(), end.fixed());
    for variable in [pivot, from, next] {
        f.set(variable, larger);
    }
    before.iter().chain(&after).for_each(|sum| sum.clear(&mut f));
    f.jump(again);

    f.place(done);
    let ok = f.constant(0);
    f.ret(ok);
    f.finish()
}

/// What [`search`] works with.
#[repr(C)]
#[derive(Clone, Debug)]
pub struct SearchState {
    /// The row with the number 0, see [`SEARCHED`].
    pub rows: *const i64,
    /// Where the numbers go that were found, as many for each row as there are ends.
    pub output: *mut u64,
    /// For each end, a number that isn't after the one of the first row.
    pub ends: *const u64,
}

/// Takes the first row, how many there are, and everything else.
pub type SearchFn = unsafe extern "C" fn(rows: *const i64, count: usize, state: *const SearchState) -> u64;

/// How many numbers a row has before the limits of its frame: the key, and the numbers of the first and the last row among which to search. That's
/// one more than the number of the last one.
pub const SEARCHED: usize = 3;

/// Finds the first row whose key isn't before a limit, for each of the limits that a row has. `is_after` says for each of them whether rows with the
/// limit itself count as before it. The keys grow within the rows to search.
pub fn search(is_after: &[bool]) -> Function {
    let mut f = Builder::new();
    let (row, left, state) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let done = f.label();
    f.branch_zero(left, done);
    let rows = load_p(&mut f, state, offset_of!(SearchState, rows));
    let output = load_p(&mut f, state, offset_of!(SearchState, output));
    let ends = f.ldr_p(state, offset_of!(SearchState, ends));
    let ends = f.variable(ends);
    let ends: Vec<Var<X>> = (0..is_after.len()).map(|number| load_x(&mut f, ends, number * 8)).collect();
    let size = (SEARCHED + is_after.len()) * 8;

    let start = f.place_here();
    let [first, last] = [1, 2].map(|word| load_x(&mut f, row, word * 8));
    for (number, (end, is_after)) in ends.iter().zip(is_after).enumerate() {
        let limit = load_x(&mut f, row, (SEARCHED + number) * 8);
        let later = f.select_x(*end, Cond::Below, first, first.fixed(), end.fixed());
        f.set(*end, later);
        let bytes = f.constant::<X>(size as u64);
        let at = f.madd_p(rows, *end, bytes);
        let at = f.variable(at);
        let (next, found) = (f.place_here(), f.label());
        f.branch_x(*end, Cond::AboveEq, last, found);
        let key = f.ldr_x(at, 0);
        f.branch_x(key, if *is_after { Cond::Gt } else { Cond::Ge }, limit, found);
        let more = f.add_x_imm(*end, 1);
        f.set(*end, more);
        let more = f.add_bytes(at, size);
        f.set(at, more);
        f.jump(next);
        f.place(found);
        f.str_x(end.fixed(), output, number * 8);
    }
    for (pointer, by) in [(row, size), (output, is_after.len() * 8)] {
        let after = f.add_bytes(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, start);
    f.place(done);
    let ok = f.constant(0);
    f.ret(ok);
    f.finish()
}
