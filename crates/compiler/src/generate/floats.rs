//! Calculations with vectors of floats: four with 32 bits, or two with 64. Loops over single rows also use these, and only
//! look at the first lane, so that they get the same results.

use crate::{Arithmetic, ColumnType, Comparison, FloatFunction, Type, floats::ALL_WHOLE, math, plan::power_of_ten};
use backend::{Builder, D2, Q, S4, Val};

fn is_narrow(ty: ColumnType) -> bool {
    ty == ColumnType::Int32
}

/// The same float in both lanes.
fn all(f: &mut Builder, float: f64) -> Val<D2> {
    f.constant([float.to_bits(); 2])
}

/// `divisor` is the right side, if that's a constant.
pub fn arithmetic(f: &mut Builder, op: Arithmetic, ty: ColumnType, left: Val<Q>, right: Val<Q>, divisor: Option<f64>) -> Val<Q> {
    let ((l, r), (left, right)) = ((left.cast::<S4>(), right.cast::<S4>()), (left.cast::<D2>(), right.cast::<D2>()));
    match (op, is_narrow(ty)) {
        (Arithmetic::Add, true) => f.fadd_4s(l, r).cast(),
        (Arithmetic::Add, false) => f.fadd_2d(left, right).cast(),
        (Arithmetic::Subtract, true) => f.fsub_4s(l, r).cast(),
        (Arithmetic::Subtract, false) => f.fsub_2d(left, right).cast(),
        (Arithmetic::Multiply, true) => f.fmul_4s(l, r).cast(),
        (Arithmetic::Multiply, false) => f.fmul_2d(left, right).cast(),
        (Arithmetic::Divide, true) => f.fdiv_4s(l, r).cast(),
        (Arithmetic::Divide, false) => f.fdiv_2d(left, right).cast(),
        (Arithmetic::Remainder, true) => {
            let (l, r) = (widened(f, l), widened(f, r));
            let rest = [0, 1].map(|i| f.remainder_2d(l[i], r[i]));
            narrowed(f, rest).cast()
        }
        (Arithmetic::Remainder, false) => {
            // The quotient could be too large for a float. Multiples of the right side make the left one smaller first,
            // without changing what's left in the end. If they are infinite, they don't do anything.
            let multiples = match divisor.map(f64::abs) {
                Some(1.0..) => vec![],
                Some(divisor @ 1e-150..) => vec![all(f, divisor * 2f64.powi(500))],
                _ => {
                    let factor = all(f, 2f64.powi(700));
                    let large = f.fmul_2d(right, factor);
                    vec![f.fmul_2d(large, factor), large]
                }
            };
            let rest = multiples.into_iter().fold(left, |rest, multiple| f.remainder_2d(rest, multiple));
            f.remainder_2d(rest, right).cast()
        }
        (Arithmetic::Power, true) => {
            let (l, r) = (widened(f, l), widened(f, r));
            let powers = [0, 1].map(|i| math::power(f, l[i], r[i]));
            narrowed(f, powers).cast()
        }
        (Arithmetic::Power, false) => math::power(f, left, right).cast(),
        (Arithmetic::Angle, true) => {
            let (l, r) = (widened(f, l), widened(f, r));
            let angles = [0, 1].map(|i| math::angle_of_point(f, l[i], r[i]));
            narrowed(f, angles).cast()
        }
        (Arithmetic::Angle, false) => math::angle_of_point(f, left, right).cast(),
        (Arithmetic::Floor | Arithmetic::Modulo | Arithmetic::And | Arithmetic::Or | Arithmetic::Xor | Arithmetic::ShiftLeft | Arithmetic::ShiftRight, _) => unreachable!("these are for whole numbers"),
    }
}

pub fn of_narrow(f: &mut Builder, function: FloatFunction, floats: Val<S4>) -> Val<S4> {
    match function {
        FloatFunction::Abs => f.fabs_4s(floats),
        FloatFunction::Floor => f.frintm_4s(floats),
        FloatFunction::Ceil => f.frintp_4s(floats),
        FloatFunction::Truncate => f.frintz_4s(floats),
        FloatFunction::SquareRoot => f.fsqrt_4s(floats),
        FloatFunction::Round(0) => f.frinta_4s(floats),
        // In between, 32 bits aren't enough.
        FloatFunction::Round(_) | FloatFunction::Exponential | FloatFunction::Logarithm | FloatFunction::Logarithm2 | FloatFunction::Logarithm10 | FloatFunction::CubeRoot | FloatFunction::Trigonometric(_) => {
            let results = widened(f, floats).map(|floats| of_wide(f, function, floats));
            narrowed(f, results)
        }
    }
}

pub fn of_wide(f: &mut Builder, function: FloatFunction, floats: Val<D2>) -> Val<D2> {
    match function {
        FloatFunction::Abs => f.fabs_2d(floats),
        FloatFunction::Floor => f.frintm_2d(floats),
        FloatFunction::Ceil => f.frintp_2d(floats),
        FloatFunction::Truncate => f.frintz_2d(floats),
        FloatFunction::SquareRoot => f.fsqrt_2d(floats),
        FloatFunction::Round(0) => f.frinta_2d(floats),
        FloatFunction::Round(digits) => rounded(f, floats, digits),
        FloatFunction::Exponential => math::exponential(f, floats),
        FloatFunction::Logarithm => math::logarithm(f, floats),
        FloatFunction::Logarithm2 => math::logarithm_2(f, floats),
        FloatFunction::Logarithm10 => math::logarithm_10(f, floats),
        FloatFunction::CubeRoot => math::cube_root(f, floats),
        FloatFunction::Trigonometric(function) => function.of(f, floats),
    }
}

/// See [`FloatFunction::apply`].
fn rounded(f: &mut Builder, floats: Val<D2>, digits: i32) -> Val<D2> {
    let (size, one, zero) = (f.fabs_2d(floats), all(f, power_of_ten(digits.unsigned_abs())), f.constant([0; 2]));
    // The number of units of the last digit, and whether it was rounded up. What's left after subtracting is exact.
    let (units, is_less) = if digits < 0 {
        let units = f.fdiv_2d(size, one);
        let rest = f.fmls_2d(size, units, one);
        (units, f.fcmgt_2d(zero, rest))
    } else {
        let units = f.fmul_2d(size, one);
        let rest = f.fmls_2d(units, size, one);
        (units, f.fcmgt_2d(rest, zero))
    };
    let whole = f.frinta_2d(units);
    // In the middle between two whole numbers, that decides.
    let distance = f.fsub_2d(whole, units);
    let (half, unit) = (all(f, 0.5), all(f, 1.0));
    let is_middle = f.fcmeq_2d(distance, half);
    let is_wrong = f.and::<D2>(is_middle, is_less);
    let more = f.and::<D2>(is_wrong, unit);
    let whole = f.fsub_2d(whole, more);
    let result = if digits < 0 { f.fmul_2d(whole, one) } else { f.fdiv_2d(whole, one) };
    let limit = all(f, ALL_WHOLE);
    let has_no_room = f.fcmge_2d(units, limit);
    let result = f.select::<D2>(has_no_room, size, result);
    let bits = f.constant::<D2>([i64::MAX as u64; 2]);
    f.select(bits, result, floats)
}

pub fn widened(f: &mut Builder, floats: Val<S4>) -> [Val<D2>; 2] {
    [f.fcvtl_2d(floats), f.fcvtl2_2d(floats)]
}

pub fn narrowed(f: &mut Builder, floats: [Val<D2>; 2]) -> Val<S4> {
    let first = f.fcvtn_2s(floats[0]);
    f.fcvtn2_4s(first, floats[1])
}

/// Where a float with 64 bits is too large for 32, although it isn't infinite.
pub fn is_too_large(f: &mut Builder, floats: Val<D2>) -> Val<D2> {
    // The first one that isn't rounded down to the largest one with 32 bits.
    let limit = all(f, 2f64.powi(128) - 2f64.powi(103));
    let infinity = all(f, f64::INFINITY);
    let (is_large, is_finite) = (f.facge_2d(floats, limit), f.facgt_2d(infinity, floats));
    f.and(is_large, is_finite)
}

/// From whole numbers with this many digits after the point.
pub fn from_numbers(f: &mut Builder, numbers: Val<D2>, scale: u8) -> Val<D2> {
    let floats = f.scvtf_2d(numbers);
    if scale == 0 {
        return floats;
    }
    // Multiplying with 0.1 wouldn't be exact.
    let one = all(f, power_of_ten(scale));
    f.fdiv_2d(floats, one)
}

/// Rounds to numbers of a type, and tells where they fit.
pub fn to_numbers(f: &mut Builder, floats: Val<D2>, to: Type) -> (Val<D2>, Val<D2>) {
    let rounded = if let Type::Decimal { scale, .. } = to {
        let one = all(f, power_of_ten(scale));
        let scaled = if scale == 0 { floats } else { f.fmul_2d(floats, one) };
        f.frinta_2d(scaled)
    } else {
        f.frintn_2d(floats)
    };
    // Not all limits are floats, but if one isn't, the number after it is.
    let limits = to.limits();
    let is_float = |number: i128| number as f64 as i128 == number;
    let (min, max) = (limits.min as i128, limits.max as i128 + 1);
    assert!(is_float(max) && (is_float(min) || is_float(min - 1)));
    let above = if is_float(min) {
        let min = all(f, min as f64);
        f.fcmge_2d(rounded, min)
    } else {
        let before = all(f, (min - 1) as f64);
        f.fcmgt_2d(rounded, before)
    };
    let max = all(f, max as f64);
    let below = f.fcmgt_2d(max, rounded);
    (f.fcvtzs_2d(rounded), f.and(above, below))
}

/// Compares floats by their order, in which NaN is larger than everything else. All bits of a lane are set where that holds.
pub fn compare(f: &mut Builder, op: Comparison, ty: ColumnType, left: Val<Q>, right: Val<Q>, right_can_be_nan: bool) -> Val<Q> {
    match op {
        Comparison::Eq => {
            let same = equal(f, ty, left, right);
            if !right_can_be_nan {
                return same;
            }
            let numbers = [left, right].map(|side| equal(f, ty, side, side));
            let any: Val<Q> = f.orr(numbers[0], numbers[1]);
            let both_nan = f.not_q(any);
            f.orr(same, both_nan)
        }
        Comparison::Lt if right_can_be_nan => is_less(f, ty, left, right),
        Comparison::Gt if right_can_be_nan => is_less(f, ty, right, left),
        // Instructions say no if one of the two is NaN, which is right if that's the left one.
        Comparison::Lt if is_narrow(ty) => f.fcmgt_4s(right.cast(), left.cast()).cast(),
        Comparison::Lt => f.fcmgt_2d(right.cast(), left.cast()).cast(),
        Comparison::Le if !right_can_be_nan && is_narrow(ty) => f.fcmge_4s(right.cast(), left.cast()).cast(),
        Comparison::Le if !right_can_be_nan => f.fcmge_2d(right.cast(), left.cast()).cast(),
        Comparison::Ne | Comparison::Le | Comparison::Gt | Comparison::Ge => {
            let opposite = compare(f, op.negated(), ty, left, right, right_can_be_nan);
            f.not_q(opposite)
        }
    }
}

/// Never for NaN.
fn equal(f: &mut Builder, ty: ColumnType, left: Val<Q>, right: Val<Q>) -> Val<Q> {
    if is_narrow(ty) { f.fcmeq_4s(left.cast(), right.cast()).cast() } else { f.fcmeq_2d(left.cast(), right.cast()).cast() }
}

/// Whether the left one is a number, and the right one isn't at most that. That's also the case if the right one is NaN.
fn is_less(f: &mut Builder, ty: ColumnType, left: Val<Q>, right: Val<Q>) -> Val<Q> {
    let is_number = equal(f, ty, left, left);
    let is_at_least: Val<Q> = if is_narrow(ty) { f.fcmge_4s(left.cast(), right.cast()).cast() } else { f.fcmge_2d(left.cast(), right.cast()).cast() };
    f.bic_q(is_number, is_at_least)
}
