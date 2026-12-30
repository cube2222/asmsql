//! Goes through tokens without knowing what comes before the output, see [`deflate`](super).

use super::{COUNT, LENGTH, LITERALS, Token, bits};
use backend::{B16, Builder, Cond, Function, Mask, P, X};
use std::mem::offset_of;

/// Where that is. Each byte of the output takes 16 bits here: either the byte itself, or anything else that says where it comes from.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Tracing {
    pub tokens: *const Token,
    /// There has to be room for all tokens and [`TRACE_SLACK`] more. [`WINDOW`](super::WINDOW) of them before it are read.
    pub output: *mut u16,
}

/// Goes through this many tokens, at least one, each of them so many bytes after the last one. The result doesn't mean anything.
pub type TraceFn = unsafe extern "C" fn(*mut Tracing, count: usize, stride: usize) -> u64;

pub const TRACE_SLACK: usize = 64;

/// How many are copied at once, or twice as many if most copies are long.
const STEP: usize = 16;

/// For each distance that's shorter than a step, a multiple of it that isn't.
static FAR_ENOUGH: [u64; STEP] = {
    let mut far = [0; STEP];
    let mut distance = 1;
    while distance < STEP {
        far[distance] = (distance * STEP.div_ceil(distance)) as u64;
        distance += 1;
    }
    far
};

pub fn tracer(is_long: bool) -> Function {
    let mut f = Builder::new();
    let (state, count, stride) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<X>());
    let [tokens, output] = [offset_of!(Tracing, tokens), offset_of!(Tracing, output)].map(|offset| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    });
    let zero = f.constant::<B16>([0; 16]);
    // Twice as many bytes as the token says.
    let [count_mask, length_mask] = [COUNT, LENGTH].map(|field| f.constant::<X>(((1 << field.len) - 1) << 1));
    let [rare, next, near, single, long] = [(); 5].map(|()| f.label());

    let start = f.place_here();
    let token = f.ldr_x(tokens, 0);
    let after = f.add_p(tokens, stride);
    f.set(tokens, after);
    let literals = f.lsr_x(token, LITERALS as usize);
    let literals = f.fmov_d_x(literals);
    let literals = f.zip1_16b(literals.cast::<B16>(), zero);
    f.str_d(literals.cast(), output, 0);
    let literals = f.and_x_lsr(count_mask, token, COUNT.start as usize - 1);
    let to = f.add_p(output, literals);
    let length = f.and_x_lsr(length_mask, token, LENGTH.start as usize - 1);
    let far = f.and_x_imm(token, Mask(bits(0, 16)));
    let from = f.sub_p(to, far);
    let from = f.sub_p(from, far);
    let (length, far) = (f.variable(length), f.variable(far));
    let (to, from) = (f.variable(to), f.variable(from));
    let end = f.add_p(to, length);
    f.set(output, end);
    let most = if is_long { 2 * STEP } else { STEP };
    f.branch_above_or_below_x(length, 2 * most, far, STEP, rare);
    // One after the other, so that a copy can continue into its own output.
    for i in (0..2 * most).step_by(2 * STEP) {
        let (a, b) = f.ldp_q(from, i);
        f.stp_q(a, b, to, i);
    }
    f.place(next);
    let left = f.sub_x_imm(count, 1);
    f.set(count, left);
    f.branch_not_zero(count, start);
    f.str_p(tokens, state, offset_of!(Tracing, tokens));
    f.str_p(output, state, offset_of!(Tracing, output));
    let result = f.mov_x_imm(0);
    f.ret(result);

    f.set_rare(true);
    f.place(rare);
    f.branch_x_imm(far, Cond::Below, STEP, near);
    f.place(long);
    let (a, b) = f.ldp_q(from, 0);
    f.stp_q(a, b, to, 0);
    let after = f.add_p_imm(from, 2 * STEP);
    f.set(from, after);
    let after = f.add_p_imm(to, 2 * STEP);
    f.set(to, after);
    let left = f.sub_x_imm(length, 2 * STEP);
    f.set(length, left);
    f.branch_x_imm(length, Cond::Gt, 0, long);
    f.jump(next);

    // The first ones one by one. After that, the same is also further away.
    f.place(near);
    f.branch_zero(length, next);
    let none = f.mov_x_imm(0);
    let index = f.variable(none);
    f.place(single);
    let one = f.ldrh_at(from, index);
    f.strh(one, to, 0);
    let after = f.add_p_imm(to, 2);
    f.set(to, after);
    let after = f.add_x_imm(index, 1);
    f.set(index, after);
    f.branch_x_imm(index, Cond::Below, STEP, single);
    let left = f.sub_x_imm(length, 2 * STEP);
    f.set(length, left);
    f.branch_x_imm(length, Cond::Le, 0, next);
    let table = f.constant::<P>(FAR_ENOUGH.as_ptr() as u64);
    let far = f.ldr_x_at(table, far);
    let before = f.sub_p(to, far);
    let before = f.sub_p(before, far);
    f.set(from, before);
    f.jump(long);
    f.finish()
}
