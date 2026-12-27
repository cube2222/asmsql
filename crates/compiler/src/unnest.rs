//! Kernels that turn the lists of some rows into rows of their own:
//!
//! ```text
//! row 0: [7, 8]   row 1: []   row 2: [9, NULL]    →    rows 0 0 2 2, values 7 8 9 NULL
//! ```
//!
//! They stop when there are as many as wanted, and go on from there the next time. So a list can have any number of values.

use crate::{
    ColumnType, Text, TextVars, Type,
    lists::{ListVars, add_entries, bit, entry_width},
    text::text_at,
};
use backend::{B16, Builder, Cond, Function, P, Val, Var, X};
use std::{mem::offset_of, ops::Range};

/// Up to this many bytes are written after the last value, and the same number of rows and of [`UnnestState::present`].
pub const UNNEST_SLACK: usize = 64;

/// Where the kernels are, and what they write.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct UnnestState {
    /// A list for each row, and how many rows there are. It must be possible to read [`TEXT_SLACK`](crate::TEXT_SLACK) bytes after the last one.
    pub lists: *const Text,
    pub rows: usize,
    /// How often each row comes. If that's more than its list has, the others are null. Only if the kernel is `padded`.
    pub counts: *const u32,
    /// The next row, and how many of its values were there already.
    pub row: usize,
    pub done: usize,
    /// How many values there's room for.
    pub most: usize,
    /// The row of each value, the values, and a byte for each of them that's 1, or 0 if it's null.
    pub parents: *mut u32,
    pub values: *mut u8,
    pub present: *mut u8,
    /// Isn't 0 if any of them may be null.
    pub has_nulls: u64,
}

/// Returns how many values it wrote. If there's room for more, these were the last ones.
pub type UnnestFn = unsafe extern "C" fn(*mut UnnestState) -> usize;

/// The memory that the kernels read apart from that.
pub fn memory() -> Range<usize> {
    crate::text::constants()
}

/// The kernel for lists with values of this type.
pub fn unnest(of: Type, padded: bool) -> Function {
    let (width, is_text) = (entry_width(of), of.stored() == ColumnType::Text);
    let mut builder = Builder::new();
    let f = &mut builder;
    let state = f.parameter::<P>();
    let load_p = |f: &mut Builder, offset: usize| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    };
    let load_x = |f: &mut Builder, offset: usize| {
        let number = f.ldr_x(state, offset);
        f.variable(number)
    };
    let (lists, counts) = (load_p(f, offset_of!(UnnestState, lists)), load_p(f, offset_of!(UnnestState, counts)));
    let (parents, values, present) = (load_p(f, offset_of!(UnnestState, parents)), load_p(f, offset_of!(UnnestState, values)), load_p(f, offset_of!(UnnestState, present)));
    let (rows, row, done, room) = (load_x(f, offset_of!(UnnestState, rows)), load_x(f, offset_of!(UnnestState, row)), load_x(f, offset_of!(UnnestState, done)), load_x(f, offset_of!(UnnestState, most)));
    let zero = f.mov_x_imm(0);
    let any = f.variable(zero);
    let ones = f.constant::<B16>([1; 16]);
    let ones = f.variable(ones);
    let (end, start) = (f.label(), f.place_here());
    f.branch_x(row, Cond::AboveEq, rows, end);

    let place = f.add_p_scaled(lists, row, 4);
    let (first, rest) = f.ldp_x(place, 0);
    let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) };
    let list = ListVars::new(f, text);
    let flags = f.orr_x(any, list.has_nulls);
    f.set(any, flags);
    let total = if padded { let count = f.ldr_w_at(counts, row); f.variable(count) } else { list.count };
    // How many values come from here now, and how many of these the list has.
    let zero = f.constant::<X>(0);
    let left = f.sub_x(total, done);
    let count = f.select_x(left, Cond::Below, room, left, room.fixed());
    let own = f.sub_or_zero_x(list.count, done);
    let own = f.select_x(own, Cond::Below, count, own, count);
    let (count, own) = (f.variable(count), f.variable(own));
    if padded {
        let is_missing = f.compare_x(own, Cond::Ne, count);
        let flags = f.orr_x(any, is_missing);
        f.set(any, flags);
    }

    let number = f.dup_4s(row);
    let number = f.variable(number);
    fill(f, parents, number.fixed().cast(), count, 4);
    let entries = list.entries(f);
    // Not after the end, where only the missing ones are left. A few bytes are read there in any case.
    let first = f.select_x(done, Cond::Below, list.count, done, list.count);
    let entry = add_entries(f, entries, first, width);
    let entry = f.variable(entry);
    if is_text {
        let first = list.first_byte(f);
        let before = f.sub_p_imm(entry, width);
        let before = f.ldr_w(before, 0);
        let before = f.select_x(done, Cond::Eq, zero, first, before);
        texts(f, list, entry, before, own, values);
    } else {
        copy_numbers(f, entry, own, values, width);
    }
    let known = f.label();
    fill(f, present, ones.fixed(), own, 16);
    if padded {
        // What's missing is null, and 0 as any other null.
        let none = f.constant::<B16>([0; 16]);
        let none = f.variable(none);
        let missing = f.sub_x(count, own);
        let (missing, all) = (f.variable(missing), f.label());
        f.branch_zero(missing, all);
        let to = f.add_p(present, own);
        let to = f.variable(to);
        fill(f, to, none.fixed(), missing, 16);
        let to = add_entries(f, values.fixed(), own.fixed(), of.stored().width());
        let to = f.variable(to);
        fill(f, to, none.fixed(), missing, 16 / of.stored().width());
        f.place(all);
    }
    f.branch_zero(list.has_nulls, known);
    let bits = { let entries = list.entries(f); add_entries(f, entries, list.count.fixed(), width) };
    let (bits, zero) = (f.variable(bits), f.mov_x_imm(0));
    let at = f.variable(zero);
    f.branch_zero(own, known);
    let next = f.place_here();
    let place = f.add_x(done, at);
    let is_there = bit(f, bits.fixed(), place);
    let to = f.add_p(present, at);
    f.strb(is_there, to, 0);
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::Below, own, next);
    f.place(known);

    for (pointer, width) in [(parents, 4), (values, of.stored().width()), (present, 1)] {
        let after = add_entries(f, pointer.fixed(), count.fixed(), width);
        f.set(pointer, after);
    }
    let fewer = f.sub_x(room, count);
    f.set(room, fewer);
    let more = f.add_x(done, count);
    f.set(done, more);
    f.branch_x(done, Cond::Ne, total, end);
    let zero = f.constant::<X>(0);
    f.set(done, zero);
    let after = f.add_x_imm(row, 1);
    f.set(row, after);
    f.branch_not_zero(room, start);

    f.place(end);
    f.str_x(row, state, offset_of!(UnnestState, row));
    f.str_x(done, state, offset_of!(UnnestState, done));
    f.str_x(any, state, offset_of!(UnnestState, has_nulls));
    let most = f.ldr_x(state, offset_of!(UnnestState, most));
    let written = f.sub_x(most, room);
    f.ret(written);
    builder.finish()
}

/// Writes the same vector until there are this many values, of which it has several. Most lists are short, so the first one is written in any case. This starts
/// new blocks.
fn fill(f: &mut Builder, to: Var<P>, vector: Val<B16>, count: Var<X>, in_vector: usize) {
    let (vector, at, left, done) = (f.variable(vector), f.get(to), f.get(count), f.label());
    let (at, left) = (f.variable(at), f.variable(left));
    let next = f.place_here();
    f.str_q(vector.fixed(), at, 0);
    f.branch_x_imm(left, Cond::BelowEq, in_vector, done);
    let after = f.add_p_imm(at, 16);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, in_vector);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}

/// The same for the values of a list, which can be anywhere.
fn copy_numbers(f: &mut Builder, from: Var<P>, count: Var<X>, to: Var<P>, width: usize) {
    let (from, at, left, done) = (f.get(from), f.get(to), f.get(count), f.label());
    let (from, at, left) = (f.variable(from), f.variable(at), f.variable(left));
    let next = f.place_here();
    let vector = f.ldr_q(from, 0);
    f.str_q(vector, at, 0);
    f.branch_x_imm(left, Cond::BelowEq, 16 / width, done);
    for pointer in [from, at] {
        let after = f.add_p_imm(pointer, 16);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 16 / width);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}

/// Writes the two numbers of each text. They stay where they are.
fn texts(f: &mut Builder, list: ListVars, entry: Var<P>, before: Val<X>, count: Var<X>, to: Var<P>) {
    let (before, at, left, done) = (f.variable(before), f.get(to), f.get(count), f.label());
    let (at, left) = (f.variable(at), f.variable(left));
    let next = f.place_here();
    f.branch_zero(left, done);
    let end = f.ldr_w(entry, 0);
    let (len, address) = (f.sub_x(end, before), f.add_p(list.start, before));
    f.set(before, end);
    let [first, rest] = text_at(f, len, address);
    f.stp_x(first, rest, at, 0);
    for (pointer, by) in [(entry, 4), (at, 16)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.jump(next);
    f.place(done);
}
