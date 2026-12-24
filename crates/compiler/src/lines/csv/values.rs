//! Kernels for what's in the columns of a CSV file.

use super::mark_after;
use crate::{Text, lines::Fields, text::text_at};
use backend::{BitRange, Builder, Cond, Function, Mask, P, Var, X};
use std::mem::offset_of;

/// The parts of [`Fields`] that these need.
struct Rows {
    start: Var<P>,
    places: Var<P>,
    unusual: Var<P>,
}

impl Rows {
    fn new(f: &mut Builder, fields: Var<P>) -> Rows {
        let mut load = |offset| {
            let pointer = f.ldr_p(fields, offset);
            f.variable(pointer)
        };
        Rows { start: load(offset_of!(Fields, start)), places: load(offset_of!(Fields, places)), unusual: load(offset_of!(Fields, unusual)) }
    }
}

/// See [`Converter::CsvText`](crate::Converter::CsvText).
///
/// The end of a value is already marked, so this doesn't have to search for it. Whether there are quotes is the only thing that the
/// CPU has to guess for values of up to 64 bytes.
pub fn texts() -> Function {
    let mut f = Builder::new();
    let (fields, count, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let Rows { start, places, unusual } = Rows::new(&mut f, fields);
    let [separators, quotes] = [offset_of!(Fields, separators), offset_of!(Fields, quotes)].map(|offset| {
        let pointer = f.ldr_p(fields, offset);
        f.variable(pointer)
    });
    let zero = f.mov_x_imm(0);
    let (row, unusual_count) = (f.variable(zero), f.variable(zero));
    let (at, len, is_unusual) = (f.uninitialized::<P>(), f.uninitialized::<X>(), f.uninitialized::<X>());
    let (quoted, write) = (f.label(), f.label());

    let next = f.place_here();
    let place = f.ldr_w_at(places, row);
    let from = f.add_p(start, place);
    f.set(at, from);
    let first = f.ldrb(from, 0);
    let place = f.variable(place);
    f.branch_x_imm(first, Cond::Eq, b'"' as usize, quoted);
    let to = mark_after(&mut f, separators, place);
    // The last value of a line can have a carriage return after it. If the value is empty, this looks at the separator.
    let one = f.constant::<X>(1);
    let last = f.sub_or_zero_x(to, one);
    let last = f.ldrb_at(at, last);
    let has_return = f.compare_x_imm(last, Cond::Eq, b'\r' as usize);
    let to = f.sub_x(to, has_return);
    f.set(len, to);
    let is_empty = f.compare_x_imm(to, Cond::Eq, 0);
    f.set(is_unusual, is_empty);

    f.place(write);
    let [first, rest] = text_at(&mut f, len.fixed(), at.fixed());
    f.stp_x(first, rest, out, 0);
    f.str_w_at(row, unusual, unusual_count);
    let more = f.add_x(unusual_count, is_unusual);
    f.set(unusual_count, more);
    let after = f.add_p_imm(out, size_of::<Text>());
    f.set(out, after);
    let after = f.add_x_imm(row, 1);
    f.set(row, after);
    f.branch_x(row, Cond::Ne, count, next);
    f.ret(unusual_count.fixed());

    // The next quote ends it, unless there's another one after that. Two of them stand for one, so that's left to others.
    f.place(quoted);
    let after = f.add_p_imm(at, 1);
    f.set(at, after);
    let after = f.add_x_imm(place, 1);
    f.set(place, after);
    let to = mark_after(&mut f, quotes, place);
    f.set(len, to);
    let end = f.add_p(at, to);
    let after = f.ldrb(end, 1);
    let is_double = f.compare_x_imm(after, Cond::Eq, b'"' as usize);
    let is_empty = f.compare_x_imm(to, Cond::Eq, 0);
    let either = f.orr_x(is_double, is_empty);
    f.set(is_unusual, either);
    f.jump(write);
    f.finish()
}

/// Goes through the rows that a [`ConvertFn`](crate::ConvertFn) left out, given how many there are (at least one), the values, and a
/// bitmap for all rows, where each bit is set. Clears the bits of rows without a value, and their values as well. Returns how many
/// others there are. These are at the start of the list then.
pub type NullsFn = unsafe extern "C" fn(*const Fields, usize, *mut u8, *mut u8) -> u64;

/// For values with this many bytes. Nothing, and nothing in quotes, are both null.
pub fn nulls(width: usize) -> Function {
    let mut f = Builder::new();
    let (fields, count, values, valid) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let Rows { start, places, unusual } = Rows::new(&mut f, fields);
    let ends = f.ldr_p(fields, offset_of!(Fields, ends));
    let ends = f.variable(ends);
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
    let first = f.ldrb(from, 0);
    let is_nothing = f.ldrb_at(ends, first);
    let start_of_two = f.ldurh(from, 0);
    let two = f.constant::<X>(u16::from_le_bytes(*b"\"\"") as u64);
    let is_two = f.compare_x(start_of_two, Cond::Eq, two);
    let after = f.ldrb(from, 2);
    let ends_after = f.ldrb_at(ends, after);
    let is_empty = f.and_x(is_two, ends_after);
    let is_null = f.orr_x(is_nothing, is_empty);
    let is_null = f.and_x_imm(is_null, Mask(BitRange { start: 0, len: 1 }));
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
