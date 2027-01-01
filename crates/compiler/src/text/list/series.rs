//! Values that are all the same distance from each other, for `generate_series`. They always have 64 bits.

use super::{Item, list_of};
use crate::{Line, Type};
use backend::{Builder, Cond, P, Val, Var, X};
use kernels::generate::lists::{START, finish};

const WORD: usize = 8;

/// The numbers of a series, given the first one, the step, and how many there are. Up to 16 bytes are written after them, and also if there are none. This starts new blocks.
pub fn write(f: &mut Builder, to: Val<P>, first: Val<X>, step: Val<X>, count: Val<X>) {
    let (second, by) = (f.add_x(first, step), f.lsl_x(step, 1));
    let numbers = f.dup_2d(first);
    let (numbers, by) = (f.ins_high(numbers, second), f.dup_2d(by));
    let (to, left, numbers, by, done) = (f.variable(to), f.variable(count), f.variable(numbers), f.variable(by), f.label());
    let next = f.place_here();
    f.str_q(numbers.fixed(), to, 0);
    f.branch_x_imm(left, Cond::BelowEq, 2, done);
    let after = f.add_p_imm(to, 2 * WORD);
    f.set(to, after);
    let fewer = f.sub_x_imm(left, 2);
    f.set(left, fewer);
    let more = f.add_2d(numbers, by);
    f.set(numbers, more);
    f.jump(next);
    f.place(done);
}

/// The most bytes that such a list has.
pub fn size(count: i64) -> usize {
    START + (count as u64).min(1 << 32) as usize * WORD
}

/// The list with these values. This starts new blocks. It goes to `strings`, which moves on.
pub fn emit(f: &mut Builder, [first, step, count]: [Var<X>; 3], strings: Var<P>) -> [Val<X>; 2] {
    let to = f.add_p_imm(strings, START);
    write(f, to, first.fixed(), step.fixed(), count.fixed());
    f.str_w(count, strings, 0);
    let bytes = f.lsl_x(count, WORD.ilog2() as usize);
    let len = f.add_x_imm(bytes, START);
    finish(f, count.fixed(), len, strings)
}

/// A simple version.
pub fn simple(of: Type, [first, step, count]: [i64; 3]) -> Vec<u8> {
    list_of(of, &(0..count as usize).map(|number| Some(Item::Number(Line { start: first, step }.at(number)))).collect::<Vec<_>>())
}
