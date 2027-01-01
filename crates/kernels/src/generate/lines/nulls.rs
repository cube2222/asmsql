//! Generates the kernel that finds nulls. What a null looks like is up to the format.

use super::Fields;
use backend::{Builder, Cond, Function, P, Val, Var, X};
use std::mem::offset_of;

/// Goes through the rows that a [`ConvertFn`](super::ConvertFn) left out, given how many there are (at least one), the values, and a
/// bitmap for all rows, where each bit is set. Clears the bits of rows without a value, and their values as well. Returns how many
/// others there are. These are at the start of the list then.
pub type NullsFn = unsafe extern "C" fn(*const Fields, usize, *mut u8, *mut u8) -> u64;

/// For values with this many bytes. `is_null` gets the [`Fields`], where a value starts, and its place as a number. It returns 1 or 0,
/// and must not start new blocks.
pub fn nulls(width: usize, is_null: impl FnOnce(&mut Builder, Var<P>, Val<P>, Val<X>) -> Val<X>) -> Function {
    let mut f = Builder::new();
    let (fields, count, values, valid) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let [start, places, unusual] = [offset_of!(Fields, start), offset_of!(Fields, places), offset_of!(Fields, unusual)].map(|offset| {
        let pointer = f.ldr_p(fields, offset);
        f.variable(pointer)
    });
    let zero = f.mov_x_imm(0);
    let (at, left) = (f.variable(zero), f.variable(zero));
    // The current number of the bitmap, and which of its bits to clear.
    let (number, bits) = (f.variable(zero), f.variable(zero));
    let (write, same) = (f.label(), f.label());

    let next = f.place_here();
    let row = f.ldr_w_at(unusual, at);
    let new = f.lsr_x(row, 6);
    f.branch_x(new, Cond::Ne, number, write);
    f.place(same);
    let row = f.ldr_w_at(unusual, at);
    let place = f.ldr_w_at(places, row);
    let from = f.add_p(start, place);
    let is_null = is_null(&mut f, fields, from, place);
    let bit = f.lsl_x_by(is_null, row);
    let more = f.orr_x(bits, bit);
    f.set(bits, more);
    f.str_w_at(row, unusual, left);
    let after = f.add_x_imm(left, 1);
    let after = f.sub_x(after, is_null);
    f.set(left, after);
    // The values of all others get replaced later.
    let value = f.add_p_scaled(values, row, width.ilog2() as usize);
    let zero = f.constant::<X>(0);
    match width {
        4 => f.str_w(zero, value, 0),
        8 => f.str_x(zero, value, 0),
        _ => f.stp_x(zero, zero, value, 0),
    }
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::Ne, count, next);
    clear(&mut f, valid, number, bits);
    f.ret(left.fixed());

    f.place(write);
    clear(&mut f, valid, number, bits);
    let zero = f.mov_x_imm(0);
    f.set(bits, zero);
    let row = f.ldr_w_at(unusual, at);
    let new = f.lsr_x(row, 6);
    f.set(number, new);
    f.jump(same);
    f.finish()
}

fn clear(f: &mut Builder, bitmap: Var<P>, number: Var<X>, bits: Var<X>) {
    let before = f.ldr_x_at(bitmap, number);
    let left = f.bic_x(before, bits);
    f.str_x_at(left, bitmap, number);
}
