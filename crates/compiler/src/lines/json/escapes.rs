//! Generates the kernel for strings with escaped characters.
//!
//! It copies 64 bytes at once. If there are backslashes, it goes from one to the next: it writes the character that's meant, and
//! copies everything after it again, to where it belongs now:
//!
//! ```text
//! say \"hi\" to all
//! say \"hi\" to all      copied
//! say "hi\" to all       after the first one
//! say "hi" to all        after the second one
//! ```
//!
//! So how much there is between them doesn't matter, and there's nothing that the CPU would have to guess.

use super::nested::{bits, escapes, is, load};
use crate::text::{Text, text_at};
use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ops::Range};

/// Some strings, and where to put what they stand for.
#[repr(C)]
#[derive(Debug)]
pub struct EscapedTexts {
    /// Where the lines start, and where each string is after that, by row. See [`Fields`](crate::Fields).
    pub start: *const u8,
    pub places: *const u32,
    /// The numbers of the rows to look at. Afterwards, those that are left: they aren't strings, or broken.
    pub rows: *mut u32,
    /// Free memory for characters, and what's still free afterwards. It has to be [`LINES_SLACK`](crate::LINES_SLACK) bytes
    /// larger than all of the strings.
    pub to: *mut u8,
    /// Where to write the strings, by row.
    pub texts: *mut Text,
}

/// Also takes how many rows there are, which is at least one. Returns how many are left.
pub type UnescapeFn = unsafe extern "C" fn(*mut EscapedTexts, usize) -> u64;

/// What a character stands for after a backslash. 0 if it's a `u`, or isn't valid.
static CHARACTERS: [u8; 256] = {
    let mut table = [0; 256];
    let pairs = [(b'n', b'\n'), (b't', b'\t'), (b'r', b'\r'), (b'b', 8), (b'f', 12), (b'"', b'"'), (b'\\', b'\\'), (b'/', b'/')];
    let mut i = 0;
    while i < pairs.len() {
        table[pairs[i].0 as usize] = pairs[i].1;
        i += 1;
    }
    table
};

/// What a digit in base 16 stands for, or [`NO_DIGIT`].
static DIGITS: [u8; 256] = {
    let mut table = [NO_DIGIT; 256];
    let mut i = 0;
    while i < 16 {
        table[b"0123456789abcdef"[i] as usize] = i as u8;
        table[b"0123456789ABCDEF"[i] as usize] = i as u8;
        i += 1;
    }
    table
};

const NO_DIGIT: u8 = 0x80;

/// The memory that the kernel reads apart from what it gets as arguments.
pub fn memory() -> [Range<usize>; 2] {
    [&CHARACTERS, &DIGITS].map(|table| table.as_ptr() as usize..table.as_ptr() as usize + table.len())
}

/// Copies 64 bytes.
fn copy(f: &mut Builder, from: Val<P>, to: Val<P>) {
    for offset in [0, 32] {
        let (a, b) = f.ldp_q(from, offset);
        f.stp_q(a, b, to, offset);
    }
}

/// The number that four digits stand for. If one of them isn't valid, it's at least `1 << 16`.
fn number(f: &mut Builder, at: Val<P>) -> Val<X> {
    let table = f.constant::<P>(DIGITS.as_ptr() as u64);
    let digits: [Val<X>; 4] = from_fn(|i| {
        let digit = f.ldrb(at, i);
        f.ldrb_at(table, digit)
    });
    let number = digits.into_iter().reduce(|number, digit| f.add_x_lsl(digit, number, 4)).unwrap();
    // The bits of invalid ones can be lost in the sum.
    let all = digits.into_iter().reduce(|a, b| f.orr_x(a, b)).unwrap();
    let invalid = f.and_x_imm(all, Mask(BitRange { start: 7, len: 1 }));
    f.add_x_lsl(number, invalid, 16)
}

/// Six bits of a character, as a byte that comes after the first one, moved to that place.
fn part(f: &mut Builder, char: Val<X>, start: u32, byte: usize) -> Val<X> {
    let bits = f.ubfx_x(char, BitRange { start, len: 6 });
    let mark = f.constant::<X>(0x80);
    let part = f.orr_x(bits, mark);
    f.lsl_x(part, 8 * byte)
}

struct Code {
    f: Builder,
    /// Where the current 64 bytes start.
    at: Var<P>,
    /// How many of them are done.
    done: Var<X>,
    /// Where to write what comes next.
    to: Var<P>,
    /// The backslashes that aren't done yet, except those that are escaped themselves.
    slashes: Var<X>,
    next_slash: Label,
    unusual: Label,
}

impl Code {
    /// Writes a character with up to four bytes, and copies what comes after it. `taken` is how many bytes stand for it.
    fn write(&mut self, bytes: Val<X>, len: Val<X>, slash: Val<X>, taken: usize) {
        let f = &mut self.f;
        f.str_w(bytes, self.to, 0);
        let to = f.add_p(self.to, len);
        f.set(self.to, to);
        let done = f.add_x_imm(slash, taken);
        f.set(self.done, done);
        let from = f.add_p(self.at, done);
        copy(f, from, to);
        f.jump(self.next_slash);
    }

    /// Goes from one backslash to the next.
    fn slashes(&mut self, end: Label) {
        let [special, common, half, replace] = from_fn(|_| self.f.label());
        let [slash, char]: [Var<X>; 2] = from_fn(|_| self.f.uninitialized());
        let f = &mut self.f;
        f.place(self.next_slash);
        f.branch_zero(self.slashes, end);
        let next = f.trailing_zeros_x(self.slashes);
        f.set(slash, next);
        let others = f.sub_x_imm(self.slashes, 1);
        let others = f.and_x(self.slashes, others);
        f.set(self.slashes, others);
        let copied = f.sub_x(next, self.done);
        let to = f.add_p(self.to, copied);
        f.set(self.to, to);
        let place = f.add_p(self.at, next);
        let kind = f.ldrb(place, 1);
        let table = f.constant::<P>(CHARACTERS.as_ptr() as u64);
        let simple = f.ldrb_at(table, kind);
        f.branch_zero(simple, special);
        let one = f.constant::<X>(1);
        self.write(simple, one, next, 2);

        let f = &mut self.f;
        f.place(special);
        let place = f.add_p(self.at, slash);
        let kind = f.ldrb(place, 1);
        f.branch_x_imm(kind, Cond::Ne, b'u' as usize, self.unusual);
        let digits = f.add_p_imm(place, 2);
        let code = number(f, digits);
        f.set(char, code);
        let block = f.lsr_x(code, 11);
        f.branch_x_imm(block, Cond::AboveEq, 0xd800 >> 11, half);
        f.place(common);
        let here = f.get(slash);
        let (bytes, len) = encode(f, char.fixed());
        self.write(bytes, len, here, 6);

        // Either half of a character that takes two of them, or one of the last ones, or not a number.
        let f = &mut self.f;
        f.place(half);
        let largest = f.constant::<X>(0xffff);
        f.branch_x(char, Cond::Above, largest, self.unusual);
        let last = f.constant::<X>(0xe000);
        f.branch_x(char, Cond::AboveEq, last, common);
        // The first one has to be the high half, and the second one the low one.
        let place = f.add_p(self.at, slash);
        let second = f.ldurh(place, 6);
        let mark = f.constant::<X>(u16::from_le_bytes(*b"\\u") as u64);
        f.branch_x(second, Cond::Ne, mark, replace);
        let digits = f.add_p_imm(place, 8);
        let low = number(f, digits);
        let (high_kind, low_kind) = (f.lsr_x(char, 10), f.lsr_x(low, 10));
        f.branch_x_imm(high_kind, Cond::Ne, 0xd800 >> 10, replace);
        f.branch_x_imm(low_kind, Cond::Ne, 0xdc00 >> 10, replace);
        let (high, low) = (f.ubfx_x(char, BitRange { start: 0, len: 10 }), f.ubfx_x(low, BitRange { start: 0, len: 10 }));
        let whole = f.add_x_lsl(low, high, 10);
        let first = f.constant::<X>(0x10000);
        let whole = f.add_x(whole, first);
        let (start, mark) = (f.lsr_x(whole, 18), f.constant::<X>(0xf0));
        let mut bytes = f.orr_x(start, mark);
        for (byte, start) in [(1, 12), (2, 6), (3, 0)] {
            let part = part(f, whole, start, byte);
            bytes = f.orr_x(bytes, part);
        }
        // The second one has a backslash as well, but it can be in the next 64 bytes.
        let others = f.sub_or_zero_x(self.slashes, one);
        let others = f.and_x(self.slashes, others);
        f.set(self.slashes, others);
        let (len, here) = (f.constant::<X>(4), f.get(slash));
        self.write(bytes, len, here, 12);

        let f = &mut self.f;
        f.place(replace);
        let bytes = f.constant::<X>(u32::from_le_bytes([0xef, 0xbf, 0xbd, 0]) as u64);
        let (len, here) = (f.constant::<X>(3), f.get(slash));
        self.write(bytes, len, here, 6);
    }
}

/// A character below `1 << 16` in UTF-8, and how many bytes that takes.
fn encode(f: &mut Builder, char: Val<X>) -> (Val<X>, Val<X>) {
    let last = part(f, char, 0, 1);
    let (start, mark) = (f.lsr_x(char, 6), f.constant::<X>(0xc0));
    let two = f.orr_x(start, mark);
    let two = f.orr_x(two, last);
    let (start, mark) = (f.lsr_x(char, 12), f.constant::<X>(0xe0));
    let three = f.orr_x(start, mark);
    let middle = part(f, char, 6, 1);
    let three = f.orr_x(three, middle);
    let three = f.add_x_lsl(three, last, 8);
    let (first_two, first_three) = (f.constant::<X>(0x80), f.constant::<X>(0x800));
    let bytes = f.select_x(char, Cond::Below, first_three, two, three);
    let bytes = f.select_x(char, Cond::Below, first_two, char, bytes);
    let (more, even_more) = (f.compare_x(char, Cond::AboveEq, first_two), f.compare_x(char, Cond::AboveEq, first_three));
    let len = f.add_x_imm(more, 1);
    (bytes, f.add_x(len, even_more))
}

/// See [`UnescapeFn`].
pub fn unescape() -> Function {
    let mut f = Builder::new();
    let (arguments, count) = (f.parameter::<P>(), f.parameter::<X>());
    let offsets = [offset_of!(EscapedTexts, start), offset_of!(EscapedTexts, places), offset_of!(EscapedTexts, rows), offset_of!(EscapedTexts, to), offset_of!(EscapedTexts, texts)];
    let [start, places, rows, to, texts] = offsets.map(|offset| {
        let pointer = f.ldr_p(arguments, offset);
        f.variable(pointer)
    });
    let zero = f.mov_x_imm(0);
    // How many rows were looked at, and how many of them are left.
    let (next, left) = (f.variable(zero), f.variable(zero));
    let [row, done, slashes, ends]: [Var<X>; 4] = from_fn(|_| f.uninitialized());
    let (at, text): (Var<P>, Var<P>) = (f.uninitialized(), f.uninitialized());
    let [next_block, has_slashes, last, next_slash, end_of_slashes, unusual, advance] = from_fn(|_| f.label());

    let next_row = f.place_here();
    let number = f.ldr_w_at(rows, next);
    f.set(row, number);
    let place = f.ldr_w_at(places, number);
    let place = f.add_p(start, place);
    let first = f.ldrb(place, 0);
    let from = f.add_p_imm(place, 1);
    f.set(at, from);
    f.set(text, to.fixed());
    f.branch_x_imm(first, Cond::Ne, b'"' as usize, unusual);

    f.place(next_block);
    let bytes = load(&mut f, at.fixed());
    let [a, b, c, d] = bytes;
    f.stp_q(a, b, to, 0);
    f.stp_q(c, d, to, 32);
    let backslashes = is(&mut f, bytes, b'\\');
    let (quotes, breaks) = (is(&mut f, bytes, b'"'), is(&mut f, bytes, b'\n'));
    // The line ends with a line break at the latest, so this never goes further.
    let hits: [Val<B16>; 4] = from_fn(|i| f.orr(quotes[i], breaks[i]));
    let all_ends = bits(&mut f, hits);
    f.set(ends, all_ends);
    let backslashes = bits(&mut f, backslashes);
    f.set(slashes, backslashes);
    let zero = f.constant::<X>(0);
    f.set(done, zero);
    f.branch_not_zero(backslashes, has_slashes);
    f.branch_not_zero(all_ends, last);
    let from = f.add_p_imm(at, 64);
    f.set(at, from);
    let next_to = f.add_p_imm(to, 64);
    f.set(to, next_to);
    f.jump(next_block);

    f.place(has_slashes);
    let zero = f.constant::<X>(0);
    let escapes = escapes(&mut f, slashes.fixed());
    let escaped = f.lsl_x(escapes, 1);
    let real = f.bic_x(ends, escaped);
    // Everything before the first end, or all of it.
    let negative = f.sub_x(zero, real);
    let first = f.and_x(real, negative);
    let before = f.sub_x_imm(first, 1);
    let escapes = f.and_x(escapes, before);
    f.set(slashes, escapes);
    f.set(ends, real);
    let mut code = Code { f, at, done, to, slashes, next_slash, unusual };
    code.slashes(end_of_slashes);

    let mut f = code.f;
    f.place(end_of_slashes);
    f.branch_not_zero(ends, last);
    // Usually, the next 64 bytes start right after these. They can be loaded before the CPU knows what's in these.
    let is_apart = f.label();
    f.branch_x_imm(done, Cond::Above, 64, is_apart);
    let from = f.add_p_imm(at, 64);
    f.set(at, from);
    let all = f.constant::<X>(64);
    let copied = f.sub_x(all, done);
    let next_to = f.add_p(to, copied);
    f.set(to, next_to);
    f.jump(next_block);
    // The last escaped character reaches into them.
    f.place(is_apart);
    let from = f.add_p(at, done);
    f.set(at, from);
    f.jump(next_block);

    f.place(last);
    let end = f.trailing_zeros_x(ends);
    let copied = f.sub_x(end, done);
    let next_to = f.add_p(to, copied);
    f.set(to, next_to);
    let from = f.add_p(at, end);
    f.set(at, from);

    let end = f.ldrb(at, 0);
    f.branch_x_imm(end, Cond::Ne, b'"' as usize, unusual);
    let size = f.distance(to, text);
    let [first, rest] = text_at(&mut f, size, text.fixed());
    let value = f.add_p_scaled(texts, row, 4);
    f.stp_x(first, rest, value, 0);

    f.place(advance);
    let more = f.add_x_imm(next, 1);
    f.set(next, more);
    f.branch_x(next, Cond::Ne, count, next_row);
    f.str_p(to, arguments, offset_of!(EscapedTexts, to));
    let result = f.get(left);
    f.ret(result);

    f.place(unusual);
    f.set(to, text.fixed());
    f.str_w_at(row, rows, left);
    let more = f.add_x_imm(left, 1);
    f.set(left, more);
    f.jump(advance);
    f.finish()
}
