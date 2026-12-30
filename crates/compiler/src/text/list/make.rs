//! Makes new lists: from the values of a row, or from a part of another list.

use super::{END_WIDTH, HAS_NULLS, START, TextVars, entry_width, look::{ListVars, add_entries, bit, first_byte, load}};
use crate::{SHORT_TEXT, Type, decode_text::copy, text::{TextWork, new::NewString, numbers_at}};
use backend::{BitRange, Builder, Cond, Function, Mask, P, Val, Var, X};
use std::mem::offset_of;

const WORD: usize = 8;

/// Up to how many texts have code of their own in [`kernel`].
const FEW: usize = 8;

/// The two numbers of a list that was written to `strings`, given how many bytes it has. If they are all that's needed of it, the next one takes its place.
pub fn finish(f: &mut Builder, header: Val<X>, len: Val<X>, strings: Var<P>) -> [Val<X>; 2] {
    let (first, rest) = (f.add_x_lsl(len, header, 32), f.ldur_x(strings, START));
    let numbers = numbers_at(f, len, first, rest, strings.fixed());
    let (after, longest) = (f.add_p(strings, len), f.constant::<X>(SHORT_TEXT as u64));
    let next = f.select_p(len, Cond::Above, longest, after, strings.fixed());
    f.set(strings, next);
    numbers
}

pub fn header(f: &mut Builder, count: Val<X>, has_nulls: Val<X>) -> Val<X> {
    f.add_x_lsl(count, has_nulls, HAS_NULLS.trailing_zeros() as usize)
}

/// The kernel for `ARRAY[...]`, see [`RowFn`](crate::RowFn). Each row has the values, and then a number for each of them, which is 0 if it's null.
///
/// How many values there are is known, so only the bytes of texts take a different time for each row. A few of these have code of their own each. For more, that would be too much.
pub fn kernel(of: Type, count: usize) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (values, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let strings = f.ldr_p(work, offset_of!(TextWork, strings));
    let strings = f.variable(strings);
    let (width, is_text, done) = (entry_width(of), of.is_text(), f.label());
    let words = count * if is_text { 2 } else { 1 };
    let bits_at = START + count * width;
    f.branch_zero(left, done);

    let next = f.place_here();
    let present = f.add_bytes(values, words * WORD);
    let bits_to = f.add_bytes(strings, bits_at);
    let mut all = f.constant::<X>(1);
    for (number, start) in (0..count).step_by(64).enumerate() {
        let mut bits = f.constant::<X>(0);
        for bit in 0..(count - start).min(64) {
            let is_present = f.ldr_x(present, (start + bit) * WORD);
            all = f.and_x(all, is_present);
            bits = f.add_x_lsl(bits, is_present, bit);
        }
        f.str_x(bits, bits_to, number * WORD);
    }
    let one = f.constant::<X>(1);
    let has_nulls = f.eor_x(all, one);
    let count_value = f.constant::<X>(count as u64);
    let header = header(f, count_value, has_nulls);
    f.str_w(header, strings, 0);
    let bits_len = f.constant::<X>(count.div_ceil(8) as u64);
    let bits_len = f.mul_x(has_nulls, bits_len);
    let start = f.constant::<X>(bits_at as u64);
    let len = f.add_x(start, bits_len);
    let numbers = if is_text {
        let new = NewString::new(f, strings);
        new.skip(f, len);
        let header = f.variable(header);
        let append = |f: &mut Builder, place: Val<P>| {
            let (first, rest) = f.ldp_x(place, 0);
            let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: f.variable(place) };
            new.append_text(f, text);
            f.distance(new.end, strings)
        };
        if count <= FEW {
            for number in 0..count {
                let place = f.add_bytes(values, number * 2 * WORD);
                let end = append(f, place);
                f.str_w(end, strings, START + number * width);
            }
        } else {
            let (first, entries, all) = (f.get(values), f.add_p_imm(strings, START), f.constant::<X>(count as u64));
            let (value, entry, left) = (f.variable(first), f.variable(entries), f.variable(all));
            let next = f.place_here();
            let place = f.get(value);
            let end = append(f, place);
            f.str_w(end, entry, 0);
            for (pointer, by) in [(value, 2 * WORD), (entry, END_WIDTH)] {
                let after = f.add_p_imm(pointer, by);
                f.set(pointer, after);
            }
            let fewer = f.sub_x_imm(left, 1);
            f.set(left, fewer);
            f.branch_not_zero(left, next);
        }
        let len = f.distance(new.end, strings);
        finish(f, header.fixed(), len, strings)
    } else {
        let entries = f.add_p_imm(strings, START);
        for number in 0..count {
            let value = f.ldr_x(values, number * WORD);
            if width == WORD { f.str_x(value, entries, number * width) } else { f.str_w(value, entries, number * width) }
        }
        finish(f, header, len, strings)
    };
    f.stp_x(numbers[0], numbers[1], out, 0);
    let after = f.add_bytes(values, (words + count) * WORD);
    f.set(values, after);
    let after = f.add_p_imm(out, 2 * WORD);
    f.set(out, after);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.place(done);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    builder.finish()
}

/// The most bytes that such a list has without those of its texts.
pub fn size_without_texts(of: Type, count: usize) -> usize {
    START + count * entry_width(of) + count.div_ceil(8)
}

/// The values from one place up to another. This starts new blocks. The new list goes to `strings`, which moves on.
pub fn slice(f: &mut Builder, of: Type, text: TextVars, [from, to]: [Val<X>; 2], strings: Var<P>) -> [Val<X>; 2] {
    let (width, is_text) = (entry_width(of), of.is_text());
    let list = ListVars::new(f, text);
    let zero = f.constant::<X>(0);
    let (from_end, from_start) = (f.add_x(list.count, from), f.sub_x_imm(from, 1));
    let start = f.select_x(from, Cond::Lt, zero, from_end, from_start);
    let start = f.select_x(start, Cond::Gt, zero, start, zero);
    let from_end = f.add_x(list.count, to);
    let from_end = f.add_x_imm(from_end, 1);
    let end = f.select_x(to, Cond::Lt, zero, from_end, to);
    let end = f.select_x(end, Cond::Lt, list.count, end, list.count.fixed());
    let count = f.sub_x(end, start);
    let count = f.select_x(end, Cond::Gt, start, count, zero);
    let (start, count) = (f.variable(start), f.variable(count));
    let done = f.label();
    // An empty list.
    let empty = [START as u64, 0].map(|number| f.constant::<X>(number));
    let result = empty.map(|number| f.variable(number));
    f.branch_zero(count, done);

    // Only if there's a null among these values, the new list has bits for them.
    let zero = f.mov_x_imm(0);
    let has_nulls = f.variable(zero);
    let known = f.label();
    f.branch_zero(list.has_nulls, known);
    let entries = list.entries(f);
    let bits = add_entries(f, entries, list.count.fixed(), width);
    let (bits, at) = (f.variable(bits), f.get(start));
    let at = f.variable(at);
    let last = f.add_x(start, count);
    let last = f.variable(last);
    let next = f.place_here();
    let bit_there = bit(f, bits.fixed(), at.fixed());
    let one = f.constant::<X>(1);
    let is_null = f.eor_x(bit_there, one);
    let any = f.orr_x(has_nulls, is_null);
    f.set(has_nulls, any);
    let after = f.add_x_imm(at, 1);
    f.set(at, after);
    f.branch_x(at, Cond::Below, last, next);
    // The new bits come after the new entries.
    f.branch_zero(has_nulls, known);
    let to = f.add_p_imm(strings, START);
    let to = add_entries(f, to, count.fixed(), width);
    let (to, zero) = (f.variable(to), f.mov_x_imm(0));
    let (number, byte) = (f.variable(zero), f.variable(zero));
    let next = f.place_here();
    let place = f.add_x(start, number);
    let bit_there = bit(f, bits.fixed(), place);
    add_bit(f, to, byte, number, bit_there);
    f.branch_x(number, Cond::Below, count, next);
    f.place(known);

    let header = header(f, count.fixed(), has_nulls.fixed());
    f.str_w(header, strings, 0);
    let header = f.variable(header);
    let (from, to) = (list.entries(f), f.add_p_imm(strings, START));
    let from = add_entries(f, from, start.fixed(), width);
    let first = first_byte(f, count.fixed(), has_nulls.fixed());
    let len = if is_text {
        // All of them move by the same number of bytes.
        let old_first = list.first_byte(f);
        let before = f.sub_p_imm(from, END_WIDTH);
        let before = f.ldr_w(before, 0);
        let zero = f.constant::<X>(0);
        let old_first = f.select_x(start, Cond::Eq, zero, old_first, before);
        let distance = f.sub_x(first, old_first);
        let (old_first, first, distance) = (f.variable(old_first), f.variable(first), f.variable(distance));
        let (from, to, left) = (f.variable(from), f.variable(to), f.get(count));
        let (left, end) = (f.variable(left), f.uninitialized::<X>());
        let next = f.place_here();
        let old_end = load(f, of, from.fixed());
        f.set(end, old_end);
        let new_end = f.add_x(old_end, distance);
        f.str_w(new_end, to, 0);
        for pointer in [from, to] {
            let after = f.add_p_imm(pointer, END_WIDTH);
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, next);
        let (from, to, len) = (f.add_p(list.start, old_first), f.add_p(strings, first), f.sub_x(end, old_first));
        copy(f, from, to, len);
        f.add_x(end, distance)
    } else {
        // Not at the end of the entries, where the bits already are.
        let (bits_len, len) = (f.lsl_x(count, width.ilog2() as usize), f.variable(first));
        copy_exactly(f, from, to, bits_len);
        // `first_byte` is about entries with 4 bytes.
        let more = f.lsl_x(count, width.ilog2() as usize);
        let less = f.lsl_x(count, END_WIDTH.ilog2() as usize);
        let more = f.sub_x(more, less);
        f.add_x(len, more)
    };
    let numbers = finish(f, header.fixed(), len, strings);
    result.iter().zip(numbers).for_each(|(result, number)| f.set(*result, number));
    f.place(done);
    result.map(|number| f.get(number))
}

/// Adds a bit to those that say which values aren't null, given how many there are already, and the byte with the last ones.
pub fn add_bit(f: &mut Builder, bits: Var<P>, byte: Var<X>, number: Var<X>, bit: Val<X>) {
    let in_byte = f.and_x_imm(number, Mask(BitRange { start: 0, len: 3 }));
    let zero = f.constant::<X>(0);
    let before = f.select_x(in_byte, Cond::Eq, zero, zero, byte.fixed());
    let bit = f.lsl_x_by(bit, in_byte);
    let all = f.orr_x(before, bit);
    f.set(byte, all);
    let at = f.lsr_x(number, 3);
    let at = f.add_p(bits, at);
    f.strb(byte, at, 0);
    let after = f.add_x_imm(number, 1);
    f.set(number, after);
}

/// Copies a multiple of 4 bytes, and never writes any others. This starts new blocks.
pub fn copy_exactly(f: &mut Builder, from: Val<P>, to: Val<P>, len: Val<X>) {
    let (from, to, left) = (f.variable(from), f.variable(to), f.variable(len));
    let (few, done) = (f.label(), f.label());
    let next = f.place_here();
    f.branch_x_imm(left, Cond::Below, 16, few);
    let bytes = f.ldr_q(from, 0);
    f.str_q(bytes, to, 0);
    let moved = |f: &mut Builder, by: usize| {
        for pointer in [from, to] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, by);
        f.set(left, fewer);
    };
    moved(f, 16);
    f.jump(next);
    f.place(few);
    f.branch_zero(left, done);
    let bytes = f.ldr_w(from, 0);
    f.str_w(bytes, to, 0);
    moved(f, 4);
    f.jump(few);
    f.place(done);
}
