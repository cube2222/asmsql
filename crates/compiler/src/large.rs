//! Decimals that can need more than 64 bits.
//!
//! Only some of them do, so that's a [type](crate::Type::LargeDecimal) of its own. While something is calculated, they're a pair of numbers. Everywhere else, they're like a
//! text whose bytes are in the order of the numbers. So everything that knows texts can sort them, group by them, and pass them on:
//!
//! ```text
//! 12 bytes: the number with 96 bits, with the most significant byte first and the sign flipped. The first byte is never 0 or 255
//! 17 bytes: 0 for a negative number and 255 for the others, and then 128 bits in the same way
//! ```
//!
//! That's the same as a short text, so it doesn't need any other memory. Only numbers from about 3.9 * 10^28 on take the second way. There's a single way to write each
//! number, so two of them are equal if their bytes are.

mod kernel;
pub(crate) mod parse;

use crate::{Arithmetic, Bounds, Bytes, SHORT_TEXT, Type, plan::power_of_ten};
pub(crate) use kernel::decoder;
use std::fmt;

/// Decimals have at most 38 digits.
pub const LARGEST: i128 = 10i128.pow(38) - 1;

/// What's calculated from one or two decimals, of which some have 64 bits. It's a [function of a row](crate::RowFunction), and the large ones come first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LargeFunction {
    pub kind: LargeKind,
    /// How many of the values are large, and how many have 64 bits.
    pub large: u8,
    pub small: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LargeKind {
    /// The number itself, with as many digits after the point as before.
    Same { scale: u8 },
    /// Without its sign.
    Abs { scale: u8 },
    /// Calculates with the numbers without their points, so those of a sum have the same scale. With `is_swapped`, the second one comes first. If there's no result, or if it
    /// needs more than 38 digits, it's an empty text, and whoever uses it has to look at that.
    Calculated { op: Arithmetic, scale: u8, is_swapped: bool },
    /// The same for a quotient or a rest, where the second one is a constant that isn't 0. Then nothing has to be divided while the query runs.
    DividedBy { op: Arithmetic, scale: u8, divisor: i64 },
    /// A quotient as well, but the closest whole number, or the one further away from 0 in the middle of two.
    Rounded { scale: u8, divisor: i64 },
    /// The closest decimal to a float with 64 bits, given its bits. If two are equally close, it's the one further away from 0. An empty text if it has more digits, or if it's not
    /// a number.
    OfFloat { digits: u8, scale: u8 },
    /// 32 of its bits as a whole number, starting with the lowest ones as number 0. Only the last ones have a sign. What each of these adds up to for many numbers fits in 64
    /// bits.
    Piece { number: u8 },
    /// The number, given what each of its [`PIECES`] adds up to. An empty text as well if it's too large.
    Pieces { scale: u8 },
    /// Its last 64 bits. That's the number itself if it fits.
    Whole,
    /// The closest float with 64 bits, given how many digits come after the point.
    Float { scale: u8 },
    /// As it's printed.
    Text { scale: u8 },
}

/// How many pieces a number has.
pub const PIECES: u8 = 4;

impl LargeFunction {
    pub fn ty(self) -> Type {
        match self.kind {
            LargeKind::Same { scale } | LargeKind::Abs { scale } | LargeKind::Calculated { scale, .. } | LargeKind::DividedBy { scale, .. } | LargeKind::Rounded { scale, .. } | LargeKind::Pieces { scale } => Type::LargeDecimal { digits: 38, scale },
            LargeKind::OfFloat { digits, scale } => Type::LargeDecimal { digits, scale },
            LargeKind::Piece { .. } | LargeKind::Whole => Type::Int64,
            LargeKind::Float { .. } => Type::Float64,
            LargeKind::Text { .. } => Type::Text,
        }
    }

    /// Of the result, if that's a number.
    pub fn bounds(self) -> Bounds {
        match self.kind {
            LargeKind::Piece { number } if number + 1 < PIECES => Bounds::new(0, u32::MAX as i64),
            LargeKind::Piece { .. } => Bounds::new(i32::MIN as i64, i32::MAX as i64),
            _ => self.ty().limits(),
        }
    }

    /// How many bytes the longest result has, if it's text.
    pub fn longest(self) -> usize {
        // With a sign, a zero, and a point.
        if let LargeKind::Text { .. } = self.kind { 38 + 3 } else { LONGEST }
    }

    /// As text.
    pub fn apply_text(self, numbers: &[i128]) -> Vec<u8> {
        let or_empty = |number: Option<i128>| number.filter(|number| number.unsigned_abs() <= LARGEST as u128).map_or(vec![], to_bytes);
        match (self.kind, numbers) {
            (LargeKind::Same { .. }, [number]) => to_bytes(*number),
            (LargeKind::Abs { .. }, [number]) => to_bytes(number.abs()),
            (LargeKind::Calculated { op, is_swapped, .. }, [first, second]) => {
                or_empty(if is_swapped { calculated(op, *second, *first) } else { calculated(op, *first, *second) })
            }
            (LargeKind::DividedBy { op, divisor, .. }, [number]) => or_empty(calculated(op, *number, divisor as i128)),
            (LargeKind::Rounded { divisor, .. }, [number]) => {
                let (size, divisor) = (number.unsigned_abs(), divisor as u128);
                or_empty(Some(((size + divisor / 2) / divisor) as i128 * number.signum()))
            }
            (LargeKind::OfFloat { digits, scale }, [bits]) => {
                let rounded = (f64::from_bits(*bits as u64) * power_of_ten(scale)).round();
                // Whatever is larger becomes the last number.
                or_empty((!rounded.is_nan()).then_some(rounded as i128).filter(|number| number.unsigned_abs() < 10u128.pow(digits as u32)))
            }
            (LargeKind::Pieces { .. }, pieces) => {
                let sum = pieces.iter().rev().try_fold(0i128, |higher, piece| higher.checked_mul(1 << 32)?.checked_add(*piece));
                or_empty(sum)
            }
            (LargeKind::Text { scale }, [number]) => printed(*number, scale).into(),
            _ => unreachable!("it has another number of values, or it isn't text"),
        }
    }

    /// As a number.
    pub fn apply(self, numbers: &[i128]) -> i64 {
        match (self.kind, numbers) {
            (LargeKind::Piece { number }, [of]) if number + 1 < PIECES => (of >> (32 * number)) as u32 as i64,
            (LargeKind::Piece { number }, [of]) => (of >> (32 * number)) as i64,
            (LargeKind::Whole, [number]) => *number as i64,
            (LargeKind::Float { scale }, [number]) => to_float(*number, scale).to_bits() as i64,
            _ => unreachable!("it has another number of values, or it's text"),
        }
    }
}

/// `None` if there's no result, or if it needs more than 128 bits.
pub fn calculated(op: Arithmetic, left: i128, right: i128) -> Option<i128> {
    match op {
        Arithmetic::Add => left.checked_add(right),
        Arithmetic::Subtract => left.checked_sub(right),
        Arithmetic::Multiply => left.checked_mul(right),
        Arithmetic::Divide => left.checked_div(right),
        Arithmetic::Remainder => left.checked_rem(right),
        Arithmetic::Floor => left.checked_div_euclid(right),
        Arithmetic::Modulo => left.checked_rem_euclid(right),
        Arithmetic::Power | Arithmetic::Angle => unreachable!("these are for floats"),
        Arithmetic::And | Arithmetic::Or | Arithmetic::Xor | Arithmetic::ShiftLeft | Arithmetic::ShiftRight => unreachable!("these are for whole numbers with 64 bits"),
    }
}

fn to_float(number: i128, scale: u8) -> f64 {
    // Both of these have an exact float, so the result is only rounded once.
    if number.unsigned_abs() <= 1 << f64::MANTISSA_DIGITS && scale <= 22 {
        return number as f64 / 10f64.powi(scale as i32);
    }
    format!("{number}e-{scale}").parse().expect("it's a number")
}

/// The sign of a number with 96 bits.
const SIGN: i128 = 1 << 95;

/// How many different numbers have the same first byte.
const OF_BYTE: i128 = 1 << 88;

/// How many bytes the largest ones have.
pub const LONGEST: usize = 17;

/// Whether 12 bytes are enough.
pub fn is_short(number: i128) -> bool {
    (OF_BYTE - SIGN..SIGN - OF_BYTE).contains(&number)
}

pub fn to_bytes(number: i128) -> Vec<u8> {
    if is_short(number) {
        return (number + SIGN).to_be_bytes()[4..].to_vec();
    }
    [&[if number < 0 { 0 } else { u8::MAX }][..], &(number as u128 ^ 1 << 127).to_be_bytes()].concat()
}

pub fn from_bytes(bytes: &[u8]) -> i128 {
    let number = bytes.iter().skip((bytes.len() > 12) as usize).fold(0, |number, byte| number << 8 | *byte as u128);
    if bytes.len() > 12 { (number ^ 1 << 127) as i128 } else { number as i128 - SIGN }
}

/// The same as a text. If it's a long one, that uses some of this memory. If it has more than 38 digits, the text is empty.
///
/// # Safety
/// There has to be room for [`LONGEST`] bytes.
pub unsafe fn to_text(number: i128, memory: &mut *mut u8) -> Bytes {
    if number.unsigned_abs() > LARGEST as u128 {
        return Bytes::default();
    }
    let bytes = to_bytes(number);
    if bytes.len() <= SHORT_TEXT {
        return Bytes::new(&bytes);
    }
    unsafe {
        let start = *memory;
        start.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        *memory = start.add(bytes.len());
        Bytes::new(std::slice::from_raw_parts(start, bytes.len()))
    }
}

/// Writes one with this many digits after the point, like all other decimals.
pub fn write(f: &mut dyn fmt::Write, number: i128, scale: u8) -> fmt::Result {
    if scale == 0 {
        return write!(f, "{number}");
    }
    let (size, one, width) = (number.unsigned_abs(), 10u128.pow(scale as u32), scale as usize);
    write!(f, "{}{}.{:0width$}", if number < 0 { "-" } else { "" }, size / one, size % one)
}

pub fn printed(number: i128, scale: u8) -> String {
    let mut text = String::new();
    write(&mut text, number, scale).expect("a string takes everything");
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bytes_have_the_order_of_the_numbers() {
        let largest = 10i128.pow(38) - 1;
        let near = |number: i128| (-3..=3).map(move |more| number + more);
        let ends = [0, 1 << 31, 1 << 32, 1 << 63, 1 << 64, 1 << 88, SIGN - OF_BYTE, SIGN, 1 << 96, 1 << 120, largest - 3];
        let mut numbers: Vec<i128> = ends.into_iter().flat_map(|end| [end, -end]).flat_map(near).collect();
        numbers.sort();
        numbers.dedup();
        let bytes: Vec<Vec<u8>> = numbers.iter().map(|number| to_bytes(*number)).collect();
        assert!(bytes.is_sorted_by(|a, b| a < b));
        for (number, bytes) in numbers.iter().zip(&bytes) {
            assert_eq!(from_bytes(bytes), *number);
            assert_eq!(bytes.len(), if is_short(*number) { 12 } else { LONGEST }, "{number}");
        }
    }

    #[test]
    fn pieces_add_up_to_the_sum() {
        let numbers = [5, -5, 1 << 40, -(1 << 40), i64::MAX as i128 * 7, -(1i128 << 100), 1i128 << 120, 10i128.pow(37), -1];
        let of = |kind, numbers: &[i128]| LargeFunction { kind, large: 1, small: 0 }.apply_text(numbers);
        for count in 1..=numbers.len() {
            let numbers = &numbers[..count];
            let piece = |number| numbers.iter().map(|of| LargeFunction { kind: LargeKind::Piece { number }, large: 1, small: 0 }.apply(&[*of]) as i128).sum();
            assert_eq!(of(LargeKind::Pieces { scale: 0 }, &[0, 1, 2, 3].map(piece)), to_bytes(numbers.iter().sum()));
        }
        assert_eq!(of(LargeKind::Pieces { scale: 0 }, &[0, 0, 0, i64::MAX as i128]), b"");
    }

    #[test]
    fn closest_floats() {
        for number in [0, 1, -7, 1 << 53, (1 << 53) + 1, 123_456_789_012_345_678_901, -LARGEST] {
            for scale in [0, 2, 22, 23, 38] {
                assert_eq!(to_float(number, scale), format!("{number}e-{scale}").parse::<f64>().unwrap(), "{number} with {scale}");
            }
        }
    }

    #[test]
    fn from_texts() {
        let of = |text: &str| parse::parsed(text.as_bytes(), 25, 2);
        let largest = "99999999999999999999999.99";
        assert_eq!([of("1.005"), of(" -1.005 "), of("1e3"), of(".5"), of(largest), of(&largest.replace('.', "")), of("1.2.3"), of(""), of("-")], [Some(101), Some(-101), Some(100_000), Some(50), Some(10i128.pow(25) - 1), None, None, None, None]);
    }

    #[test]
    fn printed_with_a_point() {
        assert_eq!([printed(-5, 2), printed(0, 0), printed(10i128.pow(38) - 1, 6), printed(-(10i128.pow(37)), 37)], ["-0.05", "0", "99999999999999999999999999999999.999999", "-1.0000000000000000000000000000000000000"]);
    }
}
