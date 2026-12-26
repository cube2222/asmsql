//! The steps for texts in groups: comparing keys, finding the largest and smallest ones, and copying those that would
//! otherwise go away with the batch.
//!
//! Generated code never allocates. So it first writes down where new texts are, and then copies them as long as there's
//! room. Whatever is left is up to the runtime.

use super::{GroupState, NewText};
use crate::{SHORT_TEXT, text::{address, length}};
use backend::{B16, Builder, Cond, D2, Label, P, Q, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// How many bytes are compared or copied at once, also beyond the end of a text. So most texts take the same path, and the
/// CPU doesn't have to guess how long they are.
const STEP: usize = 64;

/// Up to this many bytes can be compared without reading any others.
const FEW: usize = 32;

/// Emits the comparison of two texts with the same first number, given their second ones. Jumps if they are different.
/// This starts new blocks.
///
/// `is_far` means that one of them probably isn't in the cache. Then a whole step could mean waiting for another cache line, so it's
/// worth it to look whether there are only a few bytes.
pub fn branch_if_different(f: &mut Builder, first: Var<X>, rests: [Var<X>; 2], is_far: bool, to: Label) {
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
    if is_far {
        let many = f.label();
        f.branch_x_imm(left, Cond::Above, FEW, many);
        // The first 16 bytes, and the last ones. If there are fewer than 16, both are the same, and some don't count.
        let bytes = f.constant::<X>(16);
        let end = f.sub_or_zero_x(left, bytes);
        let [start, end] = [None, Some(end)].map(|at| {
            let [left, right] = sides.map(|side| match at {
                None => f.ldr_q(side, 0),
                Some(at) => f.ldr_q_byte(side, at),
            });
            f.eor::<Q>(left, right)
        });
        let bits = f.orr::<Q>(start, end);
        let [inside]: [_; 1] = first_bytes(f, left);
        let bits = f.and::<Q>(bits, inside);
        branch_if_any(f, bits, to);
        f.jump(same);
        f.place(many);
    }
    let differences = |f: &mut Builder| -> [Val<Q>; 4] {
        let [left, right] = sides.map(|side| load(f, side));
        from_fn(|i| f.eor(left[i], right[i]))
    };
    let zero = f.constant::<Q>(0);
    let all = f.variable(zero);
    let last = f.label();
    f.branch_x_imm(left, Cond::BelowEq, STEP, last);
    let next = f.place_here();
    let bits = differences(f);
    let any = any_of(f, bits);
    let more = f.orr(all, any);
    f.set(all, more);
    for side in sides {
        let after = f.add_p_imm(side, STEP);
        f.set(side, after);
    }
    let fewer = f.sub_x_imm(left, STEP);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Above, STEP, next);

    f.place(last);
    let bits = differences(f);
    let inside: [_; 4] = first_bytes(f, left);
    let bits = from_fn(|i| f.and::<Q>(bits[i], inside[i]));
    let any = any_of(f, bits);
    let any: Val<Q> = f.orr(all, any);
    branch_if_any(f, any, to);
    f.place(same);
}

/// Jumps if any of the bits are set.
pub fn branch_if_any(f: &mut Builder, bits: Val<Q>, to: Label) {
    let halves = [f.fmov_x_d(bits.cast()), f.umov_x_high(bits.cast::<D2>())];
    let any = f.orr_x(halves[0], halves[1]);
    f.branch_not_zero(any, to);
}

fn load(f: &mut Builder, from: Var<P>) -> [Val<Q>; 4] {
    let [(a, b), (c, d)] = [0, 32].map(|offset| f.ldp_q(from, offset));
    [a, b, c, d]
}

fn any_of(f: &mut Builder, [a, b, c, d]: [Val<Q>; 4]) -> Val<Q> {
    let (left, right): (Val<Q>, Val<Q>) = (f.orr(a, b), f.orr(c, d));
    f.orr(left, right)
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

/// The end of a list of texts that have to be copied, and where the copies go.
#[derive(Clone, Copy)]
pub struct NewTexts {
    pub end: Var<P>,
    pub rooms: Var<P>,
    pub shift: Var<X>,
}

impl NewTexts {
    /// Appends a text to the list if a number is 1, and not if it's 0.
    pub fn write_down(self, f: &mut Builder, text: Val<P>, hash: Val<X>, is_needed: Val<X>) {
        let room = f.lsr_x_by(hash, self.shift);
        let room = f.add_p_scaled(self.rooms, room, 4);
        f.stp_p(text, room, self.end, 0);
        let after = f.add_p_scaled(self.end, is_needed, 4);
        f.set(self.end, after);
    }
}

/// The loop that copies new texts. Those that don't fit stay in the list.
pub fn copy_all(f: &mut Builder, state: Var<P>) {
    let (no_room, done) = (f.label(), f.label());
    let [list, left_out] = [(); 2].map(|()| {
        let start = f.ldr_p(state, offset_of!(GroupState, new_texts));
        f.variable(start)
    });
    let count = f.ldr_x(state, offset_of!(GroupState, new_text_count));
    let count = f.variable(count);
    f.branch_zero(count, done);

    let next = f.place_here();
    let (text, room) = f.ldp_p(list, 0);
    let (text, room) = (f.variable(text), f.variable(room));
    let (first, rest) = f.ldp_x(text, 0);
    let (first, rest) = (f.variable(first), f.variable(rest));
    let len = length(f, first);
    let left = f.variable(len);
    let (to, end) = f.ldp_p(room, 0);
    let to = f.variable(to);
    let bytes = f.distance(end, to);
    f.branch_x(left, Cond::Above, bytes, no_room);
    f.str_p(to, text, 8);
    let after = f.add_p(to, left);
    f.str_p(after, room, 0);
    let from = address(f, rest);
    let from = f.variable(from);
    let more = f.place_here();
    let [a, b, c, d] = load(f, from);
    f.stp_q(a, b, to, 0);
    f.stp_q(c, d, to, 32);
    for pointer in [from, to] {
        let after = f.add_p_imm(pointer, STEP);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, STEP);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, more);

    let copied = f.place_here();
    let after = f.add_p_imm(list, size_of::<NewText>());
    f.set(list, after);
    let fewer = f.sub_x_imm(count, 1);
    f.set(count, fewer);
    f.branch_not_zero(count, next);
    f.jump(done);

    f.place(no_room);
    f.stp_p(text, room, left_out, 0);
    let after = f.add_p_imm(left_out, size_of::<NewText>());
    f.set(left_out, after);
    f.jump(copied);

    f.place(done);
    store_count(f, state, left_out, offset_of!(GroupState, new_texts), offset_of!(GroupState, new_text_count), size_of::<NewText>());
}

/// Stores how long a list is, given its end.
pub fn store_count(f: &mut Builder, state: Var<P>, end: Var<P>, list: usize, count: usize, size: usize) {
    let start = f.ldr_p(state, list);
    let bytes = f.distance(end, start);
    let texts = f.lsr_x(bytes, size.ilog2() as usize);
    f.str_x(texts, state, count);
}
