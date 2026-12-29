//! `UBIGINT`, the only type of whole numbers without a sign that isn't stored as a larger one with a sign.
//!
//! What's stored is the number minus 2^63. That's in the same order, so everything that only compares doesn't have to know about it. All others are calculations with the stored
//! number, which are written down here:
//!
//! ```text
//! u is stored as x = u - 2^63
//!
//! u + 1, u - v, ...       (x + 2^63) + 1 as a decimal, which has 128 bits if it needs them
//! u % 100, u // 100       of x, and then what 2^63 adds to that
//! u >> 3                  x // 2^3 + 2^60
//! ~u                      -1 - x
//! u & v                   the same for the bits, which only differ from those of x in the first one
//! ```

use super::{expression::not, types::{calculation, compare, constant, converted, converted_float, either, float, float_calculation, is_null, long, quotient, unless}, unsupported};
use crate::{Arithmetic, Bounds, Comparison, Expr, ExprKind, Result, Type};

/// The one that's stored for 0. As an unsigned number, it's 2^63.
const FIRST: i64 = i64::MIN;

/// Enough for all of them, and a sign.
const DECIMAL: Type = Type::Decimal { digits: 20, scale: 0 };

/// The number that's stored.
fn stored(value: Expr) -> Expr {
    converted(value, Type::Int64)
}

/// The value for which this is stored.
fn of_stored(number: Expr) -> Expr {
    converted(number, Type::UInt64)
}

/// The value with these 64 bits, as a number with a sign.
pub fn of_bits(bits: Expr) -> Expr {
    calculation(Arithmetic::Xor, bits, long(FIRST), Type::UInt64)
}

/// The same number with a sign, so that anything can be calculated with it. Constants from 2^63 on stay a calculation, because only the planner decides what has 128 bits.
pub fn signed(value: Expr) -> Expr {
    // If it had a sign before, there's nothing to calculate.
    if let ExprKind::Arithmetic { op: Arithmetic::Add, left, right } = &value.kind && constant(right) == Some(FIRST) {
        let number = converted((**left).clone(), DECIMAL);
        if left.bounds(&|_| Bounds::UNKNOWN).min >= 0 {
            return number;
        }
        // It still has to fail if it's negative. That can't just be a part of the calculation, because sums leave out what's added and subtracted again.
        let is_negative = compare(Comparison::Lt, (**left).clone(), long(0));
        if let Ok(number) = is_negative.and_then(|is_negative| unless(is_negative, "a negative number doesn't fit in UBIGINT", number)) {
            return number;
        }
    }
    calculation(Arithmetic::Subtract, stored(value), long(FIRST), DECIMAL)
}

/// The number that's stored, as something whose sum can have 128 bits.
pub fn as_decimal(value: Expr) -> Expr {
    converted(value, Type::Decimal { digits: 19, scale: 0 })
}

/// The sum of all numbers or their average, given the sum of what's [stored](as_decimal) for them, and how many there are.
pub fn of_sum(stored: Expr, count: Expr, is_average: bool) -> Expr {
    const SUM: Type = Type::Decimal { digits: 38, scale: 0 };
    let sum = calculation(Arithmetic::Subtract, stored, calculation(Arithmetic::Multiply, count.clone(), long(FIRST), SUM), SUM);
    if is_average { quotient(sum, count).expect("they are numbers") } else { sum }
}

/// The opposite, for a whole number of any other type. Fails if it's negative or too large.
pub fn of_signed(number: Expr) -> Expr {
    // Without going through a decimal, which may need 128 bits.
    if let ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract), left, right } = &number.kind && let Some(stored) = stored_in(left) {
        return calculation(*op, stored, (**right).clone(), Type::UInt64);
    }
    stored_in(&number).map_or_else(|| calculation(Arithmetic::Add, number.clone(), long(FIRST), Type::UInt64), of_stored)
}

/// If this is what [`signed`] returns, the stored number that it's made from.
fn stored_in(number: &Expr) -> Option<Expr> {
    match &number.kind {
        ExprKind::Arithmetic { op: Arithmetic::Subtract, left, right } if number.ty == DECIMAL && constant(right) == Some(FIRST) => Some((**left).clone()),
        _ => None,
    }
}

/// All 64 bits, as a number with a sign.
pub fn bits(value: Expr) -> Expr {
    match &value.kind {
        ExprKind::Arithmetic { op: Arithmetic::Xor, left, right } if constant(right) == Some(FIRST) => (**left).clone(),
        _ => calculation(Arithmetic::Xor, stored(value), long(FIRST), Type::Int64),
    }
}

/// Whether it's at least 2^63.
fn is_large(value: &Expr) -> Expr {
    let first = |number: i64| Expr::constant((number >= 0) as i64, Type::Boolean);
    let number = stored(value.clone());
    constant(&number).map_or_else(|| Expr::compare(Comparison::Ge, number.clone(), long(0)), first)
}

/// A constant.
pub fn known(number: u64) -> Expr {
    Expr::constant(number as i64 ^ FIRST, Type::UInt64)
}

/// Compares it with a whole number that has a sign. That's exact, and doesn't need more than 64 bits:
///
/// - What would be stored for the other side is known if that isn't negative. Otherwise, it's the one for 0, and then `<` and `>=` are still right.
/// - `=` and `<=` aren't, if this side is 0. So there's one more condition for these, which keeps the first one as a key for a join.
pub fn compare_signed(op: Comparison, value: Expr, other: Expr) -> Expr {
    if let Comparison::Ne | Comparison::Gt = op {
        return not(compare_signed(op.negated(), value, other));
    }
    let other = converted(other, Type::Int64);
    let is_negative = Expr::compare(Comparison::Lt, other.clone(), long(0));
    let key = Expr::case(is_negative.clone(), known(0), of_signed(other));
    let condition = Expr::compare(op, value.clone(), key);
    match op {
        // If this side is null, so is the result.
        Comparison::Eq | Comparison::Le => condition.and(not(is_negative).or(value.is_null())),
        _ => condition,
    }
}

/// The closest float with this type.
pub fn to_float(value: Expr, ty: Type) -> Expr {
    let (is_large, bits) = (is_large(&value), bits(value));
    // Half of a large one fits. Its last bit also stands for the one that's cut off, so that it's still rounded in the right direction.
    let half = calculation(Arithmetic::And, calculation(Arithmetic::Floor, bits.clone(), long(2), Type::Int64), long(i64::MAX), Type::Int64);
    let half = calculation(Arithmetic::Or, half, calculation(Arithmetic::And, bits.clone(), long(1), Type::Int64), Type::Int64);
    let large = float_calculation(Arithmetic::Multiply, converted_float(half, ty), float(2.0, ty));
    either(is_large, large, converted_float(bits, ty))
}

/// The closest number to a float with 64 bits. Fails if there's none.
pub fn of_float(value: Expr) -> Expr {
    let limit = float(2f64.powi(63), Type::Float64);
    let small = of_signed(converted_float(value.clone(), Type::Int64));
    let large = of_stored(converted_float(float_calculation(Arithmetic::Subtract, value.clone(), limit.clone()), Type::Int64));
    either(Expr::compare(Comparison::Ge, value.float_order(), limit.float_order()), large, small)
}

/// `//` or `%` with a constant that's at least 1. The result has a sign.
pub fn divided(op: Arithmetic, value: Expr, divisor: i64) -> Option<Expr> {
    // Larger ones would need more than 64 bits on the way, and the number itself doesn't fit.
    if !(2..=1 << 62).contains(&divisor) {
        return None;
    }
    let by = |op, number: Expr| calculation(op, number, long(divisor), Type::Int64);
    let plus = |number: Expr, more: u64| calculation(Arithmetic::Add, number, long(more as i64), Type::Int64);
    let (whole, rest) = ((1 << 63) / divisor as u64, (1 << 63) % divisor as u64);
    let number = stored(value);
    // What's left of both together can be enough for one more, but not for two.
    let left = plus(by(Arithmetic::Modulo, number.clone()), rest);
    let is_enough = || constant(&left).map_or_else(|| Expr::compare(Comparison::Ge, left.clone(), long(divisor)), |left| Expr::constant((left >= divisor) as i64, Type::Boolean));
    Some(match op {
        Arithmetic::Remainder if rest == 0 => by(Arithmetic::Modulo, number),
        Arithmetic::Remainder => either(is_enough(), by(Arithmetic::Subtract, left.clone()), left.clone()),
        _ if rest == 0 => plus(by(Arithmetic::Floor, number), whole),
        _ => {
            let quotient = plus(by(Arithmetic::Floor, number), whole);
            either(is_enough(), plus(quotient.clone(), 1), quotient)
        }
    })
}

/// `&`, `|`, `xor`, `<<` or `>>`, where the left side is one, or either of them for the first three.
pub fn calculated_bits(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    if is_null(&left) || is_null(&right) {
        return Ok(Expr::null(Type::UInt64));
    }
    if let Arithmetic::ShiftLeft | Arithmetic::ShiftRight = op {
        let Some(by) = constant(&right) else { return unsupported("moving the bits of a UBIGINT by a number that isn't a constant") };
        return shifted(op, left, by);
    }
    let bits = |side: Expr| if side.ty == Type::UInt64 { self::bits(side) } else { converted(side, Type::Int64) };
    // Then the first bit doesn't matter.
    let mask = [&left, &right].into_iter().find_map(|side| constant(side).filter(|mask| side.ty != Type::UInt64 && *mask >= 0));
    if op == Arithmetic::And && let Some(mask) = mask {
        let value = if left.ty == Type::UInt64 { left } else { right };
        return Ok(of_signed(calculation(op, stored(value), long(mask), Type::Int64)));
    }
    Ok(of_bits(calculation(op, bits(left), bits(right), Type::Int64)))
}

fn shifted(op: Arithmetic, value: Expr, by: i64) -> Result<Expr> {
    let number = stored(value.clone());
    let calculate = |op, number: Expr, other: i64| calculation(op, number, long(other), Type::Int64);
    Ok(match (op, by) {
        (_, 0) => value,
        (Arithmetic::ShiftRight, 1..=62) => of_signed(calculate(Arithmetic::Add, calculate(Arithmetic::Floor, number, 1 << by), 1 << (63 - by))),
        // The divisor needs one more bit than others.
        (Arithmetic::ShiftRight, 63) => of_signed(calculate(Arithmetic::Add, calculate(Arithmetic::Floor, calculate(Arithmetic::Floor, number, 1 << 62), 2), 1)),
        // Nothing is left.
        (Arithmetic::ShiftRight, _) => of_signed(either(value.is_null(), Expr::null(Type::Int64), long(0))),
        // Everything from 2^(64 - by) on is too large, and then either of these fails.
        (_, 1..=62) => calculation(Arithmetic::Multiply, calculate(Arithmetic::Add, number, i64::MAX - ((1 << (63 - by)) - 1)), long(1 << by), Type::UInt64),
        _ => return unsupported(format!("moving the bits of a UBIGINT by {by}")),
    })
}

/// `~`
pub fn flipped(value: Expr) -> Expr {
    of_stored(calculation(Arithmetic::Subtract, long(-1), stored(value), Type::Int64))
}
