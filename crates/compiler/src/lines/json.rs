//! Kernels that only JSON needs.

mod escapes;
mod finder;
mod nested;

pub use escapes::{EscapedTexts, UnescapeFn, memory as unescape_memory, unescape};
pub use finder::{JsonFindFn, JsonFinder, JsonLines, JsonSearch, Key};

use super::{Fields, Rows, nibbles};
use backend::{B16, Builder, Cond, Function, X};
use nested::{BLOCK, Block, bits, is, load, skip_nested, skip_string};
use std::{array::from_fn, mem::offset_of};

/// What takes the place of a string's end if there are escaped characters in it. See [`Fields::string_ends`].
const HAS_ESCAPES: usize = 1;

/// See [`Converter::JsonText`](super::Converter::JsonText) and [`Converter::JsonLongText`](super::Converter::JsonLongText).
pub fn texts(are_long: bool) -> Function {
    let (mut rows, at) = Rows::new();
    let f = &mut rows.f;
    let (unusual, search, found, write) = (f.label(), f.label(), f.label(), f.label());
    let places = f.uninitialized::<X>();
    let from = f.add_p_imm(at, 1);
    let (from, to) = (f.variable(from), f.variable(from));
    let first = f.ldrb(at, 0);
    f.branch_x_imm(first, Cond::Ne, b'"' as usize, unusual);
    if are_long {
        let ends = f.ldr_p(rows.fields, offset_of!(Fields, string_ends));
        let end = f.ldr_w_at(ends, rows.row);
        f.branch_zero(end, search);
        f.branch_x_imm(end, Cond::Eq, HAS_ESCAPES, unusual);
        let end = f.add_p(rows.start, end);
        f.set(to, end);
        f.jump(write);
    }

    f.place(search);
    let bytes = load(f, to.fixed());
    // The line ends at a line break at the latest.
    let ends = string_ends(f, bytes);
    let ends = bits(f, ends);
    f.set(places, ends);
    f.branch_not_zero(ends, found);
    let after = f.add_p_imm(to, BLOCK);
    f.set(to, after);
    f.jump(search);
    f.place(found);
    let first = f.trailing_zeros_x(places);
    let end = f.add_p(to, first);
    f.set(to, end);
    let last = f.ldrb(end, 0);
    f.branch_x_imm(last, Cond::Ne, b'"' as usize, unusual);
    f.place(write);
    rows.finish_text(from..to, unusual)
}

/// Where a string can end, or has an escaped character.
fn string_ends(f: &mut Builder, bytes: Block) -> Block {
    let hits = [b'"', b'\\', b'\n'].map(|byte| is(f, bytes, byte));
    hits.into_iter().reduce(|a, b| from_fn(|i| f.orr(a[i], b[i]))).unwrap()
}

/// See [`Converter::JsonRaw`](super::Converter::JsonRaw).
pub fn raw_values() -> Function {
    let (mut rows, at) = Rows::new();
    let f = &mut rows.f;
    let (unusual, nested, string, plain, plain_end, write) = (f.label(), f.label(), f.label(), f.label(), f.label(), f.label());
    let (from, to) = (f.variable(at), f.variable(at));
    // If a line doesn't have the field, the place is the bracket at the start of the first line.
    let place = f.distance(at, rows.start);
    f.branch_zero(place, unusual);
    let before = f.sub_p_imm(at, 1);
    let before = f.ldrb(before, 0);
    f.branch_x_imm(before, Cond::Eq, b'\n' as usize, unusual);
    let first = f.ldrb(at, 0);
    f.branch_x_imm(first, Cond::Eq, b'"' as usize, string);
    let bit = f.constant::<X>((b'[' ^ b'{') as u64);
    let folded = f.orr_x(first, bit);
    f.branch_x_imm(folded, Cond::Eq, b'{' as usize, nested);
    let null = f.constant::<X>(u32::from_le_bytes(*b"null") as u64);
    let word = f.ldur_w(at, 0);
    f.branch_x(word, Cond::Eq, null, unusual);

    let places = f.uninitialized::<X>();
    f.place(plain);
    let bytes = f.ldr_q(to, 0).cast();
    let [comma, bracket, bit, visible] = [b',', b'}', b'[' ^ b'{', b' ' + 1].map(|byte| f.constant::<B16>([byte; 16]));
    let folded = f.orr(bytes, bit);
    let (commas, brackets, spaces) = (f.cmeq_16b(bytes, comma), f.cmeq_16b(folded, bracket), f.cmhi_16b(visible, bytes));
    let ends = f.orr(commas, brackets);
    let ends = f.orr(ends, spaces);
    let ends = nibbles(f, ends);
    f.set(places, ends);
    f.branch_not_zero(ends, plain_end);
    let next = f.add_p_imm(to, 16);
    f.set(to, next);
    f.jump(plain);
    f.place(plain_end);
    let end = f.trailing_zeros_x(places);
    let end = f.lsr_x(end, 2);
    let end = f.add_p(to, end);
    f.set(to, end);
    let len = f.distance(end, from);
    f.branch_zero(len, unusual);
    f.jump(write);

    f.place(string);
    let inside = f.add_p_imm(to, 1);
    f.set(to, inside);
    skip_string(f, to, unusual);
    f.jump(write);
    f.place(nested);
    let inside = f.add_p_imm(to, 1);
    f.set(to, inside);
    skip_nested(f, to, unusual);
    f.place(write);
    rows.finish_text(from..to, unusual)
}

/// For values with this many bytes. A field that's missing is null as well. Its place is 0, see [`JsonLines`].
pub fn nulls(width: usize) -> Function {
    super::nulls::nulls(width, |f, _, from, place| {
        let is_missing = f.compare_x_imm(place, Cond::Eq, 0);
        let null = f.constant::<X>(u32::from_le_bytes(*b"null") as u64);
        let word = f.ldur_w(from, 0);
        let is_word = f.compare_x(word, Cond::Eq, null);
        // What can come after a value in an object.
        let after = f.ldrb(from, 4);
        let is_space = f.compare_x_imm(after, Cond::BelowEq, b' ' as usize);
        let is_comma = f.compare_x_imm(after, Cond::Eq, b',' as usize);
        let is_bracket = f.compare_x_imm(after, Cond::Eq, b'}' as usize);
        let ends = f.orr_x(is_comma, is_bracket);
        let ends = f.orr_x(ends, is_space);
        let is_null = f.and_x(is_word, ends);
        f.orr_x(is_missing, is_null)
    })
}
