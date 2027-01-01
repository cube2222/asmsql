//! UUIDs: 128 bits as 36 characters, such as `0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55`. Those from `uuid()` are random, apart from the six bits that say that it's one of these
//! ([version 4](https://www.rfc-editor.org/rfc/rfc9562#name-uuid-version-4)). Parquet files have the 16 bytes, and both forms have the same order.

use super::texts::{self, text_at};
use backend::{B16, Builder, P, Q, Val, Var, X};
use extension::SHORT_TEXT;
use std::{array::from_fn, ops::Range};

/// How long the text is.
pub const LEN: usize = 36;

const _: () = assert!(LEN > SHORT_TEXT);

/// How many bytes one has in a file.
pub const IN_FILE: usize = 16;

/// What [`write`] reads apart from its arguments.
pub fn memory() -> Range<usize> {
    texts::constants()
}

/// Which bits of the bytes have a fixed value, and these values.
const FIXED: [[u8; 16]; 2] = [[0, 0, 0, 0, 0, 0, 0xf0, 0, 0xc0, 0, 0, 0, 0, 0, 0, 0], [0, 0, 0, 0, 0, 0, 0x40, 0, 0x80, 0, 0, 0, 0, 0, 0, 0]];

/// Stands for a hyphen among the places of digits.
const HYPHEN: u8 = u8::MAX;

/// Which digit is at each place of the text.
fn digits() -> [u8; LEN] {
    let mut next = 0;
    from_fn(|place| {
        if [8, 13, 18, 23].contains(&place) {
            return HYPHEN;
        }
        next += 1;
        next - 1
    })
}

pub fn simple(numbers: [i64; 2]) -> Vec<u8> {
    let random = numbers.map(i64::to_le_bytes).concat();
    to_text(from_fn(|i| random[i] & !FIXED[0][i] | FIXED[1][i]))
}

pub fn to_text(bytes: [u8; IN_FILE]) -> Vec<u8> {
    let hex: Vec<u8> = bytes.iter().flat_map(|byte| format!("{byte:02x}").into_bytes()).collect();
    digits().iter().map(|digit| if *digit == HYPHEN { b'-' } else { hex[*digit as usize] }).collect()
}

/// The bytes of a text in exactly this form. Any other one is different from all of these texts, also if it only has capital letters.
pub fn from_text(text: &[u8]) -> Option<[u8; IN_FILE]> {
    let digits = digits();
    let mut bytes = [0; IN_FILE];
    if text.len() != LEN {
        return None;
    }
    for (byte, digit) in text.iter().zip(digits) {
        let value = match byte {
            b'-' if digit == HYPHEN => continue,
            b'0'..=b'9' if digit != HYPHEN => byte - b'0',
            b'a'..=b'f' if digit != HYPHEN => byte - b'a' + 10,
            _ => return None,
        };
        bytes[digit as usize / 2] |= value << (4 * (1 - digit % 2));
    }
    Some(bytes)
}

/// Appends the text for two random numbers to the new strings.
pub fn emit(f: &mut Builder, [low, high]: [Var<X>; 2], strings: Var<P>) -> [Val<X>; 2] {
    let both = f.dup_2d(low);
    let random: Val<B16> = f.ins_high(both, high).cast();
    let [is_fixed, fixed] = FIXED.map(|bytes| f.constant::<B16>(bytes));
    let random: Val<B16> = f.bic_q(random, is_fixed).cast();
    let bytes: Val<B16> = f.orr(random, fixed);
    write(f, bytes, strings)
}

/// Appends the text for these bytes to the strings.
pub fn write(f: &mut Builder, bytes: Val<B16>, strings: Var<P>) -> [Val<X>; 2] {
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
    let len = f.constant::<X>(LEN as u64);
    let result = text_at(f, len, strings.fixed());
    let after = f.add_p_imm(strings, LEN);
    f.set(strings, after);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_and_variant_are_fixed() {
        let text = |numbers| String::from_utf8(simple(numbers)).unwrap();
        assert_eq!(text([0, 0]), "00000000-0000-4000-8000-000000000000");
        assert_eq!(text([-1, -1]), "ffffffff-ffff-4fff-bfff-ffffffffffff");
        assert_eq!(text([0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908]), "00010203-0405-4607-8809-0a0b0c0d0e0f");
    }

    #[test]
    fn from_texts() {
        let text = "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55";
        let bytes = from_text(text.as_bytes()).unwrap();
        assert_eq!(bytes[..5], [0x0b, 0x7e, 0x1a, 0x3c, 0x52]);
        assert_eq!(to_text(bytes), text.as_bytes());
        for other in ["", "0b7e1a3c", "0B7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55", "0b7e1a3c052f4-4c1d-9a6e-3f0d2b8c7e55", "-b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e55", "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e5g", "0b7e1a3c-52f4-4c1d-9a6e-3f0d2b8c7e555"] {
            assert_eq!(from_text(other.as_bytes()), None, "{other}");
        }
    }
}
