//! Repeats the value of each run for all of its rows.

use super::generate::advance;
use backend::{Builder, Cond, Function, P, Q, Val, X};

/// How many numbers are always written for a run, even if it's shorter. More only follow for longer ones. With fewer, the CPU can't guess as often whether there are more.
pub const AT_ONCE: usize = 8;

/// Takes where the first run ends, and its value, both with 64 bits, then the first row, the row to stop at, and where the numbers go, with 32 or 64 bits each. One of the runs has to reach the row to
/// stop at. Up to [`AT_ONCE`] numbers more than wanted are written.
pub fn generate(bits: usize) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (ends, values, row, stop, out) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<X>(), f.parameter::<X>(), f.parameter::<P>());
    let vectors = AT_ONCE * bits / 128;
    let left = f.uninitialized::<X>();
    let place = f.uninitialized::<P>();
    let all = f.uninitialized::<Q>();
    let next = f.place_here();
    let end = f.ldr_x(ends, 0);
    let end = f.select_x(end, Cond::Below, stop, end, stop);
    // An end that's before the last one would be a negative number of rows.
    let end = f.select_x(end, Cond::Above, row, end, row);
    let count = f.sub_x(end, row);
    f.set(row, end);
    let value = f.ldr_x(values, 0);
    let same: Val<Q> = if bits == 32 { f.dup_4s(value).cast() } else { f.dup_2d(value).cast() };
    f.set(all, same);
    (0..vectors).step_by(2).for_each(|i| f.stp_q(same, same, out, 16 * i));
    advance(f, ends, 8);
    advance(f, values, 8);
    f.set(left, count);
    let here = f.get(out);
    f.set(place, here);
    let after = f.add_p_scaled(out, count, bits.ilog2() as usize - 3);
    f.set(out, after);
    let (short, long) = (f.label(), f.label());
    f.branch_x_imm(left, Cond::BelowEq, AT_ONCE, short);
    f.place(long);
    advance(f, place, 16 * vectors);
    (0..vectors).step_by(2).for_each(|i| f.stp_q(all, all, place, 16 * i));
    let rest = f.sub_x_imm(left, AT_ONCE);
    f.set(left, rest);
    f.branch_x_imm(left, Cond::Above, AT_ONCE, long);
    f.place(short);
    f.branch_x(row, Cond::Below, stop, next);
    f.place_here();
    let nothing = f.mov_x_imm(0);
    f.ret(nothing);
    builder.finish()
}
