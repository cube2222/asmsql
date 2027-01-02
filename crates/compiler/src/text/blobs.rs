//! Casts between texts and bytes. Bytes are stored like a text, so both are only about how these are written:
//!
//! ```text
//! \x00ff41   \x00\xff\x41   \x00 ff 41      if it starts like this, there are only hexadecimal digits: 0, 255 and 65
//! A   \x41   \101                           all of them are 65, as a character, and with an escape
//! C:\\data                                  a backslash is written twice
//! ```
//!
//! The first line also has the way in which they are printed. Kernels read that one, and texts without any backslash, which stand for themselves. All others are left to plain Rust.

use super::{Bytes, Encoding, TextVars, TextWork, constants, length, parse::InTexts, quote::branch_if_any, text_at};
use crate::generate::first_bytes;
use kernels::generate::lines::{OfValues, Source};
use backend::{B16, BitRange, Builder, Cond, Function, Mask, Val, X};
use std::{mem::offset_of, ops::Range};

/// What comes before the digits.
pub const START: &[u8; 2] = b"\\x";

/// The bytes that a text stands for, or `None` if it isn't valid.
pub fn read(text: &[u8]) -> Option<Vec<u8>> {
    let pair = |digits: &[u8]| Encoding::Hex.simple_is_encoded(digits).then(|| Encoding::Hex.simple_decode(digits)[0]);
    let mut bytes = vec![];
    if text.starts_with(START) {
        let mut rest = &text[START.len()..];
        while !rest.is_empty() {
            rest = match rest {
                [b' ' | b'\t' | b'\n' | b'\r', after @ ..] => after,
                _ => {
                    // It can come again before each of them, as in DuckDB.
                    let (digits, after) = rest.strip_prefix(START).unwrap_or(rest).split_at_checked(2)?;
                    bytes.push(pair(digits)?);
                    after
                }
            };
        }
        return Some(bytes);
    }
    let mut rest = text;
    while let Some((&first, after)) = rest.split_first() {
        let (byte, after) = match after {
            _ if first != b'\\' => (first, after),
            [b'\\', after @ ..] => (b'\\', after),
            [b'x', after @ ..] => after.split_at_checked(2).and_then(|(digits, after)| Some((pair(digits)?, after)))?,
            [a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7', after @ ..] => ((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'), after),
            _ => return None,
        };
        bytes.push(byte);
        rest = after;
    }
    Some(bytes)
}

/// What generated code reads to make texts of bytes that are somewhere already.
pub fn memory() -> Range<usize> {
    constants()
}

/// How bytes are printed.
pub fn written(bytes: &[u8]) -> Vec<u8> {
    [&START[..], &Encoding::Hex.simple_encode(bytes)].concat()
}

/// The bytes that a kernel such as [this one](kernel) leaves out. If a text isn't valid, there are none.
pub fn read_unusual(texts: &[Bytes], results: *mut Bytes, work: &mut TextWork, read: &dyn Fn(&[u8]) -> Option<Vec<u8>>) {
    for (number, text) in texts.iter().enumerate() {
        unsafe {
            let bytes = read(text.bytes()).unwrap_or_default();
            work.strings.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            results.add(number).write_unaligned(Bytes::new(std::slice::from_raw_parts(work.strings, bytes.len())));
            work.strings = work.strings.add(bytes.len());
        }
    }
}

/// See [`TextFn`](super::TextFn). It either makes the bytes, or only says that the text is valid, as [`parse`](super::parse) does. Stops at the first text that isn't usual, or
/// that isn't valid.
pub fn kernel(makes_bytes: bool) -> Function {
    let (mut texts, at) = InTexts::new();
    texts.empty = [0, 0];
    let (end, out, work, unusual) = (texts.end(), texts.out(), texts.work(), texts.unusual());
    let f = texts.f();
    let len = f.distance(end, at);
    let (at, len) = (f.variable(at), f.variable(len));
    let zero = f.mov_x_imm(0);
    let result = [(); 2].map(|()| f.variable(zero));
    let (digits, done) = (f.label(), f.label());
    // A short text has zeros after it.
    let first = f.ldur_w(at, 0);
    let first = f.and_x_imm(first, Mask(BitRange { start: 0, len: 16 }));
    let start = f.constant::<X>(u16::from_le_bytes(*START) as u64);
    f.branch_x(first, Cond::Eq, start, digits);
    branch_if_any(f, at, len, b"\\", unusual);
    if makes_bytes {
        let same = text_at(f, len.fixed(), at.fixed());
        result.iter().zip(same).for_each(|(result, number)| f.set(*result, number));
    }
    f.jump(done);

    f.place(digits);
    let (from, left) = (f.add_p_imm(at, START.len()), f.sub_x_imm(len, START.len()));
    let (from, left) = (f.variable(from), f.variable(left));
    let is_right = Encoding::Hex.is_encoded_at(f, from.fixed(), left.fixed());
    f.branch_zero(is_right, unusual);
    if makes_bytes {
        let strings = f.ldr_p(work, offset_of!(TextWork, strings));
        let strings = f.variable(strings);
        let bytes = Encoding::Hex.decode_at(f, from.fixed(), left.fixed(), strings);
        result.iter().zip(bytes).for_each(|(result, number)| f.set(*result, number));
        f.str_p(strings, work, offset_of!(TextWork, strings));
    }
    f.place(done);
    let [first, second] = result.map(|number| f.get(number));
    f.stp_x(first, second, out, 0);
    texts.advance();
    texts.into_function()
}

// What can be wrong with two bytes that come after each other.
const TOO_SHORT: u8 = 1;
const TOO_LONG: u8 = 1 << 1;
const OVERLONG_3: u8 = 1 << 2;
const TOO_LARGE: u8 = 1 << 3;
const SURROGATE: u8 = 1 << 4;
const OVERLONG_2: u8 = 1 << 5;
/// Also for overlong ones with 4 bytes, because these start with another byte.
const FAR_TOO_LARGE: u8 = 1 << 6;
/// Two bytes in a row that aren't the first one. That's right within characters of 3 and 4 bytes, so it's checked on its own.
const TWO_MORE: u8 = 1 << 7;
/// These don't depend on the lower half of the first byte.
const ANY: u8 = TOO_SHORT | TOO_LONG | TWO_MORE;

/// By the upper half of a byte, by its lower half, and by the upper half of the byte after it. Something is wrong if all three have a bit in common.
///
/// That's from [Keiser and Lemire 2020](https://arxiv.org/abs/2010.03090).
const UPPER: [u8; 16] = {
    let mut table = [TOO_LONG; 16];
    let mut i = 8;
    while i < 12 {
        table[i] = TWO_MORE;
        i += 1;
    }
    table[12] = TOO_SHORT | OVERLONG_2;
    table[13] = TOO_SHORT;
    table[14] = TOO_SHORT | OVERLONG_3 | SURROGATE;
    table[15] = TOO_SHORT | TOO_LARGE | FAR_TOO_LARGE;
    table
};
const LOWER: [u8; 16] = {
    let mut table = [ANY | TOO_LARGE | FAR_TOO_LARGE; 16];
    table[0] = ANY | OVERLONG_3 | OVERLONG_2 | FAR_TOO_LARGE;
    table[1] = ANY | OVERLONG_2;
    table[2] = ANY;
    table[3] = ANY;
    table[4] = ANY | TOO_LARGE;
    table[13] |= SURROGATE;
    table
};
const NEXT: [u8; 16] = {
    let mut table = [TOO_SHORT; 16];
    table[8] = TOO_LONG | OVERLONG_2 | TWO_MORE | OVERLONG_3 | FAR_TOO_LARGE;
    table[9] = TOO_LONG | OVERLONG_2 | TWO_MORE | OVERLONG_3 | TOO_LARGE;
    table[10] = TOO_LONG | OVERLONG_2 | TWO_MORE | SURROGATE | TOO_LARGE;
    table[11] = table[10];
    table
};

/// Whether a text is valid UTF-8. This starts new blocks.
pub fn is_utf8(f: &mut Builder, text: TextVars) -> Val<X> {
    let (len, start) = (length(f, text.first), text.start(f));
    let (at, left) = (f.variable(start), f.variable(len));
    let none = f.constant::<B16>([0; 16]);
    let (before, wrong) = (f.variable(none), f.variable(none));
    let (next, last, done) = (f.label(), f.label(), f.label());
    let check = |f: &mut Builder, bytes: Val<B16>| {
        let more = wrong_places(f, before.fixed(), bytes);
        let all = f.orr::<B16>(wrong, more);
        f.set(wrong, all);
        f.set(before, bytes);
    };
    f.place(next);
    f.branch_x_imm(left, Cond::Below, 16, last);
    let bytes = f.ldr_q(at, 0);
    check(f, bytes.cast());
    let after = f.add_p_imm(at, 16);
    f.set(at, after);
    let fewer = f.sub_x_imm(left, 16);
    f.set(left, fewer);
    f.jump(next);
    // At least one zero comes after the end here, so a character that's cut off is too short.
    f.place(last);
    let bytes = f.ldr_q(at, 0);
    let [inside] = first_bytes(f, left);
    let bytes = f.and::<B16>(bytes.cast(), inside.cast());
    check(f, bytes);
    f.jump(done);
    f.place(done);
    let any = f.umaxv_4s(wrong.fixed().cast());
    let any = f.fmov_x_d(any);
    let zero = f.constant::<X>(0);
    f.compare_x(any, Cond::Eq, zero)
}

/// Bytes that aren't 0 wherever something is wrong, given 16 bytes and those before them.
fn wrong_places(f: &mut Builder, before: Val<B16>, bytes: Val<B16>) -> Val<B16> {
    let [upper, lower, next] = [UPPER, LOWER, NEXT].map(|table| f.constant::<B16>(table));
    let half = f.constant::<B16>([0xf; 16]);
    // The one before each byte, the one before that, and one more.
    let [one, two, three] = [15, 14, 13].map(|from| f.ext_16b(before, bytes, from));
    let (high, low, high_of_next) = (f.ushr_16b(one, 4), f.and::<B16>(one, half), f.ushr_16b(bytes, 4));
    let (of_high, of_low, of_next) = (f.tbl_16b(upper, high), f.tbl_16b(lower, low), f.tbl_16b(next, high_of_next));
    let both = f.and::<B16>(of_high, of_low);
    let wrong = f.and::<B16>(both, of_next);
    // Only the third and the fourth byte of a character come after two such bytes, and they have to.
    let (last_of_two, last_of_three) = (f.constant::<B16>([0xdf; 16]), f.constant::<B16>([0xef; 16]));
    let (is_third, is_fourth) = (f.cmhi_16b(two, last_of_two), f.cmhi_16b(three, last_of_three));
    let is_later = f.orr::<B16>(is_third, is_fourth);
    let two_more = f.constant::<B16>([TWO_MORE; 16]);
    let expected = f.and::<B16>(is_later, two_more);
    f.eor::<B16>(wrong, expected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_texts() {
        for (text, bytes) in [
            ("", Some(&b""[..])),
            ("\\x", Some(b"")),
            ("\\x00ff", Some(b"\x00\xff")),
            ("\\x00FF41", Some(b"\x00\xffA")),
            ("\\x00\\xff", Some(b"\x00\xff")),
            ("\\x00 ff\n41", Some(b"\x00\xffA")),
            ("\\x4 1", None),
            ("\\x4", None),
            ("\\x41zz", None),
            ("\\x\\x", None),
            ("\\xyz", None),
            ("abc", Some(b"abc")),
            (" a ", Some(b" a ")),
            ("aü", Some("aü".as_bytes())),
            ("a\\x41\\\\\\101", Some(b"aA\\A")),
            ("\\377\\000", Some(b"\xff\x00")),
            ("\\400", None),
            ("\\18", None),
            ("C:\\temp", None),
            ("C:\\\\temp", Some(b"C:\\temp")),
            ("a\\", None),
            ("a\\x4", None),
        ] {
            assert_eq!(read(text.as_bytes()).as_deref(), bytes, "{text}");
        }
        for bytes in [&b""[..], b"\x00", b"abc\\\xff"] {
            assert_eq!(read(&written(bytes)).unwrap(), bytes);
        }
    }
}
