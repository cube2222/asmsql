//! Turns sequences into [small copies](SmallCopy).

use super::{sequences::Sequence, small::{LEAST_DISTANCE, MOST_IN_COPY, SmallCopy}};
use backend::{Builder, Cond, D2, Function, P, Q, S4, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// How many parts of the sequences a kernel goes through at once.
pub const PARTS: usize = 4;

/// Where all parts are, and what's known by now.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SplitState {
    /// 4 bytes after the last one of each part must be readable.
    pub sequences: [*const Sequence; PARTS],
    pub copies: [*mut SmallCopy; PARTS],
    /// The last distances of all parts, then the second last ones, and then the ones before.
    pub recent: [[u32; PARTS]; 3],
    /// How much output comes before the next sequence.
    pub at: [i32; PARTS],
    /// How far copies go back at most from where the output starts.
    pub reach: [i32; PARTS],
    /// Only for the kernel: the distances of one sequence from each part.
    pub distances: [u32; PARTS],
}

/// Turns `count` sequences of each part into copies, which isn't 0. There has to be room for one for each [`MOST_IN_COPY`] bytes of output, and seven more for each sequence. Returns 0, or 1 if
/// there's a distance of 0.
pub type SplitFn = unsafe extern "C" fn(*mut SplitState, count: usize) -> u64;

pub fn split() -> Function {
    let mut f = Builder::new();
    let (state, count) = (f.parameter::<P>(), f.parameter::<X>());
    let pointers = |f: &mut Builder, at: usize| -> [Var<P>; PARTS] {
        from_fn(|i| {
            let pointer = f.ldr_p(state, at + 8 * i);
            f.variable(pointer)
        })
    };
    let sequences = pointers(&mut f, offset_of!(SplitState, sequences));
    let copies = pointers(&mut f, offset_of!(SplitState, copies));
    let recent_at = |i: usize| offset_of!(SplitState, recent) + i * 16;
    let numbers = [recent_at(0), recent_at(1), recent_at(2), offset_of!(SplitState, at), offset_of!(SplitState, reach)];
    let [first, second, third, at, reach] = numbers.map(|at| {
        let numbers = f.ldr_q(state, at).cast::<S4>();
        f.variable(numbers)
    });
    let [any, next] = from_fn(|_| f.label());
    let same = |f: &mut Builder, number: usize| f.constant::<S4>([number as u32; 4]);

    let start = f.place_here();
    // All numbers of the same kind next to each other.
    let [a, b, c, d] = sequences.map(|from| f.ldr_q(from, 0).cast::<S4>());
    let (ab, cd) = (f.zip1_4s(a, b), f.zip1_4s(c, d));
    let (literals, len) = (f.zip1_2d(ab.cast(), cd.cast()).cast::<S4>(), f.zip2_2d(ab.cast(), cd.cast()).cast::<S4>());
    let (ab, cd) = (f.zip2_4s(a, b), f.zip2_4s(c, d));
    let offset = f.zip1_2d(ab.cast(), cd.cast()).cast::<S4>();

    // As for copying: which of the last ones it is, or at least 3 if it's a new one.
    let [zero, one, two, three] = from_fn(|number| same(&mut f, number));
    let none = f.cmeq_4s(literals, zero);
    let which = f.sub_4s(offset, one);
    let which = f.sub_4s(which, none);
    let new = f.sub_4s(offset, three);
    let (is_first, is_new, is_far) = (f.cmeq_4s(which, zero), f.cmhs_4s(which, three), f.cmhs_4s(which, two));
    let select = |f: &mut Builder, mask: Val<S4>, yes: Val<S4>, no: Val<S4>| f.bsl_q(mask.cast::<Q>(), yes, no).cast::<S4>();
    let near = select(&mut f, is_first, first.fixed(), second.fixed());
    let far = select(&mut f, is_new, new, third.fixed());
    let distance = select(&mut f, is_far, far, near);
    // For the last one minus 1, that's 0 by now.
    let special = f.cmeq_4s(distance, zero);
    let one_less = f.sub_4s(first, one);
    let distance = select(&mut f, special, one_less, distance);
    let next_third = select(&mut f, is_far, second.fixed(), third.fixed());
    let next_second = select(&mut f, is_first, second.fixed(), first.fixed());

    f.set(first, distance);
    f.set(second, next_second);
    f.set(third, next_third);
    let to = f.add_4s(at, literals);
    let back = f.sub_4s(distance, to);
    let farthest = f.smax_4s(reach, back);
    f.set(reach, farthest);
    let after = f.add_4s(to, len);
    f.set(at, after);

    let either = f.orr_q(literals, len).cast::<S4>();
    let most = same(&mut f, MOST_IN_COPY + 1);
    let is_long = f.cmhs_4s(either, most);
    let less = same(&mut f, LEAST_DISTANCE - 1);
    let is_close = f.cmhs_4s(less, distance);
    let is_other = f.orr_q(is_long, is_close).cast::<S4>();
    let is_any = f.umaxv_4s(is_other);
    let is_any = f.fmov_x_d(is_any);
    f.branch_not_zero(is_any, any);

    let counts = f.sli_4s(literals, len, 8);
    let (ab, cd) = (f.zip1_4s(counts, distance).cast::<D2>(), f.zip2_4s(counts, distance).cast::<D2>());
    for (i, both) in [ab, cd].into_iter().enumerate() {
        f.str_d(both.cast(), copies[2 * i], 0);
        f.str_d_high(both, copies[2 * i + 1]);
    }
    copies.into_iter().for_each(|copies| advance(&mut f, copies, size_of::<SmallCopy>()));

    f.place(next);
    sequences.into_iter().for_each(|sequences| advance(&mut f, sequences, size_of::<Sequence>()));
    let one_less = f.sub_x_imm(count, 1);
    f.set(count, one_less);
    f.branch_not_zero(count, start);

    for (pointers, at) in [(sequences, offset_of!(SplitState, sequences)), (copies, offset_of!(SplitState, copies))] {
        pointers.iter().enumerate().for_each(|(i, pointer)| f.str_p(*pointer, state, at + 8 * i));
    }
    for (number, at) in [first, second, third, at, reach].into_iter().zip(numbers) {
        f.str_q(number.fixed(), state, at);
    }
    let result = f.mov_x_imm(0);
    f.ret(result);

    // ---- If one of them has more bytes, or is too close ----

    f.set_rare(true);
    f.place(any);
    let broken = f.label();
    f.str_q(first.fixed(), state, offset_of!(SplitState, distances));
    for (part, (copies, sequences)) in copies.into_iter().zip(sequences).enumerate() {
        let places = [(sequences, offset_of!(Sequence, literals)), (sequences, offset_of!(Sequence, len)), (state, offset_of!(SplitState, distances) + part * 4)];
        let [literals, len, distance] = places.map(|(from, at)| {
            let value = f.ldr_w(from, at);
            f.variable(value)
        });
        f.branch_zero(distance, broken);
        let (few, done) = (f.label(), f.label());
        let many = f.place_here();
        f.branch_x_imm(literals, Cond::BelowEq, MOST_IN_COPY, few);
        let (most, zero, near) = (f.mov_x_imm(MOST_IN_COPY), f.mov_x_imm(0), f.mov_x_imm(LEAST_DISTANCE));
        add(&mut f, copies, [most, zero, near]);
        let left = f.sub_x_imm(literals, MOST_IN_COPY);
        f.set(literals, left);
        f.jump(many);

        // What's that far away is there already. After that, the same bytes are also twice as far away.
        f.place(few);
        let most = f.mov_x_imm(MOST_IN_COPY);
        let size = f.select_x(distance, Cond::Below, most, distance, most);
        let size = f.select_x(len, Cond::Below, size, len, size);
        add(&mut f, copies, [literals.fixed(), size, distance.fixed()]);
        let zero = f.mov_x_imm(0);
        f.set(literals, zero);
        let left = f.sub_x(len, size);
        f.set(len, left);
        f.branch_zero(len, done);
        f.branch_x_imm(distance, Cond::AboveEq, LEAST_DISTANCE, few);
        let twice = f.add_x(distance, distance);
        f.set(distance, twice);
        f.jump(few);
        f.place(done);
    }
    f.jump(next);

    f.place(broken);
    let result = f.mov_x_imm(1);
    f.ret(result);
    f.finish()
}

fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let next = f.add_p_imm(pointer, by);
    f.set(pointer, next);
}

fn add(f: &mut Builder, copies: Var<P>, [literals, len, distance]: [Val<X>; 3]) {
    let low = f.add_x_lsl(literals, len, 8);
    let copy = f.add_x_lsl(low, distance, 32);
    f.str_x(copy, copies, 0);
    advance(f, copies, size_of::<SmallCopy>());
}
