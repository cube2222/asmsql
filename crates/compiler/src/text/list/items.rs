//! The values of a list one after the other, before anybody knows how many there are. That's what `array_agg` collects: each value becomes a short text, and putting
//! texts together already works. Once a group is complete, its text becomes a list.
//!
//! ```text
//! numbers: the value, and a byte that's 1, or 0 for null. So all of them have the same length
//! others:  how many bytes there are, with 4 bytes, and then these. For null, only the highest bit of the length is set
//! ```

use super::{Item, TextVars, list_of, make::add_bit};
use crate::{ColumnType, Type, text::{TextWork, NewString, length}};
use backend::{BitRange, Builder, Cond, Function, Mask, P, Val, Var, X};
use kernels::generate::lists::{END_WIDTH, HAS_NULLS, START, add_entries, entry_width, finish, first_byte, header};
use std::mem::offset_of;

const WORD: usize = 8;

/// The item for a value. A simple version.
pub fn item(of: Type, value: Option<Item>) -> Vec<u8> {
    match value {
        Some(Item::Bytes(bytes)) => [&(bytes.len() as u32).to_le_bytes()[..], bytes].concat(),
        None if of.is_text() => HAS_NULLS.to_le_bytes().to_vec(),
        value => {
            let number = if let Some(Item::Number(number)) = value { number } else { 0 };
            [&number.to_le_bytes()[..entry_width(of)], &[value.is_some() as u8]].concat()
        }
    }
}

/// The list of all items in a text. A simple version.
pub fn simple_list(of: Type, items: &[u8]) -> Vec<u8> {
    let mut values = vec![];
    if of.is_text() {
        let mut rest = items;
        while let Some((len, after)) = rest.split_first_chunk::<4>() {
            let len = u32::from_le_bytes(*len);
            let (bytes, after) = after.split_at((len & !HAS_NULLS) as usize);
            values.push((len & HAS_NULLS == 0).then_some(Item::Bytes(bytes)));
            rest = after;
        }
    } else {
        for item in items.chunks_exact(entry_width(of) + 1) {
            let (is_there, number) = item.split_last().expect("it isn't empty");
            let number = if let Ok(number) = number.try_into() { i64::from_le_bytes(number) } else { i32::from_le_bytes(number.try_into().expect("it has 4 bytes")) as i64 };
            values.push((*is_there == 1).then_some(Item::Number(number)));
        }
    }
    list_of(of, &values)
}

/// The kernel that makes the items, see [`RowFn`](crate::RowFn). Each row has the value, and then 0 if it's null, or 1.
pub fn kernel(of: Type) -> Function {
    let mut builder = Builder::new();
    let f = &mut builder;
    let (values, left, out, work) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
    let strings = f.ldr_p(work, offset_of!(TextWork, strings));
    let strings = f.variable(strings);
    let words = if of.is_text() { 3 } else { 2 };
    let done = f.label();
    f.branch_zero(left, done);
    let next = f.place_here();
    let numbers = match of.stored() {
        // They always fit into the two numbers of a text.
        ColumnType::Int32 => {
            let (number, is_there) = f.ldp_x(values, 0);
            let len = f.constant::<X>(5);
            [f.add_x_lsl(len, number, 32), is_there]
        }
        ColumnType::Int64 => {
            let (number, is_there) = f.ldp_x(values, 0);
            let len = f.constant::<X>(9);
            let high = f.lsr_x(number, 32);
            [f.add_x_lsl(len, number, 32), f.add_x_lsl(high, is_there, 32)]
        }
        ColumnType::Text => {
            let (first, rest) = f.ldp_x(values, 0);
            let is_there = f.ldr_x(values, 2 * WORD);
            let text = TextVars { first: f.variable(first), rest: f.variable(rest), place: values };
            let one = f.constant::<X>(1);
            let is_null = f.eor_x(is_there, one);
            let len = length(f, text.first);
            let head = f.add_x_lsl(len, is_null, 31);
            f.str_w(head, strings, 0);
            let new = NewString::new(f, strings);
            let four = f.constant::<X>(END_WIDTH as u64);
            new.skip(f, four);
            new.append_text(f, text);
            new.finish(f)
        }
    };
    f.stp_x(numbers[0], numbers[1], out, 0);
    let after = f.add_p_imm(values, words * WORD);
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

/// The most bytes of the list for some items, from how many they have.
pub fn longest(of: Type, len: usize) -> usize {
    let smallest = if of.is_text() { END_WIDTH } else { entry_width(of) + 1 };
    START + len + (len / smallest).div_ceil(8)
}

/// The list of all items in a text. This starts new blocks. It goes to `strings`, which moves on.
pub fn emit(f: &mut Builder, of: Type, items: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (start, len) = (items.start(f), length(f, items.first));
    let end = f.add_p(start, len);
    let (start, end) = (f.variable(start), f.variable(end));
    if of.is_text() { texts(f, start, end, strings) } else { numbers(f, of, start, end, strings) }
}

/// 1 if there's something left.
fn is_before(f: &mut Builder, at: Var<P>, end: Var<P>) -> Val<X> {
    let left = f.distance(end, at);
    f.compare_x_imm(left, Cond::Gt, 0)
}

fn numbers(f: &mut Builder, of: Type, start: Var<P>, end: Var<P>, strings: Var<P>) -> [Val<X>; 2] {
    let width = entry_width(of);
    let to = f.add_p_imm(strings, START);
    let (at, to, zero, one) = (f.get(start), f.variable(to), f.mov_x_imm(0), f.mov_x_imm(1));
    let (at, count, all) = (f.variable(at), f.variable(zero), f.variable(one));
    let (after_values, done) = (f.label(), f.label());
    let is_any = is_before(f, at, end);
    f.branch_zero(is_any, after_values);
    let next = f.place_here();
    let (number, is_there) = (if width == WORD { f.ldr_x(at, 0) } else { f.ldr_w(at, 0) }, f.ldrb(at, width));
    if width == WORD { f.str_x(number, to, 0) } else { f.str_w(number, to, 0) }
    let still = f.and_x(all, is_there);
    f.set(all, still);
    for (pointer, by) in [(at, width + 1), (to, width)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let more = f.add_x_imm(count, 1);
    f.set(count, more);
    let is_any = is_before(f, at, end);
    f.branch_not_zero(is_any, next);
    f.place(after_values);

    let one = f.constant::<X>(1);
    let has_nulls = f.eor_x(all, one);
    let header = header(f, count.fixed(), has_nulls);
    f.str_w(header, strings, 0);
    let header = f.variable(header);
    f.branch_not_zero(all, done);
    // A bit for each of them. The addresses go on after the values.
    let at = { let start = f.get(start); f.add_p_imm(start, width) };
    write_bits(f, at, width + 1, count, to, &mut |f, at| f.ldrb(at, 0));
    f.place(done);
    let len = f.distance(to, strings);
    finish(f, header.fixed(), len, strings)
}

/// Writes the bits that say what isn't null, eight at a time, and moves `to` to the end of them. `load` returns 1 or 0 for the one at an address, and there's at
/// least one.
fn write_bits(f: &mut Builder, first: Val<P>, step: usize, count: Var<X>, to: Var<P>, load: &mut dyn FnMut(&mut Builder, Var<P>) -> Val<X>) {
    let (at, zero, left) = (f.variable(first), f.mov_x_imm(0), f.get(count));
    let (left, byte, number) = (f.variable(left), f.variable(zero), f.variable(zero));
    let (next, same) = (f.place_here(), f.label());
    let bit = load(f, at);
    let bit = f.lsl_x_by(bit, number);
    let all = f.orr_x(byte, bit);
    f.set(byte, all);
    f.strb(byte, to, 0);
    let after = f.add_p_imm(at, step);
    f.set(at, after);
    let more = f.add_x_imm(number, 1);
    f.set(number, more);
    f.branch_x_imm(number, Cond::Below, 8, same);
    let zero = f.constant::<X>(0);
    f.set(number, zero);
    f.set(byte, zero);
    let after = f.add_p_imm(to, 1);
    f.set(to, after);
    f.place(same);
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    // The last byte counts as well if it has any bits.
    let has_more = f.compare_x_imm(number, Cond::Ne, 0);
    let after = f.add_p(to, has_more);
    f.set(to, after);
}

fn texts(f: &mut Builder, start: Var<P>, end: Var<P>, strings: Var<P>) -> [Val<X>; 2] {
    // First, how many there are, and whether any of them is null.
    let (at, zero) = (f.get(start), f.mov_x_imm(0));
    let (at, count, heads) = (f.variable(at), f.variable(zero), f.variable(zero));
    let (counted, done) = (f.label(), f.label());
    let is_any = is_before(f, at, end);
    f.branch_zero(is_any, counted);
    let next = f.place_here();
    let head = f.ldr_w(at, 0);
    let any = f.orr_x(heads, head);
    f.set(heads, any);
    let len = f.and_x_imm(head, Mask(BitRange { start: 0, len: 31 }));
    let after = f.add_p(at, len);
    let after = f.add_p_imm(after, END_WIDTH);
    f.set(at, after);
    let more = f.add_x_imm(count, 1);
    f.set(count, more);
    let is_any = is_before(f, at, end);
    f.branch_not_zero(is_any, next);
    f.place(counted);
    let has_nulls = f.lsr_x(heads, 31);
    let header = header(f, count.fixed(), has_nulls);
    f.str_w(header, strings, 0);
    let (header, has_nulls) = (f.variable(header), f.variable(has_nulls));

    // Then everything goes to its place.
    let first = first_byte(f, count.fixed(), has_nulls.fixed());
    let entry = f.add_p_imm(strings, START);
    let bits = add_entries(f, entry, count.fixed(), END_WIDTH);
    let new = NewString::new(f, strings);
    new.skip(f, first);
    let (at, entry, bits, zero) = (f.get(start), f.variable(entry), f.variable(bits), f.mov_x_imm(0));
    let (at, number, byte) = (f.variable(at), f.variable(zero), f.variable(zero));
    let is_any = is_before(f, at, end);
    f.branch_zero(is_any, done);
    let next = f.place_here();
    let head = f.ldr_w(at, 0);
    let len = f.and_x_imm(head, Mask(BitRange { start: 0, len: 31 }));
    let (head, len) = (f.variable(head), f.variable(len));
    let from = f.add_p_imm(at, END_WIDTH);
    new.append(f, from, len.fixed());
    let text_end = f.distance(new.end, strings);
    f.str_w(text_end, entry, 0);
    let after = f.add_p_imm(entry, END_WIDTH);
    f.set(entry, after);
    let after = f.add_p(at, len);
    let after = f.add_p_imm(after, END_WIDTH);
    f.set(at, after);
    let without = f.label();
    f.branch_zero(has_nulls, without);
    let (one, is_null) = (f.constant::<X>(1), f.lsr_x(head, 31));
    let is_there = f.eor_x(is_null, one);
    add_bit(f, bits, byte, number, is_there);
    f.place(without);
    let is_any = is_before(f, at, end);
    f.branch_not_zero(is_any, next);
    f.place(done);
    let len = f.distance(new.end, strings);
    finish(f, header.fixed(), len, strings)
}
