//! `encode` and `decode`: the bytes of a text as base64 or as hexadecimal digits, and back.
//!
//! In base64, each character stands for 6 bits. So 12 bytes become 16 characters, which is what a vector holds:
//!
//! ```text
//! "Man" → 010011 010110 000101 101110 → T W F u
//! "Ma"  → 010011 010110 000100        → T W E =
//! ```
//!
//! Going back, each character is looked up in a table that also says if it's none of those. Whether a text is right is a [condition of its own](is_encoded), so whoever decodes one
//! can make an error of that first.
//!
//! [RFC 4648](https://www.rfc-editor.org/rfc/rfc4648)

use super::{TextVars, WorkSize, length, new::NEW_TEXT_SLACK, text_at};
use crate::generate::first_bytes;
use backend::{B16, BitRange, Builder, Cond, D2, Label, Mask, P, Q, S4, Val, Var, X};
use std::{array::from_fn, ops::Range};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Encoding {
    /// With `=` at the end, so that the number of characters is always a multiple of 4. There are no line breaks.
    Base64,
    /// In lowercase, but they can be read in both.
    Hex,
}

const BASE64: [u8; 64] = *b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const HEX: [u8; 16] = *b"0123456789abcdef";

/// In place of the number of a character that doesn't stand for any.
const INVALID: u8 = 0x80;

/// The number of each character of ASCII.
static BASE64_NUMBERS: [u8; 128] = numbers(&BASE64);
static HEX_NUMBERS: [u8; 128] = numbers(&HEX);
static BASE64_CHARACTERS: [u8; 64] = BASE64;

const fn numbers(characters: &[u8]) -> [u8; 128] {
    let mut numbers = [INVALID; 128];
    let mut number = 0;
    while number < characters.len() {
        numbers[characters[number] as usize] = number as u8;
        if characters.len() == 16 {
            numbers[characters[number].to_ascii_uppercase() as usize] = number as u8;
        }
        number += 1;
    }
    numbers
}

impl Encoding {
    pub fn new(name: &str) -> Option<Encoding> {
        match &name.to_lowercase()[..] {
            "base64" | "base64pad" => Some(Encoding::Base64),
            "hex" => Some(Encoding::Hex),
            _ => None,
        }
    }

    fn numbers(self) -> &'static [u8; 128] {
        if self == Encoding::Base64 { &BASE64_NUMBERS } else { &HEX_NUMBERS }
    }

    pub fn memory(self) -> Vec<Range<usize>> {
        [&self.numbers()[..], &BASE64_CHARACTERS[..]].map(|table| table.as_ptr() as usize..table.as_ptr() as usize + table.len()).to_vec()
    }

    pub fn encoded_size(self, lens: impl Iterator<Item = usize>) -> WorkSize {
        let len = |len: usize| if self == Encoding::Base64 { len.div_ceil(3) * 4 } else { 2 * len };
        WorkSize { strings: lens.map(len).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() }
    }

    pub fn decoded_size(self, lens: impl Iterator<Item = usize>) -> WorkSize {
        WorkSize { strings: lens.sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() }
    }

    // ---- Simple versions, for tests and constants ----

    pub fn simple_encode(self, text: &[u8]) -> Vec<u8> {
        match self {
            Encoding::Hex => text.iter().flat_map(|byte| [HEX[*byte as usize >> 4], HEX[*byte as usize & 15]]).collect(),
            Encoding::Base64 => text.chunks(3).flat_map(|some| {
                let bits = (0..3).fold(0, |bits, i| bits << 8 | some.get(i).copied().unwrap_or(0) as usize);
                from_fn::<u8, 4, _>(|i| if i <= some.len() { BASE64[bits >> (18 - 6 * i) & 63] } else { b'=' })
            }).collect(),
        }
    }

    /// If the text isn't right, this can be anything.
    pub fn simple_decode(self, text: &[u8]) -> Vec<u8> {
        let number = |character: u8| self.numbers().get(character as usize).copied().unwrap_or(INVALID) as u32 & 63;
        match self {
            Encoding::Hex => text.as_chunks().0.iter().map(|[high, low]| (number(*high) << 4 | number(*low)) as u8).collect(),
            Encoding::Base64 => {
                let len = text.len() / 4 * 3 - text.iter().rev().take(2).take_while(|character| **character == b'=').count().min(text.len());
                let bytes = text.as_chunks::<4>().0.iter().flat_map(|some| some.iter().fold(0, |bits, character| bits << 6 | number(*character)).to_be_bytes()[1..].to_vec());
                bytes.take(len).collect()
            }
        }
    }

    pub fn simple_is_encoded(self, text: &[u8]) -> bool {
        let (each, most) = if self == Encoding::Base64 { (4, 2) } else { (2, 0) };
        let end = text.iter().rev().take(most).take_while(|character| **character == b'=').count();
        text.len().is_multiple_of(each) && text[..text.len() - end].iter().all(|character| self.numbers().get(*character as usize).is_some_and(|number| *number != INVALID))
    }

    // ---- Generated code. All of it is for a single string, and starts new blocks. New strings go to `strings`, which moves on ----

    pub fn encode(self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        let (each_from, each_to) = if self == Encoding::Base64 { (12, 16) } else { (16, 32) };
        let len = length(f, text.first);
        let new_len = if self == Encoding::Base64 {
            let more = f.add_x_imm(len, 2);
            // The same as dividing by 3.
            let third = f.constant::<X>(u64::MAX / 3 + 1);
            let groups = f.umulh_x(more, third);
            f.lsl_x(groups, 2)
        } else {
            f.lsl_x(len, 1)
        };
        let (len, new_len) = (f.variable(len), f.variable(new_len));
        let start = text.start(f);
        let (from, to) = (f.variable(start), f.get(strings));
        let (to, left) = (f.variable(to), f.get(len));
        let left = f.variable(left);
        let last = f.label();
        let next = f.place_here();
        f.branch_x_imm(left, Cond::BelowEq, each_from, last);
        let bytes = f.ldr_q(from, 0);
        self.write_encoded(f, bytes.cast(), to);
        for (pointer, by) in [(from, each_from), (to, each_to)] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, each_from);
        f.set(left, fewer);
        f.jump(next);

        // What's missing in the last group counts as 0.
        f.place(last);
        let bytes = f.ldr_q(from, 0);
        let [inside] = first_bytes(f, left);
        let bytes = f.and::<B16>(bytes.cast(), inside.cast());
        self.write_encoded(f, bytes, to);
        if self == Encoding::Base64 {
            // Up to two characters at the end only have bits of missing bytes.
            let (sixes, three) = (f.lsr_x(new_len, 2), f.constant::<X>(3));
            let there = f.mul_x(sixes, three);
            let missing = f.sub_x(there, len);
            let missing = f.variable(missing);
            let done = f.label();
            let end = f.add_p(strings, new_len);
            let end = f.variable(end);
            f.branch_zero(missing, done);
            let equals = f.mov_x_imm(b'=' as usize);
            let place = f.sub_p_imm(end, 1);
            f.strb(equals, place, 0);
            f.branch_x_imm(missing, Cond::Eq, 1, done);
            let place = f.sub_p_imm(end, 2);
            f.strb(equals, place, 0);
            f.place(done);
        }
        finish(f, new_len, strings)
    }

    /// 16 characters for the first 12 bytes, or 32 for all of them.
    fn write_encoded(self, f: &mut Builder, bytes: Val<B16>, to: Var<P>) {
        if self == Encoding::Hex {
            let (digits, low_bits) = (f.constant::<B16>(HEX), f.constant::<B16>([0x0f; 16]));
            let halves = [f.ushr_16b(bytes, 4), f.and::<B16>(bytes, low_bits)];
            let [first, second] = halves.map(|half| f.tbl_16b(digits, half));
            let both = [f.zip1_16b(first, second), f.zip2_16b(first, second)];
            both.into_iter().enumerate().for_each(|(half, both)| f.str_q(both.cast::<Q>(), to, 16 * half));
            return;
        }
        // Three bytes as a number, with the first one at the top.
        let places = f.constant::<B16>(from_fn(|i| if i % 4 == 3 { 0xff } else { (i / 4 * 3 + 2 - i % 4) as u8 }));
        let groups: Val<S4> = f.tbl_16b(bytes, places).cast();
        // The first 6 bits go to the first byte.
        let numbers = moved(f, groups, [(0x3f << 18, -18), (0x3f << 12, -4), (0x3f << 6, 10), (0x3f, 24)]);
        let table = f.constant::<P>(BASE64_CHARACTERS.as_ptr() as u64);
        let characters = f.tbl_64b(table, numbers.cast());
        f.str_q(characters.cast::<Q>(), to, 0);
    }

    /// Of a text that is right.
    pub fn decode(self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        let (len, start) = (length(f, text.first), text.start(f));
        self.decode_at(f, start, len, strings)
    }

    /// The same for this many bytes at an address.
    pub(super) fn decode_at(self, f: &mut Builder, start: Val<P>, len: Val<X>, strings: Var<P>) -> [Val<X>; 2] {
        let (each_from, each_to) = if self == Encoding::Base64 { (16, 12) } else { (32, 16) };
        let len = f.variable(len);
        let (from, to) = (f.variable(start), f.get(strings));
        let (to, end) = (f.variable(to), f.add_p(from, len));
        let end = f.variable(end);
        let new_len = if self == Encoding::Base64 {
            let missing = self.missing(f, end, len);
            let (sixes, three) = (f.lsr_x(len, 2), f.constant::<X>(3));
            let there = f.mul_x(sixes, three);
            f.sub_x(there, missing)
        } else {
            f.lsr_x(len, 1)
        };
        let new_len = f.variable(new_len);
        let done = f.label();
        let next = f.place_here();
        f.branch_p(from, Cond::AboveEq, end, done);
        // What comes after the end doesn't matter, because the next text takes its place.
        let vectors: Vec<Val<B16>> = (0..each_from / 16).map(|i| {
            let characters = f.ldr_q(from, 16 * i);
            self.looked_up(f, characters.cast())
        }).collect();
        let bytes: Val<B16> = if let [numbers] = vectors[..] {
            let groups = moved(f, numbers.cast(), [(0x3f, 18), (0x3f << 8, 4), (0x3f << 16, -10), (0x3f << 24, -24)]);
            // The first byte is at the top of a number.
            let places = f.constant::<B16>(from_fn(|i| if i < 12 { (i / 3 * 4 + 2 - i % 3) as u8 } else { 0xff }));
            f.tbl_16b(groups.cast(), places)
        } else {
            // The first digits of all bytes, and then the second ones.
            let places = f.constant::<B16>(from_fn(|i| (i % 8 * 2 + i / 8) as u8));
            let [first, second] = [vectors[0], vectors[1]].map(|numbers| f.tbl_16b(numbers, places).cast::<D2>());
            let [high, low]: [Val<B16>; 2] = [f.uzp1_2d(first, second).cast(), f.uzp2_2d(first, second).cast()];
            let sixteen = f.constant::<B16>([16; 16]);
            let high = f.mul_16b(high, sixteen);
            f.orr(high, low)
        };
        f.str_q(bytes.cast::<Q>(), to, 0);
        for (pointer, by) in [(from, each_from), (to, each_to)] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        f.jump(next);
        f.place(done);
        finish(f, new_len, strings)
    }

    /// How many `=` are at the end, which is at most 2. A text that is right has at least 4 characters, or none.
    fn missing(self, f: &mut Builder, end: Var<P>, len: Var<X>) -> Val<X> {
        let four = f.constant::<X>(4);
        // Somewhere where it can read, if there's nothing before the end.
        let back = f.sub_p_imm(end, 2);
        let place = f.select_p(len, Cond::AboveEq, four, back, end.fixed());
        let [before, last] = [0, 1].map(|i| {
            let character = f.ldrb(place, i);
            f.compare_x_imm(character, Cond::Eq, b'=' as usize)
        });
        let both = f.and_x(before, last);
        let count = f.add_x(last, both);
        let zero = f.constant::<X>(0);
        f.select_x(len, Cond::AboveEq, four, count, zero)
    }

    /// The number of each character. Those that don't stand for any have the highest bit.
    fn looked_up(self, f: &mut Builder, characters: Val<B16>) -> Val<B16> {
        let table = self.numbers().as_ptr() as u64;
        let (first, second) = (f.constant::<P>(table), f.constant::<P>(table + 64));
        let half = f.constant::<B16>([64; 16]);
        let from_second = f.sub_16b(characters, half);
        let numbers = [f.tbl_64b(first, characters), f.tbl_64b(second, from_second)];
        let numbers = f.orr::<B16>(numbers[0], numbers[1]);
        // Neither of them has anything for what isn't ASCII.
        let invalid = f.constant::<B16>([INVALID; 16]);
        let is_other = f.and::<B16>(characters, invalid);
        f.orr::<B16>(numbers, is_other)
    }

    /// 1 if [`decode`](Self::decode) can read it, or else 0.
    pub fn is_encoded(self, f: &mut Builder, text: TextVars) -> Val<X> {
        let (len, start) = (length(f, text.first), text.start(f));
        self.is_encoded_at(f, start, len)
    }

    /// The same for this many bytes at an address.
    pub(super) fn is_encoded_at(self, f: &mut Builder, start: Val<P>, len: Val<X>) -> Val<X> {
        let (from, len) = (f.variable(start), f.variable(len));
        let zero = f.mov_x_imm(0);
        let result = f.variable(zero);
        let (last, done) = (f.label(), f.label());
        let rest = f.and_x_imm(len, Mask(BitRange { start: 0, len: if self == Encoding::Base64 { 2 } else { 1 } }));
        f.branch_not_zero(rest, done);
        let end = f.add_p(from, len);
        let end = f.variable(end);
        let mut left = f.get(len);
        if self == Encoding::Base64 {
            let missing = self.missing(f, end, len);
            left = f.sub_x(left, missing);
        }
        let left = f.variable(left);
        let any = |f: &mut Builder, bytes: Val<B16>, to: Label| {
            let invalid = f.constant::<B16>([INVALID; 16]);
            let bits = f.and::<B16>(bytes, invalid);
            // At least one of the halves isn't 0 then, and both together aren't either.
            let bits = f.ushr_16b(bits, 7);
            let any = f.addp_d(bits.cast::<D2>());
            let any = f.fmov_x_d(any);
            f.branch_not_zero(any, to);
        };
        let next = f.place_here();
        f.branch_x_imm(left, Cond::BelowEq, 16, last);
        let characters = f.ldr_q(from, 0);
        let numbers = self.looked_up(f, characters.cast());
        any(f, numbers, done);
        let after = f.add_p_imm(from, 16);
        f.set(from, after);
        let fewer = f.sub_x_imm(left, 16);
        f.set(left, fewer);
        f.jump(next);
        f.place(last);
        let characters = f.ldr_q(from, 0);
        let numbers = self.looked_up(f, characters.cast());
        let [inside] = first_bytes(f, left);
        let numbers = f.and::<B16>(numbers, inside.cast());
        any(f, numbers, done);
        let one = f.mov_x_imm(1);
        f.set(result, one);
        f.place(done);
        f.get(result)
    }
}

/// Parts of the bits of each number, moved to other places. A negative distance is towards the lowest bit.
fn moved(f: &mut Builder, numbers: Val<S4>, parts: [(u32, i32); 4]) -> Val<S4> {
    let parts = parts.map(|(bits, by)| {
        let (bits, by) = (f.constant::<S4>([bits; 4]), f.constant::<S4>([by as u32; 4]));
        let part = f.and::<S4>(numbers, bits);
        f.ushl_4s(part, by)
    });
    let [first, second] = [f.orr::<S4>(parts[0], parts[1]), f.orr::<S4>(parts[2], parts[3])];
    f.orr(first, second)
}

fn finish(f: &mut Builder, len: Var<X>, strings: Var<P>) -> [Val<X>; 2] {
    let result = text_at(f, len.fixed(), strings.fixed());
    let after = f.add_p(strings, len);
    f.set(strings, after);
    result
}

#[cfg(test)]
mod tests {
    use super::Encoding::{Base64, Hex};

    #[test]
    fn known_results() {
        // From the RFC.
        for (text, encoded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(Base64.simple_encode(text.as_bytes()), encoded.as_bytes());
            assert_eq!(Base64.simple_decode(encoded.as_bytes()), text.as_bytes());
            assert!(Base64.simple_is_encoded(encoded.as_bytes()));
        }
        assert_eq!(Hex.simple_encode(b"foobar"), b"666f6f626172");
        assert_eq!(Hex.simple_decode(b"666F6f626172"), b"foobar");
        for wrong in ["Zg", "Zg=", "Z===", "====", "Zg==Zg==", "Zm 9", "Zmł="] {
            assert!(!Base64.simple_is_encoded(wrong.as_bytes()), "{wrong}");
        }
        assert!(!Hex.simple_is_encoded(b"abc") && !Hex.simple_is_encoded(b"0g") && Hex.simple_is_encoded(b""));
    }
}
