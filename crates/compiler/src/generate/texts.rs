//! The steps for texts in groups: comparing keys, finding the largest and smallest ones, and copying those that would
//! otherwise go away with the batch.
//!
//! Generated code never allocates. So it first writes down where new texts are, and then copies them as long as there's
//! room. Whatever is left is up to the runtime.

use super::GroupState;
use crate::{SHORT_TEXT, text::{address, length}};
use backend::{B16, Builder, Cond, D2, Label, P, Q, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// How many bytes are compared or copied at once. This can go beyond the end of a text.
const STEP: usize = 32;

/// Emits the comparison of two texts with the same first number, given their second ones. Jumps if they are different.
/// This starts new blocks.
pub fn branch_if_different(f: &mut Builder, first: Var<X>, rests: [Var<X>; 2], to: Label) {
    let (long, same) = (f.label(), f.label());
    let len = length(f, first);
    let left = f.variable(len);
    f.branch_x_imm(left, Cond::Above, SHORT_TEXT, long);
    f.branch_x(rests[0], Cond::Ne, rests[1], to);
    f.jump(same);

    // They are nearly always the same, because their hashes are. So all bytes are compared before looking at the result.
    f.place(long);
    let sides = rests.map(|rest| {
        let start = address(f, rest);
        f.variable(start)
    });
    let differences = |f: &mut Builder| {
        let [(a, b), (c, d)] = sides.map(|side| f.ldp_q(side, 0));
        let differences: [Val<Q>; 2] = [f.eor(a, c), f.eor(b, d)];
        differences
    };
    let zero = f.constant::<Q>(0);
    let all = f.variable(zero);
    let last = f.label();
    f.branch_x_imm(left, Cond::BelowEq, STEP, last);
    let next = f.place_here();
    for bits in differences(f) {
        let more = f.orr(all, bits);
        f.set(all, more);
    }
    for side in sides {
        let after = f.add_p_imm(side, STEP);
        f.set(side, after);
    }
    let fewer = f.sub_x_imm(left, STEP);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Above, STEP, next);

    f.place(last);
    let bits = differences(f);
    let inside: [_; 2] = first_bytes(f, left);
    let [a, b] = from_fn(|i| f.and::<Q>(bits[i], inside[i]));
    let both: Val<Q> = f.orr(a, b);
    let any: Val<Q> = f.orr(all, both);
    let halves = [f.fmov_x_d(any.cast()), f.umov_x_high(any.cast::<D2>())];
    let any = f.orr_x(halves[0], halves[1]);
    f.branch_not_zero(any, to);
    f.place(same);
}

/// Masks for the first bytes of several registers in a row. There can't be more than 255.
pub fn first_bytes<const N: usize>(f: &mut Builder, count: Var<X>) -> [Val<Q>; N] {
    let count = f.dup_16b(count);
    from_fn(|register| {
        let numbers = f.constant::<B16>(from_fn(|i| (register * 16 + i) as u8));
        f.cmhi_16b(count, numbers).cast()
    })
}

/// 1 if the bytes of a text are somewhere else, or 0.
pub fn has_address(f: &mut Builder, first: Val<X>) -> Val<X> {
    let first = f.variable(first);
    let (len, most) = (length(f, first), f.constant::<X>(SHORT_TEXT as u64));
    f.compare_x(len, Cond::Above, most)
}

/// Appends to a list if a number is 1, and not if it's 0.
pub fn write_down(f: &mut Builder, end: Var<P>, text: Val<P>, is_needed: Val<X>) {
    f.str_p(text, end, 0);
    let after = f.add_p_scaled(end, is_needed, 3);
    f.set(end, after);
}

/// The loop that copies new texts. Those that don't fit stay in the list.
pub fn copy_all(f: &mut Builder, state: Var<P>) {
    let pointer = |f: &mut Builder, field| {
        let pointer = f.ldr_p(state, field);
        f.variable(pointer)
    };
    let (no_room, done) = (f.label(), f.label());
    let list = pointer(f, offset_of!(GroupState, new_texts));
    let left_out = pointer(f, offset_of!(GroupState, new_texts));
    let [to, end] = [offset_of!(GroupState, copies), offset_of!(GroupState, copies_end)].map(|field| pointer(f, field));
    let count = f.ldr_x(state, offset_of!(GroupState, new_text_count));
    let count = f.variable(count);
    f.branch_zero(count, done);

    let next = f.place_here();
    let text = f.ldr_p(list, 0);
    let text = f.variable(text);
    let (first, rest) = f.ldp_x(text, 0);
    let (first, rest) = (f.variable(first), f.variable(rest));
    let len = length(f, first);
    let left = f.variable(len);
    let room = f.distance(end, to);
    f.branch_x(left, Cond::Above, room, no_room);
    f.str_p(to, text, 8);
    let after = f.add_p(to, left);
    let after = f.variable(after);
    let from = address(f, rest);
    let from = f.variable(from);
    let more = f.place_here();
    let (a, b) = f.ldp_q(from, 0);
    f.stp_q(a, b, to, 0);
    for pointer in [from, to] {
        let after = f.add_p_imm(pointer, STEP);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, STEP);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, more);
    let after = f.get(after);
    f.set(to, after);

    let copied = f.place_here();
    let after = f.add_p_imm(list, 8);
    f.set(list, after);
    let fewer = f.sub_x_imm(count, 1);
    f.set(count, fewer);
    f.branch_not_zero(count, next);
    f.jump(done);

    f.place(no_room);
    let one = f.constant::<X>(1);
    write_down(f, left_out, text.fixed(), one);
    f.jump(copied);

    f.place(done);
    f.str_p(to, state, offset_of!(GroupState, copies));
    store_count(f, state, left_out, offset_of!(GroupState, new_texts), offset_of!(GroupState, new_text_count));
}

/// Stores how long a list is, given its end.
pub fn store_count(f: &mut Builder, state: Var<P>, end: Var<P>, list: usize, count: usize) {
    let start = f.ldr_p(state, list);
    let bytes = f.distance(end, start);
    let texts = f.lsr_x(bytes, 3);
    f.str_x(texts, state, count);
}
