//! Functions of a single float. Generated code does the same with SIMD, in `generate/floats.rs`.

use crate::{ColumnType, math::{self, Trigonometric}, plan::power_of_ten};
use backend::floats::{narrowed, or_nan64, widened};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FloatFunction {
    /// Without its sign.
    Abs,
    /// To this many digits after the point, or before it if that's negative. If two numbers are equally close, it's the one further
    /// away from 0. At most [`MOST_DIGITS`].
    Round(i32),
    /// The closest whole number that isn't larger, or isn't smaller.
    Floor,
    Ceil,
    /// Without the digits after the point.
    Truncate,
    SquareRoot,
    /// `e` to the power of it.
    Exponential,
    /// NaN for negative numbers, like the root.
    Logarithm,
    /// With another base.
    Logarithm2,
    Logarithm10,
    CubeRoot,
    /// NaN where there's no result, such as for the sine of infinity.
    Trigonometric(Trigonometric),
}

/// The largest power of ten that is a float.
pub const MOST_DIGITS: i32 = 308;

/// From here on, all floats are whole numbers.
pub const ALL_WHOLE: f64 = (1u64 << 53) as f64;

impl FloatFunction {
    /// Of the bits of a float that is stored like this. The result is as well.
    pub fn apply(self, bits: i64, ty: ColumnType) -> i64 {
        let is_narrow = ty == ColumnType::Int32;
        if is_narrow && self == FloatFunction::Abs {
            // Even a signaling NaN stays the same.
            return bits & i32::MAX as i64;
        }
        let bits = if is_narrow { widened(bits as u32) } else { bits as u64 };
        let float = f64::from_bits(bits);
        let result = match self {
            FloatFunction::Abs => bits & i64::MAX as u64,
            FloatFunction::Round(digits) => or_nan64(rounded(float, digits), &[bits]),
            FloatFunction::Floor => or_nan64(float.floor(), &[bits]),
            FloatFunction::Ceil => or_nan64(float.ceil(), &[bits]),
            FloatFunction::Truncate => or_nan64(float.trunc(), &[bits]),
            // As exact as if it was calculated with 32 bits, if it's rounded to that.
            FloatFunction::SquareRoot => or_nan64(float.sqrt(), &[bits]),
            FloatFunction::Exponential => math::exponential(&mut math::Simple, bits),
            FloatFunction::Logarithm => math::logarithm(&mut math::Simple, bits),
            FloatFunction::Logarithm2 => math::logarithm_2(&mut math::Simple, bits),
            FloatFunction::Logarithm10 => math::logarithm_10(&mut math::Simple, bits),
            FloatFunction::CubeRoot => math::cube_root(&mut math::Simple, bits),
            FloatFunction::Trigonometric(function) => function.of(&mut math::Simple, bits),
        };
        if is_narrow { narrowed(result) as i32 as i64 } else { result as i64 }
    }
}

/// Goes by the exact value, as DuckDB does. 2.675 is a bit less than that as a float, so it becomes 2.67 and not 2.68, although the
/// closest float to a hundred times as much is 267.5.
fn rounded(float: f64, digits: i32) -> f64 {
    let (size, one) = (float.abs(), power_of_ten(digits.unsigned_abs()));
    // How many units of the last digit it is, and whether it's a bit less than that.
    let (units, is_less) = if digits < 0 {
        let units = size / one;
        (units, units.mul_add(-one, size) < 0.0)
    } else {
        let units = size * one;
        (units, size.mul_add(one, -units) < 0.0)
    };
    // There's no room for more digits, and calculating could only make it worse.
    if units >= ALL_WHOLE {
        return float;
    }
    let mut whole = units.round();
    if whole - units == 0.5 && is_less {
        whole -= 1.0;
    }
    (if digits < 0 { whole * one } else { whole / one }).copysign(float)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounding() {
        let round = |float: f64, digits| f64::from_bits(FloatFunction::Round(digits).apply(float.to_bits() as i64, ColumnType::Int64) as u64);
        for (float, digits, expected) in [
            (2.5, 0, 3.0), (-2.5, 0, -3.0), (0.49999999999999994, 0, 0.0), (2.675, 2, 2.67), (-2.675, 2, -2.67), (1.005, 2, 1.0), (0.125, 2, 0.13), (1.5, 308, 1.5), (0.1, 17, 0.1),
            (155.0, -1, 160.0), (-1250.5, -2, -1300.0), (4.0, -1, 0.0), (1e300, 20, 1e300), (1e300, -2, 1e300), (f64::INFINITY, 2, f64::INFINITY), (f64::NEG_INFINITY, -2, f64::NEG_INFINITY),
            // DuckDB returns 98731019816893.95 here.
            (98731019816893.97, 2, 98731019816893.97),
        ] {
            assert_eq!(round(float, digits), expected, "{float} with {digits}");
        }
        assert_eq!(round(-0.4, 0).to_bits(), (-0.0f64).to_bits());
        assert!(round(f64::NAN, 2).is_nan());
        let narrow = |float: f32, digits| f32::from_bits(FloatFunction::Round(digits).apply(float.to_bits() as i32 as i64, ColumnType::Int32) as u32);
        assert_eq!([narrow(1.45, 1), narrow(2.675, 2), narrow(-0.25, 1), narrow(1e38, 5), narrow(16777216.0, -1)], [1.5, 2.67, -0.3, 1e38, 16777220.0]);
    }
}
