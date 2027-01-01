//! Kernels for what's in the columns of a CSV file.

use super::mark_after;
use extension::Bytes;
use backend::{BitRange, Builder, Cond, Function, Mask, P, Var, X};
use crate::generate::{lines::Fields, texts::text_at};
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

/// See [`Converter::CsvText`](crate::generate::lines::Converter::CsvText).
///
/// The end of a value is already marked, so this doesn't have to search for it. Whether there are quotes is the only thing that the
/// CPU has to guess for values of up to 64 bytes.
pub fn texts(quote: Option<u8>) -> Function {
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
    let quoted = quote.map(|quote| (quote, f.label(), f.label()));

    let next = f.place_here();
    let place = f.ldr_w_at(places, row);
    let from = f.add_p(start, place);
    f.set(at, from);
    let first = f.ldrb(from, 0);
    let place = f.variable(place);
    if let Some((quote, quoted, _)) = quoted {
        f.branch_x_imm(first, Cond::Eq, quote as usize, quoted);
    }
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

    if let Some((_, _, write)) = quoted {
        f.place(write);
    }
    let [first, rest] = text_at(&mut f, len.fixed(), at.fixed());
    f.stp_x(first, rest, out, 0);
    f.str_w_at(row, unusual, unusual_count);
    let more = f.add_x(unusual_count, is_unusual);
    f.set(unusual_count, more);
    let after = f.add_p_imm(out, size_of::<Bytes>());
    f.set(out, after);
    let after = f.add_x_imm(row, 1);
    f.set(row, after);
    f.branch_x(row, Cond::Ne, count, next);
    f.ret(unusual_count.fixed());
    let Some((quote, quoted, write)) = quoted else { return f.finish() };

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
    let is_double = f.compare_x_imm(after, Cond::Eq, quote as usize);
    let is_empty = f.compare_x_imm(to, Cond::Eq, 0);
    let either = f.orr_x(is_double, is_empty);
    f.set(is_unusual, either);
    f.jump(write);
    f.finish()
}

/// For values with this many bytes. Nothing, and nothing in quotes, are both null.
pub fn nulls((width, quote): (usize, Option<u8>)) -> Function {
    super::super::nulls::nulls(width, |f, fields, from, _| {
        let ends = f.ldr_p(fields, offset_of!(Fields, ends));
        let first = f.ldrb(from, 0);
        let is_nothing = f.ldrb_at(ends, first);
        let Some(quote) = quote else { return f.and_x_imm(is_nothing, Mask(BitRange { start: 0, len: 1 })) };
        let start_of_two = f.ldurh(from, 0);
        let two = f.constant::<X>(u16::from_le_bytes([quote; 2]) as u64);
        let is_two = f.compare_x(start_of_two, Cond::Eq, two);
        let after = f.ldrb(from, 2);
        let ends_after = f.ldrb_at(ends, after);
        let is_empty = f.and_x(is_two, ends_after);
        let is_null = f.orr_x(is_nothing, is_empty);
        f.and_x_imm(is_null, Mask(BitRange { start: 0, len: 1 }))
    })
}
