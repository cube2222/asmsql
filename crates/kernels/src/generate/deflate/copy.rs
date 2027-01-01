//! Turns tokens into bytes, see [`deflate`](super).

use super::{COUNT, LENGTH, LITERALS, Token, bits};
use crate::generate::zstd::{REPEAT, STEP};
use backend::{B16, Builder, Cond, Function, Mask, P, X};
use std::mem::offset_of;

/// They all do the same, but differ in what they are fast for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Copier {
    /// Whether most copies have more than 16 bytes, but not more than 32.
    pub is_long: bool,
    /// Whether copies could be from before the start of the output, which is broken.
    pub is_checked: bool,
}

/// Where copying is.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Copying {
    pub tokens: *const Token,
    /// There has to be room for all tokens and [`COPY_SLACK`] more bytes. [`WINDOW`](super::WINDOW) bytes before it are read, also if they are before the start.
    pub output: *mut u8,
    /// The first byte that copies can be from.
    pub start: *const u8,
}

/// Goes through this many tokens, at least one, each of them so many bytes after the last one. Returns 0, or 1 if a copy is from before the start.
pub type CopyFn = unsafe extern "C" fn(*mut Copying, count: usize, stride: usize) -> u64;

pub const COPY_SLACK: usize = 64;

impl Copier {
    pub const COUNT: usize = 4;

    pub fn number(self) -> usize {
        self.is_long as usize * 2 + self.is_checked as usize
    }
}

pub fn copier(copier: Copier) -> Function {
    let mut f = Builder::new();
    let (state, count, stride) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<X>());
    let [tokens, output, first] = [offset_of!(Copying, tokens), offset_of!(Copying, output), offset_of!(Copying, start)].map(|offset| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    });
    let [rare, near, next, early, broken, repeat, long] = [(); 7].map(|()| f.label());
    let most = if copier.is_long { 32 } else { 16 };

    let start = f.place_here();
    let token = f.ldr_x(tokens, 0);
    let after = f.add_p(tokens, stride);
    f.set(tokens, after);
    let literals = f.lsr_x(token, LITERALS as usize);
    f.str_w(literals, output, 0);
    let literals = f.ubfx_x(token, COUNT);
    let to = f.add_p(output, literals);
    let length = f.ubfx_x(token, LENGTH);
    let far = f.and_x_imm(token, Mask(bits(0, 16)));
    let from = f.sub_p(to, far);
    let (length, far) = (f.variable(length), f.variable(far));
    let (to, from) = (f.variable(to), f.variable(from));
    if copier.is_checked {
        f.branch_p(from, Cond::Below, first, early);
    }
    let goes_on = f.place_here();
    f.branch_above_or_below_x(length, most, far, 16, rare);
    // One after the other, so that a copy can continue into its own output.
    for i in (0..most).step_by(16) {
        let bytes = f.ldr_q(from, i);
        f.str_q(bytes, to, i);
    }
    let end = f.add_p(to, length);
    f.set(output, end);
    f.place(next);
    let left = f.sub_x_imm(count, 1);
    f.set(count, left);
    f.branch_not_zero(count, start);
    f.str_p(tokens, state, offset_of!(Copying, tokens));
    f.str_p(output, state, offset_of!(Copying, output));
    let result = f.mov_x_imm(0);
    f.ret(result);

    f.set_rare(true);
    f.place(rare);
    let end = f.add_p(to, length);
    f.set(output, end);
    f.branch_x_imm(far, Cond::Below, 16, near);
    f.place(long);
    for i in [0, 16] {
        let bytes = f.ldr_q(from, i);
        f.str_q(bytes, to, i);
    }
    let after = f.add_p_imm(from, 32);
    f.set(from, after);
    let after = f.add_p_imm(to, 32);
    f.set(to, after);
    let left = f.sub_x_imm(length, 32);
    f.set(length, left);
    f.branch_x_imm(length, Cond::Gt, 0, long);
    f.jump(next);

    // Repeats the last few bytes.
    f.place(near);
    f.branch_zero(length, next);
    let bytes = f.ldr_q(from, 0);
    let positions = f.constant::<P>(REPEAT.as_ptr() as u64);
    let steps = f.constant::<P>(STEP.as_ptr() as u64);
    let row = f.lsl_x(far, size_of_val(&REPEAT[0]).ilog2() as usize);
    let row = f.add_p(positions, row);
    let (a, b) = f.ldp_q(row, 0);
    let [a, b] = [a, b].map(|positions| f.tbl_16b(bytes.cast(), positions.cast()));
    let (a, b) = (f.variable::<B16>(a), f.variable::<B16>(b));
    let by = f.ldr_x_at(steps, far);
    let by = f.variable(by);
    f.place(repeat);
    f.stp_q(a.fixed(), b.fixed(), to, 0);
    let after = f.add_p(to, by);
    f.set(to, after);
    let left = f.sub_x(length, by);
    f.set(length, left);
    f.branch_x_imm(length, Cond::Gt, 0, repeat);
    f.jump(next);

    // Without a copy, it doesn't matter where it would be from.
    f.place(early);
    if copier.is_checked {
        f.branch_zero(length, goes_on);
    }
    f.place(broken);
    let result = f.mov_x_imm(1);
    f.ret(result);
    f.finish()
}
