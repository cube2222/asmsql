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

use crate::{Arithmetic, Type};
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
    /// `+`, `-` or `*`. The numbers of a sum have the same scale. With `is_swapped`, the second one comes first. If the result needs more than 38 digits, it's an empty text,
    /// and whoever uses it has to look at that.
    Calculated { op: Arithmetic, scale: u8, is_swapped: bool },
    /// The closest float with 64 bits, given how many digits come after the point.
    Float { scale: u8 },
}

impl LargeFunction {
    pub fn ty(self) -> Type {
        match self.kind {
            LargeKind::Same { scale } | LargeKind::Calculated { scale, .. } => Type::LargeDecimal { digits: 38, scale },
            LargeKind::Float { .. } => Type::Float64,
        }
    }

    /// As text.
    pub fn apply_text(self, numbers: &[i128]) -> Vec<u8> {
        match (self.kind, numbers) {
            (LargeKind::Same { .. }, [number]) => to_bytes(*number),
            (LargeKind::Calculated { op, is_swapped, .. }, [first, second]) => {
                let (left, right) = if is_swapped { (*second, *first) } else { (*first, *second) };
                let result = match op {
                    Arithmetic::Add => left.checked_add(right),
                    Arithmetic::Subtract => left.checked_sub(right),
                    Arithmetic::Multiply => left.checked_mul(right),
                    _ => unreachable!("these aren't for large decimals"),
                };
                result.filter(|result| result.unsigned_abs() <= LARGEST as u128).map_or(vec![], to_bytes)
            }
            _ => unreachable!("it has another number of values, or it isn't text"),
        }
    }

    /// As a number.
    pub fn apply(self, numbers: &[i128]) -> i64 {
        let (LargeKind::Float { scale }, [number]) = (self.kind, numbers) else { unreachable!("it's text") };
        let float: f64 = format!("{number}e-{scale}").parse().expect("it's a number");
        float.to_bits() as i64
    }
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

/// Writes one with this many digits after the point, like all other decimals.
pub fn write(f: &mut dyn fmt::Write, number: i128, scale: u8) -> fmt::Result {
    if scale == 0 {
        return write!(f, "{number}");
    }
    let (size, one, width) = (number.unsigned_abs(), 10u128.pow(scale as u32), scale as usize);
    write!(f, "{}{}.{:0width$}", if number < 0 { "-" } else { "" }, size / one, size % one)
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
    fn printed_with_a_point() {
        let written = |number, scale| {
            let mut text = String::new();
            write(&mut text, number, scale).unwrap();
            text
        };
        assert_eq!([written(-5, 2), written(0, 0), written(10i128.pow(38) - 1, 6), written(-(10i128.pow(37)), 37)], ["-0.05", "0", "99999999999999999999999999999999.999999", "-1.0000000000000000000000000000000000000"]);
    }
}
