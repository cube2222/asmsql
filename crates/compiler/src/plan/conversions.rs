//! Converting between floats and other numbers.

use crate::{Type, unsigned};
use backend::floats::{narrowed, widened};

/// The closest float to it.
pub fn power_of_ten(exponent: impl Into<u32>) -> f64 {
    format!("1e{}", exponent.into()).parse().unwrap()
}

/// Whether some value of a type has no counterpart in another one, where at least one of the two is a float.
pub fn conversion_can_fail(from: Type, to: Type) -> bool {
    from.is_float() && to != Type::Float64
}

/// The closest value of another type, where at least one of the two is a float. `None` if there is none: a number that's
/// too large, but also NaN if the other type isn't a float.
///
/// If two are equally close, a decimal is the one further away from 0, and a whole number the even one, as in DuckDB.
pub fn converted(value: i64, from: Type, to: Type) -> Option<i64> {
    let bits = match from {
        Type::Float32 => widened(value as u32),
        Type::Float64 => value as u64,
        Type::UInt64 => (unsigned(value) as f64).to_bits(),
        _ => (value as f64 / power_of_ten(from.scale())).to_bits(),
    };
    let float = f64::from_bits(bits);
    match to {
        Type::Float64 => Some(bits as i64),
        Type::Float32 => {
            let result = narrowed(bits) as i32;
            (!f32::from_bits(result as u32).is_infinite() || float.is_infinite()).then_some(result as i64)
        }
        Type::UInt64 => {
            let rounded = float.round_ties_even();
            (0.0..2f64.powi(64)).contains(&rounded).then_some(rounded as u64 as i64 ^ i64::MIN)
        }
        _ => {
            let is_decimal = matches!(to, Type::Decimal { .. });
            let rounded = if is_decimal { (float * power_of_ten(to.scale())).round() } else { float.round_ties_even() };
            (!rounded.is_nan() && to.limits().contains(rounded as i128)).then_some(rounded as i64)
        }
    }
}
