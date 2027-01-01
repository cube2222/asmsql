//! Copies bytes in whole vectors, which several kernels need.

use backend::{Builder, Cond, P, Val, Var, X};

/// Strings are copied in steps of this size.
pub const TEXT_DECODE_SLACK: usize = 32;

/// Copies whole vectors. This starts new blocks.
pub fn copy(f: &mut Builder, from: Val<P>, to: Val<P>, len: Val<X>) {
    let (from, to, left) = (f.variable(from), f.variable(to), f.variable(len));
    let end = f.label();
    f.branch_zero(left, end);
    let start = f.place_here();
    let (a, b) = f.ldp_q(from, 0);
    f.stp_q(a, b, to, 0);
    advance(f, from, TEXT_DECODE_SLACK);
    advance(f, to, TEXT_DECODE_SLACK);
    let fewer = f.sub_x_imm(left, TEXT_DECODE_SLACK);
    f.set(left, fewer);
    f.branch_x_imm(left, Cond::Gt, 0, start);
    f.place(end);
}

pub fn advance(f: &mut Builder, pointer: Var<P>, by: usize) {
    let next = f.add_p_imm(pointer, by);
    f.set(pointer, next);
}
