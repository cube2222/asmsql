//! UUIDs: 16 bytes, which are stored like a text, and are written as 36 characters, such as `0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55`. Both forms have the same order.
//!
//! As in PostgreSQL, a text can have large letters, `{}` around it, and a hyphen after any four digits, or none. Kernels read the usual form and the one without hyphens, and all others are left
//! to plain Rust.

use super::{TextVars, TextWork, constants, parse::InTexts, text_at};
use backend::{B16, Builder, Cond, Function, P, Q, S4, Val, Var, X};
use extension::{SHORT_TEXT, UUID_LEN};
use kernels::generate::lines::{OfValues, Source};
use std::{array::from_fn, mem::offset_of, ops::Range};

/// How long the text is.
pub const LEN: usize = 36;

const _: () = assert!(LEN > SHORT_TEXT && UUID_LEN > SHORT_TEXT);

/// What generated code reads apart from its arguments.
pub fn memory() -> Range<usize> {
    constants()
}

/// Where the hyphens are.
const HYPHENS: [usize; 4] = [8, 13, 18, 23];

/// Stands for a hyphen among the places of digits.
const HYPHEN: u8 = u8::MAX;

/// Which digit is at each place of the text.
fn digits() -> [u8; LEN] {
    from_fn(|place| if HYPHENS.contains(&place) { HYPHEN } else { (place - HYPHENS.iter().filter(|hyphen| **hyphen < place).count()) as u8 })
}

/// How it's written. In a broken file, there can be another number of bytes.
pub fn written(bytes: &[u8]) -> String {
    bytes.iter().enumerate().map(|(number, byte)| format!("{}{byte:02x}", if matches!(number, 4 | 6 | 8 | 10) { "-" } else { "" })).collect()
}

/// The bytes that a text stands for.
pub fn read(text: &[u8]) -> Option<[u8; UUID_LEN]> {
    let text = text.strip_prefix(b"{").map_or(Some(text), |text| text.strip_suffix(b"}"))?;
    let mut numbers = vec![];
    let mut can_be_hyphen = false;
    for byte in text {
        match (*byte as char).to_digit(16) {
            Some(number) => numbers.push(number as u8),
            None if *byte == b'-' && can_be_hyphen => {}
            None => return None,
        }
        can_be_hyphen = *byte != b'-' && numbers.len() % 4 == 0 && numbers.len() < 2 * UUID_LEN;
    }
    (numbers.len() == 2 * UUID_LEN).then(|| from_fn(|i| numbers[2 * i] << 4 | numbers[2 * i + 1]))
}

// ---- As two numbers ----

/// With the order of the bytes, so their first bit is flipped.
pub fn numbers(bytes: [u8; UUID_LEN]) -> [i64; 2] {
    let (halves, _) = bytes.as_chunks();
    [0, 1].map(|half| (u64::from_be_bytes(halves[half]) ^ 1 << 63) as i64)
}

pub fn from_numbers(numbers: [i64; 2]) -> [u8; UUID_LEN] {
    let halves = numbers.map(|number| (number as u64 ^ 1 << 63).to_be_bytes());
    from_fn(|i| halves[i / 8][i % 8])
}

/// The second one. The first one is the [prefix](super::TextFunction::Prefix) of any text.
pub fn simple_second(bytes: &[u8]) -> i64 {
    numbers(from_fn(|i| bytes.get(i).copied().unwrap_or(0)))[1]
}

/// The same for generated code. Null has any number.
pub fn second(f: &mut Builder, text: TextVars) -> Val<X> {
    let start = text.start(f);
    let (number, sign) = (f.ldr_x(start, 8), f.constant::<X>(1 << 63));
    let number = f.rev_x(number);
    f.eor_x(number, sign)
}

/// Appends the bytes for two numbers to the new strings.
pub fn emit(f: &mut Builder, numbers: [Var<X>; 2], strings: Var<P>) -> [Val<X>; 2] {
    let sign = f.constant::<X>(1 << 63);
    let [first, second] = numbers.map(|number| {
        let number = f.eor_x(number, sign);
        f.rev_x(number)
    });
    f.stp_x(first, second, strings, 0);
    finish(f, UUID_LEN, strings)
}

/// The text with these bytes, which are the last ones of the new strings.
fn finish(f: &mut Builder, len: usize, strings: Var<P>) -> [Val<X>; 2] {
    let size = f.constant::<X>(len as u64);
    let result = text_at(f, size, strings.fixed());
    let after = f.add_p_imm(strings, len);
    f.set(strings, after);
    result
}

// ---- To texts and back ----

/// Appends the text for these bytes to the strings.
pub fn write(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let start = text.start(f);
    let bytes: Val<B16> = f.ldr_q(start, 0).cast();
    let (hex, low_bits) = (f.constant::<B16>(*b"0123456789abcdef"), f.constant::<B16>([0x0f; 16]));
    let halves = [f.ushr_16b(bytes, 4), f.and::<B16>(bytes, low_bits)];
    let [first, second] = halves.map(|half| f.tbl_16b(hex, half));
    let (left, right) = (f.zip1_16b(first, second), f.zip2_16b(first, second));

    // Three parts with 16 characters. The last two have some in common.
    let digits = digits();
    let part = |start: usize, first: u8| from_fn(|i| digits[start + i].checked_sub(first).filter(|_| digits[start + i] != HYPHEN).unwrap_or(HYPHEN));
    let hyphens = |start: usize| from_fn(|i| if digits[start + i] == HYPHEN { b'-' } else { 0 });
    let places: [Val<B16>; 3] = [part(0, 0), part(16, 0), part(LEN - 16, 16)].map(|places| f.constant(places));
    let (start, middle) = f.tbl_32b_twice(left, right, places[0], places[1]);
    let end = f.tbl_16b(right, places[2]);
    for (at, digits) in [(0, start), (16, middle), (LEN - 16, end)] {
        let hyphens: Val<B16> = f.constant(hyphens(at));
        let characters: Val<B16> = f.orr(digits, hyphens);
        let to = f.add_p_imm(strings, at);
        f.str_q(characters.cast::<Q>(), to, 0);
    }
    finish(f, LEN, strings)
}

/// See [`TextFn`](super::TextFn). It either makes the bytes, or only says that the text is valid, as [`parse`](super::parse) does. Stops at the first text that isn't usual, or
/// that isn't valid.
pub fn kernel(makes_bytes: bool) -> Function {
    let (mut texts, at) = InTexts::new();
    if makes_bytes {
        texts.empty = [0, 0];
    }
    let (end, out, work, unusual) = (texts.end(), texts.out(), texts.work(), texts.unusual());
    let f = texts.f();
    let len = f.distance(end, at);
    let (at, len) = (f.variable(at), f.variable(len));
    let nothing = f.constant::<B16>([0; 16]);
    let [first, second, others] = [(); 3].map(|()| f.variable(nothing));
    let (simple, known) = (f.label(), f.label());
    f.branch_x_imm(len, Cond::Eq, 2 * UUID_LEN, simple);
    f.branch_x_imm(len, Cond::Ne, LEN, unusual);
    let places: Vec<u8> = (0..LEN as u8).filter(|place| !HYPHENS.contains(&(*place as usize))).collect();
    for (to, places) in [(first, &places[..16]), (second, &places[16..])] {
        let places = f.constant::<B16>(from_fn(|i| places[i]));
        let digits = f.tbl_64b(at, places);
        f.set(to, digits);
    }
    let places = f.constant::<B16>(from_fn(|i| HYPHENS.get(i).map_or(u8::MAX, |place| *place as u8)));
    let hyphens = f.constant::<B16>(from_fn(|i| if i < HYPHENS.len() { b'-' } else { 0 }));
    let found = f.tbl_64b(at, places);
    let different = f.eor::<B16>(found, hyphens);
    f.set(others, different);
    f.jump(known);

    f.place(simple);
    let (start, end) = f.ldp_q(at, 0);
    f.set(first, start.cast());
    f.set(second, end.cast());
    f.set(others, nothing);

    f.place(known);
    let [(first, is_first), (second, is_second)] = [first, second].map(|digits| numbers_of(f, digits));
    let are_digits = f.and::<B16>(is_first, is_second);
    let others = f.get(others);
    let wrong = f.bic_q(are_digits, others);
    let all = f.constant::<B16>([u8::MAX; 16]);
    let wrong = f.eor::<B16>(wrong.cast(), all);
    let any = f.umaxv_4s(wrong.cast::<S4>());
    let any = f.fmov_x_d(any);
    f.branch_not_zero(any, unusual);
    if makes_bytes {
        // Each byte has two digits, of which the first one is in the higher bits.
        let (high, low) = (f.uzp1_16b(first, second), f.uzp2_16b(first, second));
        let bytes = f.sli_16b(low, high, 4);
        let strings = f.ldr_p(work, offset_of!(TextWork, strings));
        let strings = f.variable(strings);
        f.str_q(bytes.cast::<Q>(), strings, 0);
        let [first, rest] = finish(f, UUID_LEN, strings);
        f.stp_x(first, rest, out, 0);
        f.str_p(strings, work, offset_of!(TextWork, strings));
    } else {
        let zero = f.constant::<X>(0);
        f.stp_x(zero, zero, out, 0);
    }
    texts.advance();
    texts.into_function()
}

/// What hexadecimal digits stand for, and 255 for each that is one, or else 0.
fn numbers_of(f: &mut Builder, digits: Var<B16>) -> (Val<B16>, Val<B16>) {
    let [zero, ten, small, a, six] = [b'0', 10, 0x20, b'a', 6].map(|byte| f.constant::<B16>([byte; 16]));
    let number = f.sub_16b(digits, zero);
    let is_number = f.cmhi_16b(ten, number);
    let letter = f.orr::<B16>(digits, small);
    let letter = f.sub_16b(letter, a);
    let is_letter = f.cmhi_16b(six, letter);
    let letter = f.add_16b(letter, ten);
    let value = f.select::<B16>(is_number, number, letter);
    (value, f.orr::<B16>(is_number, is_letter))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55";

    #[test]
    fn from_texts() {
        let bytes = read(TEXT.as_bytes()).unwrap();
        assert_eq!(bytes[..5], [0x0b, 0x7e, 0x1a, 0x3c, 0x52]);
        assert_eq!(written(&bytes), TEXT);
        // The same as in PostgreSQL.
        for same in [&TEXT.to_uppercase(), &TEXT.replace('-', ""), &format!("{{{TEXT}}}"), "0b7e-1a3c-52f4-4c1d-9a6e-3f0d-2b8c-7e55", "{0B7e1a3c-52f44c1d9a6e-3f0d2b8c7e55}"] {
            assert_eq!(read(same.as_bytes()), Some(bytes), "{same}");
        }
        for wrong in ["", "{}", "0b7e1a3c", "-0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55", "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55-", "0b-7e1a3c52f44c1d9a6e3f0d2b8c7e55", "0b7e1a3c--52f4-4c1d-9a6e-3f0d2b8c7e55", "{0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55", "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55}", " 0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55", "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e5g", "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e555"] {
            assert_eq!(read(wrong.as_bytes()), None, "{wrong}");
        }
    }

    #[test]
    fn numbers_have_the_same_order() {
        let all = ["00000000-0000-0000-0000-000000000000", "00000000-0000-0000-8000-000000000000", "7fffffff-0000-0000-0000-000000000000", "80000000-0000-0000-0000-000000000000", "ffffffff-ffff-ffff-ffff-ffffffffffff"].map(|text| read(text.as_bytes()).unwrap());
        assert!(all.is_sorted_by_key(|bytes| numbers(*bytes)));
        all.iter().for_each(|bytes| assert_eq!(from_numbers(numbers(*bytes)), *bytes));
        assert_eq!(numbers(all[0]), [i64::MIN; 2]);
    }
}
