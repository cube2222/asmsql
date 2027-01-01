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
//!
//! If there are many, such as in JSON within a string, another version does the same for all of them at once: it replaces every
//! character after a backslash, and then moves 8 bytes at a time together with a table. Whatever isn't simple goes to the first
//! version.

use super::{
    branch_unless_end,
    tokens::{BLOCK, Block, bits, escapes, is, load},
};
use crate::generate::texts::text_at;
use extension::Bytes;
use backend::{B16, BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of, ops::Range};

/// Some strings, and where to put what they stand for.
#[repr(C)]
#[derive(Debug)]
pub struct EscapedTexts {
    /// Where the lines start, and where each string is after that, by row. See [`Fields`](crate::generate::lines::Fields).
    pub start: *const u8,
    pub places: *const u32,
    /// What can come after a string, see [`Fields::ends`](crate::generate::lines::Fields::ends).
    pub ends: *const [u8; 256],
    /// The numbers of the rows to look at. Afterwards, those that are left: they aren't strings, or broken.
    pub rows: *mut u32,
    /// Free memory for characters, and what's still free afterwards. It has to be [`LINES_SLACK`](crate::generate::lines::LINES_SLACK) bytes
    /// larger than all of the strings.
    pub to: *mut u8,
    /// Where to write the strings, by row.
    pub texts: *mut Bytes,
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

/// The places of the bytes to keep, given a bit for each of 8, and how many there are.
static KEPT: [[u8; 8]; 256] = {
    let mut table = [[0; 8]; 256];
    let mut bits = 0;
    while bits < 256 {
        let (mut i, mut len) = (0, 0);
        while i < 8 {
            if bits >> i & 1 == 1 {
                table[bits][len] = i as u8;
                len += 1;
            }
            i += 1;
        }
        bits += 1;
    }
    table
};
static COUNTS: [u8; 256] = {
    let mut table = [0; 256];
    let mut bits = 0;
    while bits < 256 {
        table[bits] = (bits as u8).count_ones() as u8;
        bits += 1;
    }
    table
};

/// Multiplying the simple characters by this gives each of them other high bits, which are their place in [`simple`].
const SPREAD: u8 = 7;

/// The simple characters that can come after a backslash, and what they stand for.
fn simple() -> [[u8; 16]; 2] {
    let (mut from, mut to) = ([0; 16], [0; 16]);
    for (byte, char) in CHARACTERS.iter().enumerate().filter(|(_, char)| **char != 0) {
        let place = (byte as u8).wrapping_mul(SPREAD) as usize >> 4;
        (from[place], to[place]) = (byte as u8, *char);
    }
    [from, to]
}

/// The memory that the kernels read apart from what they get as arguments.
pub fn memory() -> [Range<usize>; 4] {
    fn range<T>(table: &'static [T]) -> Range<usize> {
        let range = table.as_ptr_range();
        range.start as usize..range.end as usize
    }
    [range(&CHARACTERS), range(&DIGITS), range(&KEPT), range(&COUNTS)]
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

struct Code<'a> {
    f: &'a mut Builder,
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

impl Code<'_> {
    /// Writes a character with up to four bytes, and copies what comes after it. `taken` is how many bytes stand for it.
    fn write(&mut self, bytes: Val<X>, len: Val<X>, slash: Val<X>, taken: usize) {
        let f = &mut *self.f;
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
        let f = &mut *self.f;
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

        let f = &mut *self.f;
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
        let f = &mut *self.f;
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

        let f = &mut *self.f;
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

/// Which bytes come before the first one of these. All of them if there is none.
fn before_first(f: &mut Builder, places: Val<X>) -> Val<X> {
    let zero = f.constant::<X>(0);
    let negative = f.sub_x(zero, places);
    let first = f.and_x(places, negative);
    f.sub_x_imm(first, 1)
}

/// All bits of a byte are set if its bit is.
fn bytes_of(f: &mut Builder, places: Val<X>) -> Block {
    let places: Val<B16> = f.fmov_d_x(places).cast();
    let bits = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
    from_fn(|i| {
        let from = f.constant::<B16>(from_fn(|byte| (2 * i + byte / 8) as u8));
        let all = f.tbl_16b(places, from);
        f.cmtst_16b(all, bits)
    })
}

/// Replaces all escaped characters in 64 bytes, and leaves out their backslashes. `carry` is 1 if the first byte is escaped. Goes to
/// `special` without changing anything if one of them isn't simple, and to `last` if the string ends here.
fn replace_all(f: &mut Builder, [at, to]: [Var<P>; 2], [carry, done, ends]: [Var<X>; 3], special: Label, last: Label) {
    let bytes = load(f, at.fixed());
    let (slashes, quotes, breaks) = (is(f, bytes, b'\\'), is(f, bytes, b'"'), is(f, bytes, b'\n'));
    let slashes = bits(f, slashes);
    let slashes = f.bic_x(slashes, carry);
    let escapes = escapes(f, slashes);
    let escaped = f.lsl_x(escapes, 1);
    let escaped = f.orr_x(escaped, carry);
    let hits: Block = from_fn(|i| f.orr(quotes[i], breaks[i]));
    let hits = bits(f, hits);
    let real = f.bic_x(hits, escaped);
    let before = before_first(f, real);
    let escaped = f.and_x(escaped, before);
    let is_escaped = bytes_of(f, escaped);

    let [spread, from, chars] = [[SPREAD; 16], simple()[0], simple()[1]].map(|table| f.constant::<B16>(table));
    let mut replaced = bytes;
    let mut special_ones: Option<Val<B16>> = None;
    for i in 0..bytes.len() {
        let place = f.mul_16b(bytes[i], spread);
        let place = f.ushr_16b(place, 4);
        let (simple, char) = (f.tbl_16b(from, place), f.tbl_16b(chars, place));
        let is_simple = f.cmeq_16b(simple, bytes[i]);
        let others = f.bic_q(is_escaped[i], is_simple).cast();
        special_ones = Some(special_ones.map_or(others, |all| f.orr(all, others)));
        replaced[i] = f.select(is_escaped[i], char, bytes[i]);
    }
    let special_ones = f.addp_d(special_ones.expect("there are several vectors").cast());
    let special_ones = f.fmov_x_d(special_ones);
    f.branch_not_zero(special_ones, special);

    let kept = f.bic_x(before, escapes);
    let (tables, counts) = (f.constant::<P>(KEPT.as_ptr() as u64), f.constant::<P>(COUNTS.as_ptr() as u64));
    let mut next = f.get(to);
    for i in 0..BLOCK / 8 {
        let kept = f.ubfx_x(kept, BitRange { start: 8 * i as u32, len: 8 });
        let half = if i % 2 == 0 { replaced[i / 2] } else { f.ext_16b(replaced[i / 2], replaced[i / 2], 8) };
        let places = f.ldr_d_at(tables, kept);
        let together = f.tbl_16b(half, places.cast());
        f.str_d(together.cast(), next, 0);
        let count = f.ldrb_at(counts, kept);
        next = f.add_p(next, count);
    }
    f.set(to, next);
    let next_carry = f.lsr_x(escapes, 63);
    f.set(carry, next_carry);
    // Everything before the end is done.
    let end = f.trailing_zeros_x(real);
    f.set(done, end);
    f.set(ends, real);
    f.branch_not_zero(real, last);
    let next = f.add_p_imm(at, BLOCK);
    f.set(at, next);
}

/// Copies a string, and replaces its escaped characters by what they stand for. `at` is behind its first quote, and ends up at the
/// last one, or at a line break if that comes first. One of them has to come. `to` is where the characters go, and ends up behind them.
/// There has to be room for another 64 bytes, both to read and to write. Jumps to `unusual` if something isn't valid. This starts new
/// blocks.
///
/// There's one version for few escaped characters, and one for many of them.
pub fn unescape_string(f: &mut Builder, has_many: bool, at: Var<P>, to: Var<P>, unusual: Label) {
    let [done, slashes, ends]: [Var<X>; 3] = from_fn(|_| f.uninitialized());
    let [next_block, has_slashes, last, next_slash, end_of_slashes] = from_fn(|_| f.label());
    let mut go_on = next_block;
    if has_many {
        let special = f.label();
        let zero = f.constant::<X>(0);
        let carry = f.variable(zero);
        go_on = f.place_here();
        replace_all(f, [at, to], [carry, done, ends], special, last);
        f.jump(go_on);
        // The first version looks at these 64 bytes, starting with the backslash if it's in the ones before.
        f.place(special);
        let from = f.sub_p(at, carry);
        f.set(at, from);
        let zero = f.constant::<X>(0);
        f.set(carry, zero);
    }
    f.place(next_block);
    let bytes = load(f, at.fixed());
    let [a, b, c, d] = bytes;
    f.stp_q(a, b, to, 0);
    f.stp_q(c, d, to, 32);
    let backslashes = is(f, bytes, b'\\');
    let (quotes, breaks) = (is(f, bytes, b'"'), is(f, bytes, b'\n'));
    // The line ends with a line break at the latest, so this never goes further.
    let hits: [Val<B16>; 4] = from_fn(|i| f.orr(quotes[i], breaks[i]));
    let all_ends = bits(f, hits);
    f.set(ends, all_ends);
    let backslashes = bits(f, backslashes);
    f.set(slashes, backslashes);
    let zero = f.constant::<X>(0);
    f.set(done, zero);
    f.branch_not_zero(backslashes, has_slashes);
    f.branch_not_zero(all_ends, last);
    let from = f.add_p_imm(at, 64);
    f.set(at, from);
    let next_to = f.add_p_imm(to, 64);
    f.set(to, next_to);
    f.jump(go_on);

    f.place(has_slashes);
    let escapes = escapes(f, slashes.fixed());
    let escaped = f.lsl_x(escapes, 1);
    let real = f.bic_x(ends, escaped);
    let before = before_first(f, real);
    let escapes = f.and_x(escapes, before);
    f.set(slashes, escapes);
    f.set(ends, real);
    Code { f, at, done, to, slashes, next_slash, unusual }.slashes(end_of_slashes);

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
    f.jump(go_on);
    // The last escaped character reaches into them.
    f.place(is_apart);
    let from = f.add_p(at, done);
    f.set(at, from);
    f.jump(go_on);

    f.place(last);
    let end = f.trailing_zeros_x(ends);
    let copied = f.sub_x(end, done);
    let next_to = f.add_p(to, copied);
    f.set(to, next_to);
    let from = f.add_p(at, end);
    f.set(at, from);
}

/// See [`UnescapeFn`], and [`unescape_string`] for the two versions.
pub fn unescape(has_many: bool) -> Function {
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
    let row = f.uninitialized::<X>();
    let (at, text): (Var<P>, Var<P>) = (f.uninitialized(), f.uninitialized());
    let [unusual, advance] = from_fn(|_| f.label());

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
    unescape_string(&mut f, has_many, at, to, unusual);

    let end = f.ldrb(at, 0);
    f.branch_x_imm(end, Cond::Ne, b'"' as usize, unusual);
    let (after, ends) = (f.ldrb(at, 1), f.ldr_p(arguments, offset_of!(EscapedTexts, ends)));
    branch_unless_end(&mut f, ends, after, unusual);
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
    f.str_w_at(row, rows, left);
    let more = f.add_x_imm(left, 1);
    f.set(left, more);
    f.jump(advance);
    f.finish()
}

/// A text as it's written in a string, without the quotes.
pub fn escaped(text: &[u8]) -> Vec<u8> {
    text.iter().flat_map(|byte| escape(*byte).unwrap_or_else(|| vec![*byte])).collect()
}

/// `None` if the byte stays as it is.
pub fn escape(byte: u8) -> Option<Vec<u8>> {
    let short = match byte {
        b'"' | b'\\' => byte,
        b'\n' => b'n',
        b'\r' => b'r',
        b'\t' => b't',
        8 => b'b',
        12 => b'f',
        ..b' ' => return Some(format!("\\u{byte:04x}").into_bytes()),
        _ => return None,
    };
    Some(vec![b'\\', short])
}
