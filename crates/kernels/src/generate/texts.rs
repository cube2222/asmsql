//! Texts in generated code: where their bytes are, and writing new ones, one right after the other.

use super::copy::copy;
use backend::{BitRange, Builder, Cond, Mask, P, Val, Var, X};
use extension::SHORT_TEXT;
use std::ops::Range;

/// A string in generated code, as the two numbers of a [`Bytes`](extension::Bytes).
#[derive(Clone, Copy)]
pub struct TextVars {
    pub first: Var<X>,
    pub rest: Var<X>,
    /// Where both are in memory. It must be possible to read [`TEXT_SLACK`](extension::TEXT_SLACK) bytes after them.
    pub place: Var<P>,
}

impl TextVars {
    /// Where its bytes are, also if they are part of the two numbers.
    pub fn start(self, f: &mut Builder) -> Val<P> {
        let len = length(f, self.first);
        let (inside, outside) = (f.add_p_imm(self.place, 4), address(f, self.rest));
        let most = f.constant::<X>(SHORT_TEXT as u64);
        f.select_p(len, Cond::BelowEq, most, inside, outside)
    }
}

/// In bytes, from the first number of a text.
pub fn length(f: &mut Builder, first: Var<X>) -> Val<X> {
    f.and_x_imm(first, Mask(BitRange { start: 0, len: 32 }))
}

/// The address of a string that has one, from its second number.
pub fn address(f: &mut Builder, rest: Var<X>) -> Val<P> {
    let zero = f.constant::<P>(0);
    f.add_p(zero, rest)
}

/// The bits of a short string with each length. The others have to be 0.
static BITS: [[u64; 2]; SHORT_TEXT + 1] = {
    let mut bits = [[u64::MAX; 2]; SHORT_TEXT + 1];
    let mut len = 0;
    while len < SHORT_TEXT {
        let all = (1u128 << (32 + 8 * len)) - 1;
        bits[len] = [all as u64, (all >> 64) as u64];
        len += 1;
    }
    bits
};

/// The memory that [`text_at`] reads apart from the string.
pub fn constants() -> Range<usize> {
    let range = BITS.as_ptr_range();
    range.start as usize..range.end as usize
}

/// The two numbers of the string with this length at an address. This reads at least the first 12 bytes there.
pub fn text_at(f: &mut Builder, len: Val<X>, address: Val<P>) -> [Val<X>; 2] {
    let (start, rest) = (f.ldr_x(address, 0), f.ldur_x(address, 4));
    let first = f.add_x_lsl(len, start, 32);
    numbers_at(f, len, first, rest, address)
}

/// The same, given the length together with the first 4 bytes, and the 8 bytes after them. There's no branch for short
/// strings, because they are often mixed with others.
pub fn numbers_at(f: &mut Builder, len: Val<X>, first: Val<X>, rest: Val<X>, address: Val<P>) -> [Val<X>; 2] {
    let (bits, longest) = (f.constant::<P>(BITS.as_ptr() as u64), f.constant::<X>(SHORT_TEXT as u64));
    let row = f.select_x(len, Cond::Above, longest, longest, len);
    let bits = f.add_p_scaled(bits, row, 4);
    let (first_bits, rest_bits) = f.ldp_x(bits, 0);
    let (first, rest) = (f.and_x(first, first_bits), f.and_x(rest, rest_bits));
    let zero = f.constant::<P>(0);
    let address = f.distance(address, zero);
    [first, f.select_x(len, Cond::Above, longest, address, rest)]
}

/// How much can be written after the last one.
pub const NEW_TEXT_SLACK: usize = 64;

/// One that isn't finished yet.
#[derive(Clone, Copy)]
pub struct NewString {
    /// Where it starts. The next one comes after it.
    strings: Var<P>,
    /// Where it goes on.
    pub end: Var<P>,
}

impl NewString {
    pub fn new(f: &mut Builder, strings: Var<P>) -> NewString {
        let end = f.get(strings);
        NewString { strings, end: f.variable(end) }
    }

    /// Copies some bytes, which are mostly few. This starts new blocks.
    pub fn append(self, f: &mut Builder, from: Val<P>, len: Val<X>) {
        let done = f.label();
        let bytes = f.ldr_q(from, 0);
        f.str_q(bytes, self.end, 0);
        let (from, len, to) = (f.variable(from), f.variable(len), f.get(self.end));
        let to = f.variable(to);
        let after = f.add_p(self.end, len);
        f.set(self.end, after);
        f.branch_x_imm(len, Cond::BelowEq, 16, done);
        let (from, to, left) = (f.add_p_imm(from, 16), f.add_p_imm(to, 16), f.sub_x_imm(len, 16));
        copy(f, from, to, left);
        f.place(done);
    }

    pub fn append_text(self, f: &mut Builder, text: TextVars) {
        let (start, len) = (text.start(f), length(f, text.first));
        self.append(f, start, len);
    }

    /// Goes on after some bytes that were written already.
    pub fn skip(self, f: &mut Builder, bytes: Val<X>) {
        let after = f.add_p(self.end, bytes);
        f.set(self.end, after);
    }

    /// Its two numbers. If it's short, the next one takes its place.
    pub fn finish(self, f: &mut Builder) -> [Val<X>; 2] {
        let len = f.distance(self.end, self.strings);
        let numbers = text_at(f, len, self.strings.fixed());
        let longest = f.constant::<X>(SHORT_TEXT as u64);
        let next = f.select_p(len, Cond::Above, longest, self.end.fixed(), self.strings.fixed());
        f.set(self.strings, next);
        numbers
    }
}
