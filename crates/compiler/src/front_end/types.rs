//! The types of results, and conversions between types. Mostly as in DuckDB, except that we don't have integers
//! with less than 32 or more than 64 bits.

use super::{blobs, integers, intervals::{self, Interval, is_interval}, json, lists, maps, structs, unsigned, unsupported, zones};
use crate::{
    Arithmetic, Bounds, Column, Comparison, Error, Exact, Expr, ExprKind, FloatFunction, IntervalKind, JsonFunction, Pad, Result, RowFunction, Stretches, Substring, TextFunction, TextList, Trim, Type, ZoneFunction, ZoneKind,
    calendar::DAY, converted as closest, float_order, floats::MOST_DIGITS,
    from_float_order, json_values::Form, large::{self, LARGEST}, math::Trigonometric, parse_text, plan::power_of_ten, text::{LONGEST_REPEATED, MOST_PADDED, cannot_convert, no_result},
};
use std::{cmp::Ordering, sync::Arc};

pub const MAX_DIGITS: u8 = 38;

/// How many digits a type needs as a decimal, and how many of them come after the point.
pub fn digits(ty: Type) -> Option<(u8, u8)> {
    match ty {
        Type::Int32 => Some((10, 0)),
        Type::Int64 => Some((19, 0)),
        Type::Small(small) => digits(small.stored()),
        Type::Decimal { digits, scale } => Some((digits, scale)),
        Type::Boolean | Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) | Type::Time | Type::TimeNs | Type::Interval(_) | Type::Float32 | Type::Float64 | Type::Text | Type::Blob | Type::Json | Type::List(_) | Type::Struct(_) | Type::Map(_) | Type::LargeDecimal { .. } => None,
        // Calculating with it takes some more, see `unsigned.rs`.
        Type::UInt64 => None,
    }
}

pub fn is_number(ty: Type) -> bool {
    digits(ty).is_some()
}

/// The same, also if it isn't stored as itself.
pub fn is_exact_number(ty: Type) -> bool {
    is_number(ty) || ty == Type::UInt64
}

pub fn scale(ty: Type) -> u8 {
    ty.scale()
}

/// The type that both sides get if at least one of them is a float.
fn common_float(left: Type, right: Type) -> Option<Type> {
    let can_be_float = |ty: Type| ty.is_float() || is_exact_number(ty);
    match (left, right) {
        (Type::Float64, other) | (other, Type::Float64) if can_be_float(other) => Some(Type::Float64),
        (Type::Float32, other) | (other, Type::Float32) if can_be_float(other) => Some(Type::Float32),
        _ => None,
    }
}

/// The number of a constant. An infinite date has none, because nothing can be calculated with it, see [`infinite`].
pub fn constant(expr: &Expr) -> Option<i64> {
    if let ExprKind::Constant(value) = expr.kind && !expr.ty.is_infinite(value) { Some(value) } else { None }
}

/// If it's a constant date or timestamp that's infinite: the same one as another type.
pub fn infinite(expr: &Expr, ty: Type) -> Option<Expr> {
    let ExprKind::Constant(value) = expr.kind else { return None };
    ty.infinity().filter(|_| expr.ty.is_infinite(value)).map(|infinity| Expr::constant(if value > 0 { infinity } else { -infinity }, ty))
}

pub fn is_null(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Composite(columns) => is_null(&columns[0]),
        kind => *kind == ExprKind::Null,
    }
}

/// Whether it's a null with a certain type, such as the result of a subquery that can't have any rows. A plain `NULL` counts as an `INTEGER`, so nothing tells it from a null of that.
pub fn is_typed_null(expr: &Expr) -> bool {
    is_null(expr) && expr.ty != Type::Int32
}

/// The type that some values have in common, given how to find that for two of them. A null only counts if its type fits, and an empty list only if nothing else has a type.
fn common_of<'a>(values: impl Iterator<Item = &'a Expr> + Clone, common: impl Fn(Type, Type) -> Result<Type>) -> Result<Type> {
    let mut types = values.clone().filter(|value| !is_null(value) && !lists::fits_any(value)).map(|value| value.ty);
    let nulls = || values.clone().filter(|value| is_typed_null(value)).map(|value| value.ty);
    let any = || values.clone().find(|value| !is_null(value)).or(values.clone().next()).map_or(Type::Int32, |value| value.ty);
    let first = types.next().or_else(|| nulls().next()).unwrap_or_else(any);
    let ty = types.try_fold(first, &common)?;
    Ok(nulls().fold(ty, |ty, null| common(ty, null).unwrap_or(ty)))
}

/// A null fits next to values of any type. Its own one only counts if both have one in common.
fn with_same_type([left, right]: [Expr; 2]) -> [Expr; 2] {
    let (left_ty, right_ty) = (left.ty, right.ty);
    let next_to = |side: Expr, other: Type| if is_null(&side) && !(is_typed_null(&side) && common(side.ty, other).is_ok()) { Expr::null(other) } else { side };
    [next_to(left, right_ty), next_to(right, left_ty)]
}

/// The number that's stored for a value with 64 bits plus or minus an offset that isn't negative. If the result doesn't fit, it's the last number in
/// that direction.
pub fn limited_sum(op: Arithmetic, value: Expr, offset: i64) -> Expr {
    let (is_beyond, last, most) = if op == Arithmetic::Add { (Comparison::Gt, i64::MAX, i64::MAX - offset) } else { (Comparison::Lt, i64::MIN, i64::MIN + offset) };
    let number = |number: i64| Expr::constant(number, Type::Int64);
    let is_too_far = Expr::compare(is_beyond, value.clone(), number(most));
    Expr::case_if_needed(is_too_far, number(last), calculation(op, value, number(offset), Type::Int64))
}

/// Calculates it right away if both sides are constants, unless that fails.
pub(super) fn calculation(op: Arithmetic, left: Expr, right: Expr, ty: Type) -> Expr {
    if is_null(&left) || is_null(&right) {
        return Expr::null(ty);
    }
    let result = constant(&left).zip(constant(&right)).map(|(left, right)| op.apply(left, right));
    match result.filter(|result| ty.limits().contains(*result)) {
        Some(result) => Expr::constant(result as i64, ty),
        None => Expr::arithmetic(op, left, right, ty),
    }
}

/// The same number with more digits after the point, as a decimal with this many digits in total.
fn rescaled(value: Expr, total: u8, to: u8) -> Expr {
    // The largest power of 10 that fits in 64 bits.
    const MOST: u8 = 18;
    let from = scale(value.ty);
    if from == to {
        return value;
    }
    let next = to.min(from + MOST);
    let factor = Expr::constant(10i64.pow((next - from) as u32), Type::Int64);
    let scaled = calculation(Arithmetic::Multiply, value, factor, Type::Decimal { digits: if next == to { total } else { MAX_DIGITS }, scale: next });
    rescaled(scaled, total, to)
}

/// From a float to another type, or the other way around.
pub(super) fn converted_float(value: Expr, ty: Type) -> Expr {
    if value.ty == ty {
        return value;
    }
    if is_null(&value) {
        return Expr::null(ty);
    }
    if let Some(number) = value.large_constant() {
        let float: f64 = format!("{number}e-{}", scale(value.ty)).parse().expect("it's a number");
        return converted_float(self::float(float, Type::Float64), ty);
    }
    match constant(&value).and_then(|number| exactly_converted(number, value.ty, ty)) {
        Some(number) => Expr::constant(number, ty),
        None if value.ty == Type::UInt64 => unsigned::to_float(value, ty),
        None if ty == Type::UInt64 => unsigned::of_float(converted_float(value, Type::Float64)),
        None => value.convert(ty),
    }
}

/// The same as [`closest`] for a constant. With more than about 15 digits, dividing the digits of a decimal rounds twice, so the result can be the float next to
/// the closest one. Then `x = 25240886.583138626` wouldn't find the float that's printed like this.
fn exactly_converted(number: i64, from: Type, to: Type) -> Option<i64> {
    const EXACT: u64 = 1 << f64::MANTISSA_DIGITS;
    match from {
        Type::Decimal { scale, .. } if to.is_float() && number.unsigned_abs() > EXACT => {
            let float: f64 = format!("{number}e-{scale}").parse().expect("it's a number");
            closest(float.to_bits() as i64, Type::Float64, to)
        }
        _ => closest(number, from, to),
    }
}

/// Of two floats with the same type.
pub(super) fn float_calculation(op: Arithmetic, left: Expr, right: Expr) -> Expr {
    let ty = left.ty;
    if is_null(&left) || is_null(&right) {
        return Expr::null(ty);
    }
    match (constant(&left), constant(&right)) {
        (Some(left), Some(right)) => Expr::constant(op.apply_to_floats(left, right, ty.stored()), ty),
        // Multiplying is faster, and just as exact for powers of two.
        (None, Some(divisor)) if op == Arithmetic::Divide && let Some(inverse) = exact_inverse(divisor, ty) => {
            Expr::float_arithmetic(Arithmetic::Multiply, left, Expr::constant(inverse, ty))
        }
        _ => Expr::float_arithmetic(op, left, right),
    }
}

/// `1 / float`, if it's not rounded.
fn exact_inverse(float: i64, ty: Type) -> Option<i64> {
    let one = closest(1, Type::Int32, ty)?;
    let inverse = Arithmetic::Divide.apply_to_floats(one, float, ty.stored());
    let is_power_of_two = float & ((1 << if ty == Type::Float32 { 23 } else { 52 }) - 1) == 0;
    let is_normal = inverse & ty.stored().infinity() != 0;
    (is_power_of_two && is_normal && Arithmetic::Divide.apply_to_floats(one, inverse, ty.stored()) == float).then_some(inverse)
}

/// `/`, which always returns a float.
pub fn quotient(left: Expr, right: Expr) -> Result<Expr> {
    let [left, right] = [left, right].map(Expr::without_small);
    let [left, right] = with_same_type([left, right]);
    let [left, right] = [left, right].map(|side| if side.ty == Type::UInt64 { converted_float(side, Type::Float64) } else { side });
    if let Some(ty) = common_float(left.ty, right.ty) {
        let [left, right] = [left, right].map(|side| converted_float(side, ty));
        return Ok(float_calculation(Arithmetic::Divide, left, right));
    }
    if !is_number(left.ty) || !is_number(right.ty) {
        return unsupported(format!("dividing {} by {}", left.ty, right.ty));
    }
    // Without their points, dividing the numbers gives the same if both have as many digits after them. That's faster, and
    // only rounds once.
    let (l, r) = (scale(left.ty), scale(right.ty));
    let without_point = |side: Expr, times: u8| {
        let float = converted_float(converted(side, Type::Int64), Type::Float64);
        let factor = Expr::constant(power_of_ten(times).to_bits() as i64, Type::Float64);
        if times == 0 { float } else { float_calculation(Arithmetic::Multiply, float, factor) }
    };
    Ok(float_calculation(Arithmetic::Divide, without_point(left, r.saturating_sub(l)), without_point(right, l.saturating_sub(r))))
}

/// `//` isn't for floats and decimals, but `%` is.
pub fn arithmetic(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    if [&left, &right].iter().any(|side| matches!(side.ty, Type::Small(_))) {
        return integers::calculated([left, right], |[left, right]| arithmetic(op, left, right));
    }
    if is_interval(left.ty) || is_interval(right.ty) {
        return intervals::arithmetic(op, left, right);
    }
    if left.ty.is_time_of_day() || right.ty.is_time_of_day() {
        return with_time_of_day(op, left, right);
    }
    if left.ty.zone().or(right.ty.zone()).is_some() {
        return zones::arithmetic(op, left, right);
    }
    // A date with a null isn't about two dates.
    let [left, right] = if is_day(left.ty) || is_day(right.ty) { [left, right] } else { with_same_type([left, right]) };
    if let Some(ty) = common_float(left.ty, right.ty).filter(|_| op != Arithmetic::Divide) {
        let [left, right] = [left, right].map(|side| converted_float(side, ty));
        return Ok(float_calculation(op, left, right));
    }
    if [left.ty, right.ty].contains(&Type::UInt64) {
        return with_unsigned(op, left, right);
    }
    if op == Arithmetic::Subtract && is_day(left.ty) && is_day(right.ty) && [left.ty, right.ty] != [Type::Date; 2] {
        return Ok(calculation(op, timestamp(left), timestamp(right), Type::Interval(IntervalKind::Days)));
    }
    let ty = match (left.ty, op, right.ty) {
        (Type::Int32, _, Type::Int32) => Type::Int32,
        (Type::Int32 | Type::Int64, _, Type::Int32 | Type::Int64) => Type::Int64,
        (Type::Date, Arithmetic::Add | Arithmetic::Subtract, Type::Int32 | Type::Int64) => Type::Date,
        (Type::Int32 | Type::Int64, Arithmetic::Add, Type::Date) => Type::Date,
        (Type::Date, Arithmetic::Subtract, Type::Date) => Type::Int64,
        // Such as a `HUGEINT`.
        (l, Arithmetic::Divide, r) if let (Some((a, 0)), Some((b, 0))) = (digits(l), digits(r)) => Type::Decimal { digits: a.max(b), scale: 0 },
        (l, _, r) => {
            if op == Arithmetic::Divide {
                return unsupported(format!("`//` with {l} and {r}, as it's only for whole numbers"));
            }
            let (Some(l), Some(r)) = (digits(l), digits(r)) else { return unsupported(format!("calculating with {l} and {r}")) };
            return decimal(op, left, right, l, r);
        }
    };
    Ok(calculation(op, left, right, ty))
}

/// The same if one side is a `UBIGINT`, or both.
fn with_unsigned(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    // The usual reason for these are hashes, such as in `hash(id) % 100`.
    if op.divides() && left.ty == Type::UInt64 && matches!(right.ty, Type::Int32 | Type::Int64) && let Some(result) = constant(&right).and_then(|divisor| unsigned::divided(op, left.clone(), divisor)) {
        return Ok(result);
    }
    let [left, right] = [left, right].map(|side| if side.ty == Type::UInt64 { unsigned::signed(side) } else { side });
    // There's no `//` for decimals.
    let [left, right] = if op == Arithmetic::Divide { [cast(left, Type::Int64)?, cast(right, Type::Int64)?] } else { [left, right] };
    arithmetic(op, left, right)
}

/// The same if one side is the time of a day. Next to a date or a timestamp, it's an interval itself.
fn with_time_of_day(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    match (left.ty, op, right.ty) {
        (a, Arithmetic::Subtract, b) if a.is_time_of_day() && b.is_time_of_day() => {
            // An interval has microseconds.
            let [left, right] = [left, right].map(|time| as_time(time, Type::Time));
            Ok(calculation(op, left, right, Type::Interval(IntervalKind::Time)))
        }
        (ty, Arithmetic::Add | Arithmetic::Subtract, Type::TimeNs) if is_moment(ty) => {
            let ty = ty.zone().map_or(Type::TimestampNs, Type::TimestampTzNs);
            Ok(calculation(op, moment_or_date(left, ty), right, ty))
        }
        (ty, Arithmetic::Add | Arithmetic::Subtract, Type::Time) if is_moment(ty) => {
            let left = if ty == Type::Date { timestamp(left) } else { left };
            arithmetic(op, left, converted(right, Type::Interval(IntervalKind::Time)))
        }
        (time, Arithmetic::Add, ty) if time.is_time_of_day() && is_moment(ty) => with_time_of_day(op, right, left),
        (l, _, r) => unsupported(format!("calculating with {l} and {r}")),
    }
}

fn decimal(op: Arithmetic, left: Expr, right: Expr, l: (u8, u8), r: (u8, u8)) -> Result<Expr> {
    if op != Arithmetic::Multiply {
        let scale = l.1.max(r.1);
        // A sum can have one more, but not what's left after dividing.
        let digits = (scale + (l.0 - l.1).max(r.0 - r.1) + (op != Arithmetic::Remainder) as u8).min(MAX_DIGITS);
        let [left, right] = [left, right].map(|side| rescaled(side, digits, scale));
        return Ok(calculation(op, left, right, Type::Decimal { digits, scale }));
    }
    let (digits, scale) = (l.0 + r.0, l.1 + r.1);
    if is_null(&left) || is_null(&right) {
        return Ok(Expr::null(Type::Decimal { digits: digits.min(MAX_DIGITS), scale: scale.min(MAX_DIGITS) }));
    }
    if scale > MAX_DIGITS {
        return unsupported(format!("decimals with {scale} digits after the point"));
    }
    // As in PostgreSQL, this only fails with more than 38 digits. In DuckDB, it already does with more than 18, if neither side has more.
    Ok(calculation(op, left, right, Type::Decimal { digits: digits.min(MAX_DIGITS), scale }))
}

pub fn negative(value: Expr) -> Result<Expr> {
    if let Type::Small(_) = value.ty {
        return integers::calculated([value], |[value]| negative(value));
    }
    if value.ty.is_float() {
        // The negative of 0 is -0, unlike `0 - 0`.
        let zero = Expr::constant(value.ty.stored().min(), value.ty);
        return Ok(float_calculation(Arithmetic::Subtract, zero, value));
    }
    if is_interval(value.ty) {
        return Interval::of(value).negated().value();
    }
    if value.ty == Type::UInt64 {
        return negative(unsigned::signed(value));
    }
    if digits(value.ty).is_none() {
        return unsupported(format!("the negative of {}", value.ty));
    }
    if let Some(number) = value.large_constant() {
        // The smallest whole number has a positive one that doesn't fit.
        let is_whole = number == i64::MIN.unsigned_abs() as i128 && scale(value.ty) == 0;
        return Ok(Expr::decimal(-number, if is_whole { Type::Int64 } else { value.ty }));
    }
    let ty = value.ty;
    Ok(calculation(Arithmetic::Subtract, Expr::constant(0, ty), value, ty))
}

/// A function of a float, which is calculated right away for constants.
fn of_float(function: FloatFunction, value: Expr) -> Expr {
    match constant(&value) {
        Some(number) => Expr::constant(function.apply(number, value.ty.stored()), value.ty),
        None => Expr::of_float(function, value),
    }
}

/// Whether a float is neither infinite nor NaN.
pub fn is_finite(value: Expr) -> Expr {
    let infinity = float(f64::INFINITY, value.ty);
    // NaN comes after all others.
    Expr::compare(Comparison::Lt, of_float(FloatFunction::Abs, value).float_order(), infinity.float_order())
}

/// `abs`
pub fn absolute(value: Expr) -> Result<Expr> {
    if let Type::Small(_) = value.ty {
        return integers::calculated([value], |[value]| absolute(value));
    }
    let ty = value.ty;
    if ty.is_float() {
        return Ok(of_float(FloatFunction::Abs, value));
    }
    if ty == Type::UInt64 {
        return Ok(value);
    }
    if !is_number(ty) {
        return unsupported(format!("`abs` of {ty}"));
    }
    Ok(match constant(&value).and_then(i64::checked_abs).filter(|size| ty.limits().contains(*size as i128)) {
        Some(size) => Expr::constant(size, ty),
        None => value.abs(),
    })
}

/// `round` to this many digits after the point, or before it if that's negative.
pub fn rounded(value: Expr, places: i32) -> Result<Expr> {
    if value.ty == Type::UInt64 {
        return if places >= 0 { Ok(value) } else { rounded(unsigned::signed(value), places) };
    }
    let ty = value.ty;
    if ty.is_float() {
        return if places.abs() <= MOST_DIGITS { Ok(of_float(FloatFunction::Round(places), value)) } else { unsupported(format!("rounding to {places} digits")) };
    }
    let Some((total, scale)) = digits(ty) else { return unsupported(format!("`round` of {ty}")) };
    if places >= scale as i32 {
        return Ok(value);
    }
    // Rounding up can take one more digit, unless some of those after the point are gone.
    let kept = places.max(0) as u8;
    let ty = if let Type::Decimal { .. } = ty { Type::Decimal { digits: (total + (scale == 0) as u8).min(MAX_DIGITS), scale: kept } } else { ty };
    let calculate = |op, value: Expr, constant: i64| calculation(op, value, Expr::constant(constant, Type::Int64), ty);
    match scale as i32 - places {
        removed if removed > total as i32 => Ok(calculate(Arithmetic::Multiply, value, 0)),
        // The largest power of 10 that fits in 64 bits.
        removed @ ..=18 => {
            let units = without_digits(value, removed as u8);
            Ok(if places < 0 { calculate(Arithmetic::Multiply, units, 10i64.pow(places.unsigned_abs())) } else { converted(units, ty) })
        }
        // The digits that the first step leaves are enough to round in the second one.
        _ => rounded(truncated(value, places + 18)?, places),
    }
}

/// `floor`, or `ceil` if it's `up`. Whole numbers become floats, as in PostgreSQL, DuckDB and DataFusion.
pub fn whole(value: Expr, up: bool) -> Result<Expr> {
    if value.ty.is_float() {
        return Ok(of_float(if up { FloatFunction::Ceil } else { FloatFunction::Floor }, value));
    }
    match digits(value.ty) {
        _ if matches!(value.ty, Type::Int32 | Type::Int64 | Type::UInt64) => Ok(converted_float(value, Type::Float64)),
        Some((_, 0)) => Ok(value),
        Some(_) if up => negative(whole(negative(value)?, false)?),
        Some((digits, scale)) => {
            // The largest power of 10 that fits in 64 bits. Rounding down twice is the same as once.
            let removed = scale.min(18);
            whole(with_constant(Arithmetic::Floor, value, 10i64.pow(removed as u32), Type::Decimal { digits, scale: scale - removed }), false)
        }
        None => unsupported(format!("rounding {}", value.ty)),
    }
}

/// `trunc`, which leaves out all but this many digits after the point.
pub fn truncated(value: Expr, places: i32) -> Result<Expr> {
    if value.ty == Type::UInt64 {
        return if places >= 0 { Ok(value) } else { truncated(unsigned::signed(value), places) };
    }
    let ty = value.ty;
    if ty.is_float() && places == 0 {
        return Ok(of_float(FloatFunction::Truncate, value));
    }
    if ty.is_float() && places.abs() <= MOST_DIGITS {
        // As in DuckDB, so 0.29 has 0.28 left, because 0.29 * 100 is a bit less than 29. Large numbers have nothing after the point.
        let factor = float(10f64.powi(places.abs()), ty);
        let (there, back) = if places > 0 { (Arithmetic::Multiply, Arithmetic::Divide) } else { (Arithmetic::Divide, Arithmetic::Multiply) };
        let units = of_float(FloatFunction::Truncate, float_calculation(there, value.clone(), factor.clone()));
        let is_large = compare(Comparison::Ge, absolute(value.clone())?, float(1e18, ty))?;
        let cut = float_calculation(back, units, factor);
        return Ok(if places > 0 { either(is_large, value, cut) } else { cut });
    }
    let Some((total, scale)) = digits(ty) else { return unsupported(format!("`trunc` of {ty}{}", if ty.is_float() { " to so many digits" } else { "" })) };
    let kept = places.max(0) as u8;
    match scale as i32 - places {
        ..=0 => Ok(value),
        removed if removed > total as i32 => Ok(Expr::case(value.clone().is_present(), Expr::constant(0, ty), Expr::null(ty))),
        removed if removed <= 18 => {
            let ty = if let Type::Decimal { digits, .. } = ty { Type::Decimal { digits, scale: kept } } else { ty };
            let units = with_constant(Arithmetic::Divide, value, 10i64.pow(removed as u32), ty);
            Ok(if places < 0 { with_constant(Arithmetic::Multiply, units, 10i64.pow(places.unsigned_abs()), ty) } else { units })
        }
        _ => truncated(truncated(value, places + 18)?, places),
    }
}

pub fn cast(value: Expr, ty: Type) -> Result<Expr> {
    use Type::*;
    match (value.ty, ty) {
        (from, to) if from == to => Ok(value),
        // This is only about the name.
        (from, to) if from.without_small() == to => Ok(value.without_small()),
        (_, Small(to)) => integers::cast(value, to, false),
        (Small(_), _) => cast(value.without_small(), ty),
        _ if is_null(&value) => Ok(Expr::null(ty)),
        (Struct(_), Struct(to)) => structs::cast(value, to, false),
        (Struct(_), Text) => structs::as_text(value),
        (Struct(_), Json) => structs::to_json(value),
        (Json, Struct(to)) => structs::of_json(value, to, false),
        (Map(_), Map(to)) => maps::cast(value, *to, false),
        (Struct(_), Map(to)) => maps::of_struct(value, *to, false),
        (Json, Map(to)) => maps::of_json(value, *to, false),
        (Map(_), Text) => maps::as_text(value),
        (Map(_), Json) => maps::to_json(value),
        (Struct(_) | Map(_), _) | (_, Struct(_) | Map(_)) => unsupported(format!("casting {} to {ty}", value.ty)),
        (Int32 | Int64 | UInt64 | Decimal { .. } | Float32 | Float64, Boolean) => against(Comparison::Ne, value, 0, 0),
        (Float32 | Float64, Int32 | Int64 | UInt64 | Decimal { .. } | Float32 | Float64) => Ok(converted_float(value, ty)),
        (Boolean | Int32 | Int64 | UInt64 | Decimal { .. }, Float32 | Float64) => Ok(converted_float(value, ty)),
        (Boolean | Int32 | Int64 | Decimal { scale: 0, .. }, UInt64) => Ok(unsigned::of_signed(value)),
        (Decimal { .. }, UInt64) => cast(cast(value, Decimal { digits: MAX_DIGITS, scale: 0 })?, ty),
        (UInt64, Int32 | Int64 | Decimal { .. }) => cast(unsigned::signed(value), ty),
        // A date is the number of days since 1970.
        (Boolean | Date, Int32 | Int64) | (Int32 | Int64, Int32 | Int64 | Date) => Ok(converted(value, ty)),
        (Boolean | Int32 | Int64 | Decimal { .. }, Decimal { digits, scale: to }) if scale(value.ty) < to => Ok(rescaled(value, digits, to)),
        (from @ (Boolean | Int32 | Int64 | Decimal { .. }), Int32 | Int64 | Decimal { .. }) if scale(from) == scale(ty) => Ok(converted(value, ty)),
        // The largest power of 10 that fits in 64 bits.
        (Decimal { scale: from, .. }, Int32 | Int64 | Decimal { .. }) if from - scale(ty) <= 18 => Ok(converted(without_digits(value, from - scale(ty)), ty)),
        // The digits that the first step leaves are enough to round in the second one.
        (Decimal { digits, scale: from }, Int32 | Int64 | Decimal { .. }) => {
            cast(calculation(Arithmetic::Divide, value, Expr::constant(10i64.pow(18), Type::Int64), Decimal { digits, scale: from - 18 }), ty)
        }
        (from, to) if is_moment(from) && is_moment(to) => Ok(moment_or_date(value, to)),
        // The local one.
        (from, Time) if is_moment(from) && from != Date => Ok(with_constant(Arithmetic::Modulo, moment_or_date(value, Timestamp), DAY, Time)),
        (from, TimeNs) if is_moment(from) && from.has_nanos() => Ok(with_constant(Arithmetic::Modulo, moment_or_date(value, TimestampNs), 1000 * DAY, TimeNs)),
        // The day can be too far away for nanoseconds.
        (from, TimeNs) if is_moment(from) && from != Date => Ok(as_time(cast(value, Time)?, ty)),
        (Time | TimeNs, Time | TimeNs) => Ok(as_time(value, ty)),
        (Interval(_), TimeNs) => Ok(as_time(cast(value, Time)?, ty)),
        (TimeNs, Interval(_)) => cast(as_time(value, Time), ty),
        // Without its days and months, which leaves the hours after them.
        (Interval(_), Time) => Ok(with_constant(Arithmetic::Modulo, self::Interval::of(value).null_together().micros, DAY, Time)),
        (Interval(_), Interval(kind)) => intervals::as_kind(value, kind),
        (Time, Interval(_)) => Ok(converted(value, Interval(IntervalKind::Time))),
        (List(_), List(to)) => lists::cast(value, *to, false),
        (List(_), Text) => lists::as_text(value),
        (Json, List(to)) => lists::of_json(value, *to, false),
        (List(_), _) | (_, List(_)) => unsupported(format!("casting {} to {ty}", value.ty)),
        (Text, Blob) => blobs::of_text(value),
        // Numbers would need an order of their bytes, and engines don't agree on one.
        (_, Blob) => unsupported(format!("casting {} to {ty}", value.ty)),
        (Blob, to) if to != Text => unsupported(format!("casting {} to {to}. `decode(b)` makes a text of it, if it's valid UTF-8", value.ty)),
        (Json, Text) => Ok(value.as_text(ty)),
        (Json, to) if to.can_be_large() => cast(text_of_json(value), to),
        (Json, to) if can_parse(to) => Ok(Expr::json(json_cast(to), value)),
        (Text, Json) if let ExprKind::Text(text) = &value.kind => match parse_text(text.bytes(), ty) {
            Some(_) => Ok(value.as_text(ty)),
            None => Err(Error::NotConverted(cannot_convert(text.bytes(), ty))),
        },
        (_, Text) => concat(vec![value]),
        (Text, Decimal { digits: 19.., .. }) if let ExprKind::Text(text) = &value.kind && let Some(number) = long_decimal(text.bytes(), ty) => Ok(number),
        // Then each text that needs it can have 128 bits, also constants.
        (Text, Decimal { digits: 19.., .. }) if let ExprKind::Case { condition, then, otherwise } = &value.kind => {
            let [then, otherwise] = [then, otherwise].map(|text| cast((**text).clone(), ty));
            Ok(Expr::case((**condition).clone(), then?, otherwise?))
        }
        // The text can already be wrong, such as JSON that isn't valid.
        (Text, Decimal { digits: 19.., .. }) if let ExprKind::Parsed { value: text, error } = &value.kind => {
            let number = cast((**text).clone(), ty)?;
            Ok(Expr { ty, kind: ExprKind::Parsed { value: Box::new(number), error: error.clone() } })
        }
        // Hardly anything fits in 64 bits then.
        (Text, Decimal { scale: 19.., .. }) => Ok(Expr::text_to_large(value, ty, false).as_small()),
        (Text, to) if can_parse(to) => Ok(Expr::parsed(value, to)),
        (Text, Interval(kind)) => intervals::of_text(value, kind, false),
        (from, to) => unsupported(format!("casting {from} to {to}")),
    }
}

/// The constant that a text stands for as a decimal with more than 18 digits, if it does.
pub fn long_decimal(text: &[u8], ty: Type) -> Option<Expr> {
    let Type::Decimal { digits: digits @ 19.., scale } = ty else { return None };
    large::parse::parsed(text, digits, scale).map(|number| Expr::decimal(number, ty))
}

/// The same, but null for what can't be converted.
pub fn try_cast(value: Expr, ty: Type) -> Result<Expr> {
    match (value.ty, ty) {
        (from, to) if from == to => Ok(value),
        (from, to) if from.without_small() == to => Ok(value.without_small()),
        (_, Type::Small(to)) => integers::cast(value, to, true),
        (Type::Small(_), _) => try_cast(value.without_small(), ty),
        // Nothing would tell a number that only needs more than 64 bits from one that can't be converted.
        (Type::Text, to) if to.can_be_large() => Ok(Expr::text_to_large(value, to, true).as_small()),
        (Type::Json, to) if to.can_be_large() => try_cast(text_of_json(value), to),
        (Type::Struct(_), Type::Struct(to)) => structs::cast(value, to, true),
        (Type::Json, Type::Struct(to)) => structs::of_json(value, to, true),
        (Type::Map(_), Type::Map(to)) => maps::cast(value, *to, true),
        (Type::Struct(_), Type::Map(to)) => maps::of_struct(value, *to, true),
        (Type::Json, Type::Map(to)) => maps::of_json(value, *to, true),
        (Type::Struct(_) | Type::Map(_), _) | (_, Type::Struct(_) | Type::Map(_)) => cast(value, ty),
        (Type::Text, to) if can_parse(to) => Ok(Expr::parsed_or_null(value, to)),
        (Type::Text, Type::Interval(kind)) => intervals::of_text(value, kind, true),
        (Type::Json, to) if can_parse(to) && to != Type::Text => Ok(Expr::json_or_null(json_cast(to), value)),
        (Type::Json, Type::List(to)) => lists::of_json(value, *to, true),
        (Type::List(_), Type::List(to)) => lists::cast(value, *to, true),
        // If calculating the value itself fails, that's still an error.
        (from, to) if cast(Expr::column(0, from), to)?.is_fallible() => cast_if_possible(value, to),
        (_, to) => cast(value, to),
    }
}

/// The cast of all values that the type can have, and null for the others. The former are all of those between two values, because a larger one never has a smaller
/// result. So this moves the others there, where nothing can fail, and only keeps those that are still the same:
///
/// ```text
/// CASE WHEN least(greatest(x, -2147483648), 2147483647) = x THEN CAST(least(greatest(x, -2147483648), 2147483647) AS INTEGER) END
/// ```
fn cast_if_possible(value: Expr, ty: Type) -> Result<Expr> {
    let from = value.ty;
    if is_null(&value) {
        return Ok(Expr::null(ty));
    }
    if ty.can_be_large() {
        let value = if from.is_float() { Expr::float_to_large(value.convert_to_double(), ty, true) } else { value.large_cast_or_null(ty) };
        return Ok(value.as_small());
    }
    let known = |number: i64| Expr::constant(number, from);
    let possible = |number: i64| cast(known(number), ty).ok().filter(|result| constant(result).is_some());
    if let Some(number) = constant(&value) {
        return Ok(possible(number).unwrap_or(Expr::null(ty)));
    }
    // Floats go by their order.
    let number = |number: i64| if from.is_float() { from_float_order(number, from.stored()) } else { number };
    let limits = if from.is_float() { Bounds::new(1 - from.stored().infinity(), from.stored().infinity() - 1) } else { from.limits() };
    let last = |end: i64| {
        // What's stored for 0.
        let (mut inside, mut outside) = (if from == Type::UInt64 { i64::MIN } else { 0 }, end);
        if possible(number(end)).is_some() {
            return end;
        }
        while inside.abs_diff(outside) > 1 {
            let middle = (inside as i128 + outside as i128) / 2;
            *if possible(number(middle as i64)).is_some() { &mut inside } else { &mut outside } = middle as i64;
        }
        inside
    };
    let [first, last] = [limits.min, limits.max].map(|end| known(number(last(end))));
    let near = Expr::extreme(false, Expr::extreme(true, value.clone(), first), last);
    let result = cast(near.clone(), ty)?;
    let is_same = |other: Expr| Expr::compare(Comparison::Eq, value.clone().ordered(), other.ordered());
    // Only another float can be infinite or not a number.
    let others = if ty == Type::Float32 { [f64::NAN, f64::INFINITY, f64::NEG_INFINITY].map(|other| float(other, from)).to_vec() } else { vec![] };
    let otherwise = others.into_iter().fold(Expr::null(ty), |otherwise, other| Expr::case(is_same(other.clone()), converted_float(other, ty), otherwise));
    Ok(Expr::case(is_same(near), result, otherwise))
}

/// What a value stands for, where numbers can have any size.
pub fn text_of_json(value: Expr) -> Expr {
    Expr::json(JsonFunction { path: [].into(), form: Form::Text }, value)
}

fn json_cast(ty: Type) -> JsonFunction {
    JsonFunction { path: [].into(), form: Form::Cast(ty) }
}

/// Powers of 10 above that don't fit in 64 bits.
fn can_parse(ty: Type) -> bool {
    scale(ty) <= 18 && !matches!(ty, Type::List(_) | Type::Struct(_) | Type::Map(_) | Type::Interval(_))
}

/// `||`: the text of all of them, one right after the other. Null if one of them is.
pub fn concat(parts: Vec<Expr>) -> Result<Expr> {
    if let Some(part) = parts.iter().find(|part| matches!(part.ty, Type::List(_) | Type::Struct(_) | Type::Map(_))) {
        return unsupported(format!("{} as text", part.ty));
    }
    let text = |part: Expr| match part.ty {
        intervals::PARTS | intervals::LARGE => Expr::of_text(TextFunction::IntervalText { is_large: part.ty == intervals::LARGE }, part),
        // The largest power of 10 that fits in 64 bits.
        ty if scale(ty) > 18 => part.large_to_text(),
        Type::Blob => blobs::printed(part),
        _ => part,
    };
    Ok(Expr::concat(parts.into_iter().map(text).collect()))
}

// ---- Medians and other quantiles ----

/// Whether there can be something between two values of this type.
pub fn has_middle(ty: Type) -> bool {
    is_number(ty) || ty.is_float() || is_time(ty)
}

/// The median, given the two values in the middle, of which the first one isn't larger. They are the same if there's only one.
///
/// As in DuckDB, the result is a float for whole numbers, and a timestamp for dates. It's also a float for decimals.
pub fn median(lower: Expr, upper: Expr) -> Expr {
    let ty = lower.ty;
    if intervals::has_parts(ty) {
        return Interval::between(lower, upper, float(0.5, Type::Float64));
    }
    let both = || [lower.clone(), upper.clone()];
    let whole = |value: Expr| value.cast(Type::Int64);
    let number = |number: i64| Expr::constant(number, Type::Int64);
    let add = |[left, right]: [Expr; 2]| Expr::arithmetic(Arithmetic::Add, left, right, Type::Int64);
    match ty {
        // Their sum always fits, so the result is only rounded once.
        Type::Int32 | Type::Decimal { .. } => {
            let sum = add(both().map(whole));
            let sum = if ty == Type::Int32 { sum } else { sum.cast(Type::Decimal { digits: 19, scale: scale(ty) }) };
            Expr::float_arithmetic(Arithmetic::Divide, sum.convert(Type::Float64), Expr::constant(2f64.to_bits() as i64, Type::Float64))
        }
        Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) | Type::Time | Type::TimeNs | Type::Interval(_) => {
            // Always rounded down. The sum of two timestamps may not fit, but that of their halves does.
            let to = if ty == Type::Date { Type::Timestamp } else { ty };
            let moments = both().map(|day| if ty == Type::Date { moment(day, to) } else { day });
            let halves = add(moments.clone().map(|moment| Expr::arithmetic(Arithmetic::Floor, moment, number(2), Type::Int64)));
            let rests = add(moments.clone().map(|moment| Expr::arithmetic(Arithmetic::Modulo, moment, number(2), Type::Int64)));
            let middle = add([halves, Expr::arithmetic(Arithmetic::Floor, rests, number(2), Type::Int64)]).cast(to);
            // Next to an infinite one, there's no middle, but they can both be infinite.
            let [lower, upper] = moments;
            if to.infinity().is_some() { Expr::case(Expr::compare(Comparison::Eq, lower.clone(), upper), lower, middle) } else { middle }
        }
        _ => {
            // Without calculating anything if there's only one, so that it stays exactly the same.
            let to = if ty == Type::Float32 { ty } else { Type::Float64 };
            let half = Expr::constant(if to == Type::Float32 { 0.5f32.to_bits() as i64 } else { 0.5f64.to_bits() as i64 }, to);
            let floats = both().map(|value| if ty == Type::Int64 { value.convert(to) } else { value });
            let [left, right] = floats.clone().map(|value| Expr::float_arithmetic(Arithmetic::Multiply, value, half.clone()));
            let [lower, _] = floats;
            Expr::case(Expr::compare(Comparison::Eq, both()[0].clone().ordered(), both()[1].clone().ordered()), lower, Expr::float_arithmetic(Arithmetic::Add, left, right))
        }
    }
}

/// The same for any place between two values. The distance is a float from 0 to 1.
pub fn between(lower: Expr, upper: Expr, distance: Expr) -> Expr {
    let ty = lower.ty;
    if intervals::has_parts(ty) {
        return Interval::between(lower, upper, distance);
    }
    if is_time(ty) {
        let to = if ty == Type::Date { Type::Timestamp } else { ty };
        return between_rounded(moment(lower, to), moment(upper, to), distance);
    }
    let float = |value: Expr| if value.ty == Type::Float64 { value } else { value.convert(Type::Float64) };
    let of = |op: Arithmetic, left: Expr, right: Expr| Expr::float_arithmetic(op, left, right);
    let [left, right] = [lower.clone(), upper.clone()].map(float);
    if !ty.is_float() {
        return of(Arithmetic::Add, left.clone(), of(Arithmetic::Multiply, of(Arithmetic::Subtract, right, left), distance));
    }
    // Also right for values that are infinite, or so large that their distance is.
    let number = |number: f64| Expr::constant(number.to_bits() as i64, Type::Float64);
    let is_lower = Expr::compare(Comparison::Eq, lower.clone().ordered(), upper.ordered()).or(Expr::compare(Comparison::Eq, distance.clone().ordered(), number(0.0).ordered()));
    let rest = of(Arithmetic::Subtract, number(1.0), distance.clone());
    let sum = of(Arithmetic::Add, of(Arithmetic::Multiply, left, rest), of(Arithmetic::Multiply, right, distance));
    Expr::case(is_lower, lower, if ty == Type::Float32 { sum.convert(ty) } else { sum })
}

/// The same, but rounded to the type of the values.
pub fn between_rounded(lower: Expr, upper: Expr, distance: Expr) -> Expr {
    let ty = lower.ty;
    if ty.is_float() || ty.is_text() {
        return between(lower, upper, distance);
    }
    let [left, right] = [lower, upper].map(|value| value.cast(Type::Int64));
    if matches!(ty, Type::Int32 | Type::Date | Type::Decimal { digits: ..=15, .. }) {
        // Floats have all of these numbers exactly, so it's the same as casting the result.
        return between(left, right, distance).convert(Type::Int64).cast(ty);
    }
    let whole = |op: Arithmetic, left: Expr, right: Expr| Expr::arithmetic(op, left, right, Type::Int64);
    let part = |of: Expr| Expr::float_arithmetic(Arithmetic::Multiply, of.convert(Type::Float64), distance.clone()).convert(Type::Int64);
    let near = whole(Arithmetic::Add, left.clone(), part(whole(Arithmetic::Subtract, right.clone(), left.clone())));
    // Between numbers that are so far apart that their distance may not fit, the last digits don't matter.
    let half = |value: Expr| whole(Arithmetic::Floor, value, Expr::constant(2, Type::Int64));
    let half_way = whole(Arithmetic::Subtract, half(right), half(left.clone()));
    let far = [(); 2].into_iter().fold(left, |sum, _| whole(Arithmetic::Add, sum, part(half_way.clone())));
    let is_near = Expr::compare(Comparison::Lt, half_way, Expr::constant(1 << 61, Type::Int64));
    Expr::case(is_near, near, far).cast(ty)
}

// ---- Dates and timestamps ----

pub(super) use crate::calendar::length_of_day;

pub fn is_day(ty: Type) -> bool {
    length_of_day(ty).is_some()
}

/// The same, but it can also have a time zone.
pub fn is_moment(ty: Type) -> bool {
    is_day(ty.without_zone())
}

/// The same, or the time of a day or an interval. Strings next to these are of their type.
pub fn is_time(ty: Type) -> bool {
    is_moment(ty) || ty.is_time_of_day() || is_interval(ty)
}

/// The time of a day in this unit, rounded down.
pub(super) fn as_time(value: Expr, ty: Type) -> Expr {
    match (value.ty, ty) {
        (Type::Time, Type::TimeNs) => from_units(value, 1000, ty),
        (Type::TimeNs, Type::Time) => with_constant(Arithmetic::Floor, value, 1000, ty),
        _ => value,
    }
}

/// How many units of the second type are in one of the first.
fn ratio(coarse: Type, fine: Type) -> i64 {
    length_of_day(fine).zip(length_of_day(coarse)).map(|(fine, coarse)| fine / coarse).expect("both are about days")
}

/// A whole number of units of time, which is the number for a timestamp if they are microseconds.
pub(super) fn with_constant(op: Arithmetic, value: Expr, constant: i64, ty: Type) -> Expr {
    match &value.kind {
        // Rounding down twice is the same as once.
        ExprKind::Arithmetic { op: Arithmetic::Floor, left, right } if op == Arithmetic::Floor
            && let Some(divisor) = self::constant(right).and_then(|divisor| divisor.checked_mul(constant)) =>
        {
            Expr::arithmetic(op, (**left).clone(), Expr::constant(divisor, Type::Int64), ty)
        }
        _ => calculation(op, value, Expr::constant(constant, Type::Int64), ty),
    }
}

/// A timestamp from a number of units, each of which is this many of the type's.
pub fn from_units(count: Expr, unit: i64, ty: Type) -> Expr {
    with_constant(Arithmetic::Multiply, count, unit, ty)
}

/// The same moment with another type. Without a time zone, it's a local time.
pub(super) fn moment_or_date(value: Expr, ty: Type) -> Expr {
    if value.ty.zone().or(ty.zone()).is_some() { zones::cast(value, ty) } else { moment(value, ty) }
}

/// The same moment with another type, or the last one before it that the type has. A date is midnight at its start. None of them has a time zone.
pub(super) fn moment(value: Expr, ty: Type) -> Expr {
    if let Some(infinite) = infinite(&value, ty) {
        return infinite;
    }
    match length_of_day(value.ty).cmp(&length_of_day(ty)) {
        Ordering::Less => { let unit = ratio(value.ty, ty); from_units(value, unit, ty) }
        Ordering::Equal => value,
        Ordering::Greater => { let unit = ratio(ty, value.ty); with_constant(Arithmetic::Floor, value, unit, ty) }
    }
}

pub(super) fn timestamp(value: Expr) -> Expr {
    moment(value, Type::Timestamp)
}

/// Without the time of day.
pub(super) fn date(value: Expr) -> Expr {
    moment(value, Type::Date)
}

/// The number for the same moment in another type, or `None` if it doesn't have that one. It can be too large for the type.
pub fn same_moment(number: i64, from: Type, to: Type) -> Option<i128> {
    if length_of_day(from) <= length_of_day(to) {
        return Some(number as i128 * ratio(from, to) as i128);
    }
    let unit = ratio(to, from);
    (number % unit == 0).then_some((number / unit) as i128)
}

/// Compares two moments, of which the first one has a smaller unit. This can't fail, unlike turning the second one into the type
/// of the first, which may be too far away for that.
fn compare_units(op: Comparison, fine: Expr, coarse: Expr) -> Expr {
    let (unit, ty) = (ratio(coarse.ty, fine.ty), coarse.ty);
    let calculate = |op, value: Expr, constant: i64| with_constant(op, value, constant, Type::Int64);
    // In the larger unit, rounded down and up. They are the same if nothing has to be cut off.
    let down = moment(fine.clone(), ty);
    let rest = calculate(Arithmetic::Modulo, fine, unit);
    let more = calculate(Arithmetic::Floor, calculate(Arithmetic::Add, rest, unit - 1), unit);
    let up = calculation(Arithmetic::Add, down.clone(), more, ty);
    match op {
        Comparison::Lt | Comparison::Ge => Expr::compare(op, down, coarse),
        Comparison::Le | Comparison::Gt => Expr::compare(op, up, coarse),
        Comparison::Eq => Expr::compare(op, down, coarse.clone()).and(Expr::compare(op, up, coarse)),
        Comparison::Ne => Expr::compare(op, down, coarse.clone()).or(Expr::compare(op, up, coarse)),
    }
}

/// The number divided by a power of 10. Rounds to the closest number, or to the one further away from 0 in the middle.
fn without_digits(value: Expr, digits: u8) -> Expr {
    let number = |number: i64| Expr::constant(number, Type::Int64);
    let ty = if value.ty.can_be_large() { Type::Decimal { digits: MAX_DIGITS, scale: 0 } } else { Type::Int64 };
    let calculate = |op, left: Expr, right: Expr| calculation(op, left, right, ty);
    let (factor, limits) = (10i64.pow(digits as u32), value.ty.limits());
    if limits.max.checked_add(factor / 2).is_some() {
        // After moving it away from 0 by half of that, cutting off the digits is right.
        let half = match constant(&value) {
            Some(value) => number(if value < 0 { -factor / 2 } else { factor / 2 }),
            None => Expr::case(Expr::compare(Comparison::Lt, value.clone(), Expr::constant(0, value.ty)), number(-factor / 2), number(factor / 2)),
        };
        return calculate(Arithmetic::Divide, calculate(Arithmetic::Add, value, half), number(factor));
    }
    // That could be too large.
    let quotient = calculate(Arithmetic::Divide, value.clone(), number(factor));
    let rest = calculate(Arithmetic::Multiply, calculate(Arithmetic::Remainder, value, number(factor)), number(2));
    // 1 or -1 from the middle on.
    calculate(Arithmetic::Add, quotient, calculate(Arithmetic::Divide, rest, number(factor)))
}

/// The same number as another type.
pub(super) fn converted(value: Expr, ty: Type) -> Expr {
    if let Some(infinite) = infinite(&value, ty) {
        return infinite;
    }
    // Then the calculation stays visible for whoever looks for one, such as comparisons with constants.
    let is_only_a_name = |from: Type| (from.stored(), from.limits()) == (ty.stored(), ty.limits());
    match (constant(&value), &value.kind) {
        (Some(number), _) if ty.limits().contains(number as i128) => Expr::constant(number, ty),
        _ if is_null(&value) => Expr::null(ty),
        (_, ExprKind::Cast(of)) if is_only_a_name(value.ty) && is_only_a_name(of.ty) => converted((**of).clone(), ty),
        // The planner only gives decimals 128 bits, so these have to stay some.
        (_, ExprKind::Arithmetic { .. }) if is_only_a_name(value.ty) && (!value.ty.can_be_large() || ty.can_be_large()) => Expr { ty, ..value },
        _ => value.cast(ty),
    }
}

pub fn compare(op: Comparison, left: Expr, right: Expr) -> Result<Expr> {
    let [left, right] = [left, right].map(Expr::without_small);
    if is_null(&left) || is_null(&right) {
        return Ok(Expr::null(Type::Boolean));
    }
    match (left.ty, right.ty) {
        (Type::Struct(_), Type::Struct(_)) | (Type::Map(_), Type::Map(_)) => return structs::compare(op, left, right),
        (Type::Struct(_) | Type::Map(_), _) | (_, Type::Struct(_) | Type::Map(_)) => return unsupported(format!("comparing {} with {}", left.ty, right.ty)),
        (Type::Json, Type::Json) => {}
        (Type::Json, _) => return json::compare(op, left, right),
        (_, Type::Json) => return json::compare(op.swapped(), right, left),
        (Type::Blob, Type::Text) => return compare(op, left, cast(right, Type::Blob)?),
        (Type::Text, Type::Blob) => return compare(op, cast(left, Type::Blob)?, right),
        (Type::List(_), Type::List(_)) => return lists::compare(op, left, right),
        (Type::Time, Type::TimeNs) | (Type::TimeNs, Type::Time) => return compare(op, as_time(left, Type::TimeNs), as_time(right, Type::TimeNs)),
        (Type::Interval(a), Type::Interval(b)) if [a, b] != [IntervalKind::Days; 2] => return intervals::compare(op, left, right),
        // Then nothing moves to the other side.
        (left_ty, right_ty) if is_moment(left_ty) && is_moment(right_ty) && (infinite(&left, left_ty).is_some() || infinite(&right, right_ty).is_some()) => {
            return Ok(match (infinite(&left, right_ty), infinite(&right, left_ty)) {
                (Some(left), None) => Expr::compare(op.swapped(), right, left),
                (_, right) => Expr::compare(op, left, right.expect("one of them is infinite")),
            });
        }
        _ => {}
    }
    if [left.ty, right.ty].contains(&Type::UInt64) && !left.ty.is_float() && !right.ty.is_float() {
        return match (any_constant(&left), any_constant(&right)) {
            (None, None) if left.ty == right.ty => Ok(Expr::compare(op, left, right)),
            (_, Some((number, digits))) if left.ty == Type::UInt64 => against(op, left, number, digits),
            (Some((number, digits)), _) if right.ty == Type::UInt64 => against(op.swapped(), right, number, digits),
            _ if matches!(right.ty, Type::Int32 | Type::Int64) => Ok(unsigned::compare_signed(op, left, right)),
            _ if matches!(left.ty, Type::Int32 | Type::Int64) => Ok(unsigned::compare_signed(op.swapped(), right, left)),
            _ => {
                let [left, right] = [left, right].map(|side| if side.ty == Type::UInt64 { unsigned::signed(side) } else { side });
                compare(op, left, right)
            }
        };
    }
    match (left.large_constant(), right.large_constant()) {
        (_, Some(number)) if is_number(left.ty) => return against(op, left, number, scale(right.ty)),
        (Some(number), _) if is_number(right.ty) => return against(op.swapped(), right, number, scale(left.ty)),
        _ => {}
    }
    if let Some(ty) = common_float(left.ty, right.ty) {
        return Ok(match (constant(&left), constant(&right)) {
            (None, Some(number)) if left.ty != ty && right.ty == ty => against_float(op, left, number, ty),
            (Some(_), None) => return compare(op.swapped(), right, left),
            _ => {
                let [left, right] = [left, right].map(|side| converted_float(side, ty));
                match constant(&right).and_then(|number| against_scaled(op, &left, number)) {
                    Some(condition) => condition,
                    None => Expr::compare(op, left.float_order(), right.float_order()),
                }
            }
        });
    }
    if is_moment(left.ty) && is_moment(right.ty) && left.ty.zone().or(right.ty.zone()).is_some() {
        let [left, right] = zones::alike([left, right]);
        let has_constant = constant(&left).or(constant(&right)).is_some();
        let [left, right] = if left.ty == right.ty && !has_constant { [left, right] } else { [left, right].map(zones::utc) };
        return if has_constant || left.ty != right.ty { compare(op, left, right) } else { Ok(Expr::compare(op, left, right)) };
    }
    let (left_day, right_day) = (length_of_day(left.ty), length_of_day(right.ty));
    match (constant(&left), constant(&right)) {
        (_, Some(number)) if left_day.is_some() && right_day.is_some() => {
            // In the smaller unit. The constant doesn't have to fit in its type, and what's calculated for the other side moves
            // over to it, so this can't fail either.
            let ty = if left_day < right_day { right.ty } else { left.ty };
            let number = same_moment(number, right.ty, ty).expect("the unit isn't larger");
            Ok(compared(op, moment(left, ty), number))
        }
        (Some(_), None) if left_day.is_some() && right_day.is_some() => compare(op.swapped(), right, left),
        (None, None) if left_day > right_day && left.ty == Type::TimestampNs && right_day.is_some() => Ok(compare_units(op, left, right)),
        (None, None) if left_day < right_day && right.ty == Type::TimestampNs && left_day.is_some() => Ok(compare_units(op.swapped(), right, left)),
        // It would have to be hundreds of thousands of years away for this to fail.
        (None, None) if left_day != right_day && left_day.is_some() && right_day.is_some() => {
            let [left, right] = [left, right].map(timestamp);
            Ok(Expr::compare(op, left, right))
        }
        (_, Some(number)) if left.ty == right.ty && matches!(left.ty, Type::Time | Type::TimeNs | Type::Interval(_)) => Ok(compared(op, left, number as i128)),
        (_, Some(number)) if is_number(left.ty) && is_number(right.ty) => against(op, left, number as i128, scale(right.ty)),
        (Some(number), _) if is_number(right.ty) && is_number(left.ty) => against(op.swapped(), right, number as i128, scale(left.ty)),
        _ if is_number(left.ty) && is_number(right.ty) => {
            let to = scale(left.ty).max(scale(right.ty));
            let [left, right] = [left, right].map(|side| rescaled(side, MAX_DIGITS, to));
            Ok(Expr::compare(op, left, right))
        }
        (Some(_), None) if left.ty == right.ty => compare(op.swapped(), right, left),
        _ if left.ty.is_text() && left.ty == right.ty => Ok(Expr::compare_texts(op, left, right)),
        _ if left.ty == right.ty => Ok(Expr::compare(op, left, right)),
        _ => unsupported(format!("comparing {} with {}", left.ty, right.ty)),
    }
}

/// The number of a constant without its point, and how many digits come after that.
pub fn any_constant(value: &Expr) -> Option<(i128, u8)> {
    if value.ty == Type::UInt64 {
        return Some((constant(value).map(crate::print::unsigned)? as i128, 0));
    }
    let is_possible = is_number(value.ty) || value.ty.is_large();
    Some((constant(value).map(i128::from).or_else(|| value.large_constant()).filter(|_| is_possible)?, scale(value.ty)))
}

/// Compares with a constant that has some digits after the point, and that doesn't have to be one that the
/// value's type can have.
pub fn against(op: Comparison, value: Expr, number: i128, digits_after: u8) -> Result<Expr> {
    if value.ty.is_float() {
        let number = float(number as f64 / 10f64.powi(digits_after as i32), value.ty);
        return Ok(Expr::compare(op, value.float_order(), number.float_order()));
    }
    if value.ty == Type::UInt64 {
        let (op, number) = to_scale(op, number, digits_after, 0);
        // What's stored is that much smaller.
        return Ok(compared(op, value, number - (1 << 63)));
    }
    if digits(value.ty).is_none() {
        return unsupported(format!("comparing {} with a number", value.ty));
    }
    let (op, number) = to_scale(op, number, digits_after, scale(value.ty));
    Ok(compared(op, value, number))
}

/// Compares a value with the number that stands for a constant. As far as possible, whatever is calculated moves to the
/// other side. Then the comparison is about a column, whose statistics can tell that no row passes.
fn compared(op: Comparison, value: Expr, number: i128) -> Expr {
    let (op, value, number) = without_constants(op, value, number);
    if let ExprKind::Abs(inner) = value.kind {
        return size_compared(op, *inner, number);
    }
    if let ExprKind::InZone { function, value } = &value.kind && function.kind != ZoneKind::Offset {
        return in_zone_compared(op, value, *function, number);
    }
    if let Some((value, start, end)) = without_rounding(&value, number) {
        return within(op, value, start, end);
    }
    // A constant that doesn't fit is still right for a value that turns out to be larger as well.
    if value.ty.can_be_large() && !is_inside(number) {
        let constant = Expr::of_large_constant(number.clamp(-HUGE, HUGE), scale(value.ty));
        return Expr::compare_large(op, value, constant);
    }
    let ((op, number), ty) = (fit(op, number, value.ty), value.ty);
    Expr::compare(op, value, Expr::constant(number, ty))
}

/// Compares what a time is in another zone. Local times aren't always in order, so this is about all times for which it's true, which can be some before a change of the offset, and
/// others after it.
fn in_zone_compared(op: Comparison, time: &Expr, function: ZoneFunction, number: i128) -> Expr {
    let number = number.clamp(-HUGE, HUGE);
    let (reaching, above) = (|| function.reaching(number), || function.reaching(number + 1));
    match op {
        Comparison::Ge => within_any(time, &reaching()),
        Comparison::Lt => outside_all(time, &reaching()),
        Comparison::Gt => within_any(time, &above()),
        Comparison::Le => outside_all(time, &above()),
        Comparison::Eq => within_any(time, &reaching().without(&above())),
        Comparison::Ne => outside_all(time, &reaching().without(&above())),
    }
}

/// Whether a number is in one of these stretches. The first conditions are about all of them together, because these can also be answered by statistics.
fn within_any(value: &Expr, Stretches(bounds): &Stretches) -> Expr {
    let against = |op, limit: i128| compared(op, value.clone(), limit);
    let [first, others @ ..] = &bounds[..] else { return against(NEVER.0, NEVER.1) };
    let (gaps, end) = others.as_chunks::<2>();
    let start = match end {
        [end] if end - first == 1 => return against(Comparison::Eq, *first),
        [end] => against(Comparison::Ge, *first).and(against(Comparison::Lt, *end)),
        _ => against(Comparison::Ge, *first),
    };
    gaps.iter().fold(start, |all, [end, next]| all.and(against(Comparison::Lt, *end).or(against(Comparison::Ge, *next))))
}

fn outside_all(value: &Expr, Stretches(bounds): &Stretches) -> Expr {
    let against = |op, limit: i128| compared(op, value.clone(), limit);
    let [first, others @ ..] = &bounds[..] else { return against(ALWAYS.0, ALWAYS.1) };
    let (gaps, end) = others.as_chunks::<2>();
    let start = match end {
        [end] if end - first == 1 => return against(Comparison::Ne, *first),
        [end] => against(Comparison::Lt, *first).or(against(Comparison::Ge, *end)),
        _ => against(Comparison::Lt, *first),
    };
    gaps.iter().fold(start, |all, [end, next]| all.or(against(Comparison::Ge, *end).and(against(Comparison::Lt, *next))))
}

/// Compares the number without its sign. This doesn't have to calculate it, so it can't fail either.
fn size_compared(op: Comparison, value: Expr, number: i128) -> Expr {
    let against = |op, number: i128| compared(op, value.clone(), number);
    // This is never true for negative numbers.
    let is_at_most = |number: i128| against(Comparison::Ge, -number).and(against(Comparison::Le, number));
    let is_more = |number: i128| against(Comparison::Lt, -number).or(against(Comparison::Gt, number));
    match op {
        Comparison::Le => is_at_most(number),
        Comparison::Lt => is_at_most(number - 1),
        Comparison::Gt => is_more(number),
        Comparison::Ge => is_more(number - 1),
        Comparison::Eq if number < 0 => is_at_most(number),
        Comparison::Ne if number < 0 => is_more(number),
        Comparison::Eq => against(Comparison::Eq, number).or(against(Comparison::Eq, -number)),
        Comparison::Ne => against(Comparison::Ne, number).and(against(Comparison::Ne, -number)),
    }
}

/// If larger numbers of something else never make the value smaller: that, its first number for which the value is at least
/// the constant, and the first one for which it's larger. For example, a year is 1995 from one day to another.
///
/// This also means that a comparison can't fail because a date is too large for a timestamp.
fn without_rounding(value: &Expr, number: i128) -> Option<(Expr, i128, i128)> {
    let limited = |number: i128| number.clamp(-HUGE, HUGE);
    match &value.kind {
        ExprKind::Arithmetic { op: Arithmetic::Floor, left, right } => {
            let unit = constant(right)? as i128;
            Some(((**left).clone(), limited(number.saturating_mul(unit)), limited((number + 1).saturating_mul(unit))))
        }
        ExprKind::Arithmetic { op: Arithmetic::Divide, left, right } if constant(right)? > 0 => {
            let unit = constant(right)? as i128;
            // Towards 0, so that has twice as many.
            let first = |number: i128| if number > 0 { limited(number.saturating_mul(unit)) } else { limited((number - 1).saturating_mul(unit) + 1) };
            Some(((**left).clone(), first(number), first(number + 1)))
        }
        ExprKind::OfDate { function, value } if function.is_growing() => {
            // There are more dates than months.
            let Bounds { min, max, .. } = Type::Date.limits();
            let first = |is_before: &dyn Fn(i128) -> bool| first((min, max), &|date| is_before(function.apply(date) as i128));
            Some(((**value).clone(), first(&|result| result < number), first(&|result| result <= number)))
        }
        // It's still the same number, unless this could fail.
        ExprKind::Cast(inner) if Exact::from(inner.ty.limits()).fits(value.ty.limits()) => Some(((**inner).clone(), number, number + 1)),
        _ => None,
    }
}

/// The first number for which this isn't true. It's one more than the largest if there's none.
fn first((min, max): (i64, i64), is_before: &dyn Fn(i64) -> bool) -> i128 {
    let (mut low, mut high) = (min as i128, max as i128 + 1);
    while low < high {
        let middle = (low + high).div_euclid(2);
        if is_before(middle as i64) { low = middle + 1 } else { high = middle }
    }
    low
}

/// A comparison with something that is the same for all numbers from `start` to just before `end`.
fn within(op: Comparison, value: Expr, start: i128, end: i128) -> Expr {
    let against = |op, limit: i128| compared(op, value.clone(), limit);
    match op {
        Comparison::Lt => against(Comparison::Lt, start),
        Comparison::Ge => against(Comparison::Ge, start),
        Comparison::Le => against(Comparison::Lt, end),
        Comparison::Gt => against(Comparison::Ge, end),
        Comparison::Eq if end - start == 1 => against(Comparison::Eq, start),
        Comparison::Ne if end - start == 1 => against(Comparison::Ne, start),
        // Several numbers or none.
        Comparison::Eq => against(Comparison::Ge, start).and(against(Comparison::Lt, end)),
        Comparison::Ne => against(Comparison::Lt, start).or(against(Comparison::Ge, end)),
    }
}

/// Compares a value of another type with a constant float, by finding out which of its numbers become a smaller float, and
/// which ones the same. This way, only whole numbers are compared, which can also be done with statistics.
fn against_float(op: Comparison, value: Expr, constant: i64, float: Type) -> Expr {
    let from = value.ty;
    let compared = against_growing(op, value.clone().ordered(), constant, float, from, &|number| {
        let value = if from.is_float() { from_float_order(number, from.stored()) } else { number };
        closest(value, from, float).expect("every number has a closest float")
    });
    compared.unwrap_or_else(|| Expr::compare(op, converted_float(value, float).float_order(), Expr::constant(constant, float).float_order()))
}

/// The same for such a value that's multiplied with a positive number or divided by one, such as `extract(epoch FROM t) < 1700000000` or `x / 10 > 5`.
fn against_scaled(op: Comparison, value: &Expr, number: i64) -> Option<Expr> {
    let ExprKind::FloatArithmetic { op: arithmetic @ (Arithmetic::Multiply | Arithmetic::Divide), left, right } = &value.kind else { return None };
    let (ExprKind::Convert(inner), &ExprKind::Constant(factor)) = (&left.kind, &right.kind) else { return None };
    let (from, float) = (inner.ty, value.ty);
    let one = float_order(closest(1, Type::Int32, float)?, float.stored());
    // Far away from what could make all results 0 or infinite.
    let is_usual = factor > 0 && (float_order(factor, float.stored()) - one).unsigned_abs() < one as u64 / 2;
    let of = |number| arithmetic.apply_to_floats(closest(number, from, float).expect("every number has a closest float"), factor, float.stored());
    if is_usual && !from.is_float() { against_growing(op, (**inner).clone(), number, float, from, &of) } else { None }
}

/// The same for anything that makes floats from the numbers of a type, where a larger number never has a smaller float. `None` if only numbers with more than 64 bits could reach
/// the constant, and the type has some.
fn against_growing(op: Comparison, number: Expr, constant: i64, float: Type, from: Type, of: &dyn Fn(i64) -> i64) -> Option<Expr> {
    let order = |number: i64| float_order(of(number), float.stored());
    let constant = float_order(constant, float.stored());
    let all = Column::widest(from);
    // The first number that's at least the constant, and the first larger one.
    let (start, end) = (first(all, &|number| order(number) < constant), first(all, &|number| order(number) <= constant));
    let is_known = !from.can_be_large() || [start, end].into_iter().all(is_inside);
    is_known.then(|| within(op, number, start, end))
}

/// A constant. Infinity if it's too large.
pub fn float(number: f64, ty: Type) -> Expr {
    // The bits have a sign, like all numbers with 32 bits.
    let bits = if ty == Type::Float32 { (number as f32).to_bits() as i32 as i64 } else { number.to_bits() as i64 };
    Expr::constant(bits, ty)
}

// ---- Functions of text ----

pub(super) fn long(number: i64) -> Expr {
    Expr::constant(number, Type::Int64)
}

fn characters(text: Expr) -> Expr {
    Expr::of_text(TextFunction::Characters, text)
}

/// One of two whole numbers.
pub(super) fn either(condition: Expr, then: Expr, otherwise: Expr) -> Expr {
    match constant(&condition) {
        Some(1) => then,
        Some(_) => otherwise,
        None => Expr::case(condition, then, otherwise),
    }
}

/// Whether a whole number is negative.
fn is_negative(number: &Expr) -> Expr {
    match constant(number) {
        Some(number) => Expr::constant((number < 0) as i64, Type::Boolean),
        None => Expr::compare(Comparison::Lt, number.clone(), long(0)),
    }
}

/// The value, unless there's none because the condition is true. As for a cast, a constant without a result is an error right away. Where the value is null
/// anyway, there's no error.
pub(super) fn unless(mut condition: Expr, error: &str, value: Expr) -> Result<Expr> {
    let is_known = |condition: &Expr| condition.find(|part| matches!(part.kind, ExprKind::Column(_) | ExprKind::Unknown)).is_empty();
    // Not everything is calculated while planning. Null is the same as false.
    let result = |condition: &Expr| match condition.simplified(&|_| unreachable!("there are no columns")).kind {
        ExprKind::Constant(result) => Some(result == 1),
        ExprKind::Null => Some(false),
        _ => None,
    };
    // Such as for `split_part(x, ',', 1)`, whatever `x` is.
    if is_known(&condition) && result(&condition) == Some(false) {
        return Ok(value);
    }
    if !value.strict_columns().is_subset(&condition.strict_columns()) {
        condition = condition.and(value.clone().is_present());
    }
    match is_known(&condition).then(|| result(&condition)).flatten() {
        Some(true) => return Err(Error::NoResult(error.into())),
        Some(false) => return Ok(value),
        None => {}
    }
    let error = Expr::text(&no_result(error)).rest();
    let error = Expr::case(condition, error, long(0));
    Ok(Expr { ty: value.ty, kind: ExprKind::Parsed { value: Box::new(value), error: Box::new(error) } })
}

const LONGEST: i64 = 1 << 40;

/// `substring`, also of bytes. As in DuckDB, a negative start counts from the end.
pub fn substring(text: Expr, start: Expr, len: Option<Expr>) -> Result<Expr> {
    if is_null(&text) || is_null(&start) {
        // Whatever the length is.
        return Ok(Expr::null(text.ty));
    }
    if constant(&start) == Some(1) && len.is_none() {
        return Ok(text);
    }
    if text.ty == Type::Blob && constant(&start) == Some(0) {
        // As for texts, that's also before the first one.
        return substring(text, long(1), len.map(|len| Expr::extreme(true, calculation(Arithmetic::Subtract, len, long(1), Type::Int64), long(0))));
    }
    let ty = text.ty;
    let numbers = [Some(&start), len.as_ref()].map(|number| number.map(constant));
    if ty != Type::Blob && let [Some(Some(start)), len @ (None | Some(Some(0..)))] = numbers {
        let len = len.flatten().map(|len| len as u64);
        return Ok(Expr::of_text(TextFunction::Substring(Substring::new(start, len)), text));
    }
    // No text is as long as that, and nothing overflows with it.
    let within = |number: Expr| match constant(&number) {
        Some(number) => long(number.min(LONGEST)),
        None if number.ty == Type::Int32 => number,
        None => either(compare(Comparison::Gt, number.clone(), long(LONGEST)).expect("both are numbers"), long(LONGEST), number),
    };
    let (start, len) = (within(start), len.map(within));
    let (size, part) = if ty == Type::Blob { (Expr::of_text(TextFunction::Length, text.clone()), RowFunction::Part) } else { (characters(text.clone()), RowFunction::Substring) };
    let of_text = |from: Expr, to: Expr| Expr::of_row(part, vec![text.as_text(Type::Text), from, to]).as_text(ty);
    // What comes before the start isn't there, but counts.
    let from = either(is_negative(&start), calculation(Arithmetic::Add, size, start.clone(), Type::Int64), calculation(Arithmetic::Subtract, start, long(1), Type::Int64));
    let Some(len) = len else { return Ok(of_text(from, long(RowFunction::NO_END))) };
    let to = calculation(Arithmetic::Add, from.clone(), len.clone(), Type::Int64);
    let result = of_text(from, to);
    unless(is_negative(&len), "the length of a substring is negative", result)
}

/// The first characters, or all but the last ones if the number is negative.
pub fn left(text: Expr, count: Expr) -> Result<Expr> {
    if let Some(count) = constant(&count) {
        return Ok(Expr::of_text(TextFunction::Substring(Substring::left(count)), text));
    }
    let to = either(is_negative(&count), calculation(Arithmetic::Add, characters(text.clone()), count.clone(), Type::Int64), count);
    Ok(Expr::of_row(RowFunction::Substring, vec![text, long(0), to]))
}

/// The last ones, or all but the first ones.
pub fn right(text: Expr, count: Expr) -> Result<Expr> {
    if let Some(count) = constant(&count) {
        return Ok(Expr::of_text(TextFunction::Substring(Substring::right(count)), text));
    }
    let from = either(is_negative(&count), calculation(Arithmetic::Subtract, long(0), count.clone(), Type::Int64), calculation(Arithmetic::Subtract, characters(text.clone()), count, Type::Int64));
    Ok(Expr::of_row(RowFunction::Substring, vec![text, from, long(RowFunction::NO_END)]))
}

/// `repeat`. Fails if the result has more than 1 GB, as in PostgreSQL.
pub fn repeated(text: Expr, count: Expr) -> Result<Expr> {
    let most = long(LONGEST_REPEATED as i64);
    let is_too_long = |count: Expr| Expr::compare(Comparison::Gt, count, most.clone());
    let size = Expr::of_text(TextFunction::Length, text.clone());
    let is_too_long = match constant(&size) {
        Some(size @ 1..) => Expr::compare(Comparison::Gt, count.clone(), long(LONGEST_REPEATED as i64 / size)),
        // Only if the number is small enough, the product certainly fits.
        _ => is_too_long(count.clone()).or(is_too_long(calculation(Arithmetic::Multiply, count.clone(), size, Type::Int64))),
    };
    unless(is_too_long, "`repeat` would make a text of more than 1 GB", Expr::of_row(RowFunction::Repeat, vec![text, count]))
}

/// `lpad`, or `rpad`: this many characters. What's missing is filled with another text, and what's too much is cut off at the end.
pub fn padded(text: Expr, len: Expr, fill: Expr, at_start: bool) -> Result<Expr> {
    if let (Some(len), ExprKind::Text(fill)) = (constant(&len), &fill.kind)
        && let Some(len) = usize::try_from(len.max(0)).ok().filter(|len| *len <= MOST_PADDED)
    {
        return Ok(Expr::of_text(TextFunction::Pad(Pad::new(len, &String::from_utf8_lossy(fill.bytes()), at_start)), text));
    }
    let missing = calculation(Arithmetic::Subtract, len.clone(), characters(text.clone()), Type::Int64);
    let filled = Expr::of_row(RowFunction::Substring, vec![repeated(fill, len.clone())?, long(0), missing]);
    let text = Expr::of_row(RowFunction::Substring, vec![text, long(0), len]);
    concat(if at_start { vec![filled, text] } else { vec![text, filled] })
}

/// `split_part`: a part of a text, by its number, which counts from the end if it's negative.
pub fn split_part([text, delimiter]: [Expr; 2], number: Expr) -> Result<Expr> {
    if is_null(&text) || is_null(&delimiter) {
        return Ok(Expr::null(Type::Text));
    }
    let is_zero = Expr::compare(Comparison::Eq, number.clone(), long(0));
    unless(is_zero, "the parts of `split_part` are counted from 1, so there's none with the number 0", Expr::of_row(RowFunction::Split, vec![text, delimiter, number]))
}

/// `concat_ws`: the text of all values that aren't null, with a separator between them.
pub fn concat_with(separator: Expr, values: Vec<Expr>) -> Result<Expr> {
    if is_null(&separator) {
        return Ok(separator);
    }
    let empty = || Expr::text(b"");
    // Every value gets a separator before it, and then the first one is left out.
    let mut parts = vec![];
    for value in values {
        let is_there = value.clone().is_null().negated();
        parts.push(Expr::case(is_there, separator.clone(), empty()));
        parts.push(first_present(vec![cast(value, Type::Text)?, empty()]));
    }
    substring(concat(parts)?, calculation(Arithmetic::Add, characters(separator), long(1), Type::Int64), None)
}

// ---- Math ----

/// -1, 0 or 1. It's 0 for NaN, as in PostgreSQL and DuckDB.
pub fn sign(value: Expr) -> Result<Expr> {
    if is_null(&value) {
        return Ok(Expr::null(Type::Int32));
    }
    let ty = value.ty;
    let is_negative = against(Comparison::Lt, value.clone(), 0, 0)?;
    let mut is_positive = against(Comparison::Gt, value.clone(), 0, 0)?;
    if ty.is_float() {
        // NaN is larger than everything else.
        is_positive = is_positive.and(Expr::compare(Comparison::Le, value.float_order(), float(f64::INFINITY, ty).float_order()));
    }
    arithmetic(Arithmetic::Subtract, cast(is_positive, Type::Int32)?, cast(is_negative, Type::Int32)?)
}

/// A number as a float with 64 bits, for functions that only exist for these.
fn real(value: Expr) -> Result<Expr> {
    if is_exact_number(value.ty) || value.ty.is_float() || is_null(&value) { cast(value, Type::Float64) } else { unsupported(format!("math with {}", value.ty)) }
}

/// A function of real numbers. It's an error where the result isn't one, such as for the root of a negative number.
pub fn of_real(function: FloatFunction, value: Expr) -> Result<Expr> {
    let value = real(value)?;
    if is_null(&value) {
        return Ok(value);
    }
    let result = of_float(function, value.clone());
    let size = || of_float(FloatFunction::Abs, value.clone());
    // NaN comes after all other numbers, and isn't an error.
    let is_beyond_one = || -> Result<Expr> {
        let infinity = float(f64::INFINITY, value.ty).float_order();
        Ok(against(Comparison::Gt, size(), 1, 0)?.and(Expr::compare(Comparison::Le, value.clone().float_order(), infinity)))
    };
    let is_negative = || against(Comparison::Lt, value.clone(), 0, 0);
    let (is_wrong, error) = match function {
        FloatFunction::SquareRoot => (is_negative()?, "a negative number has no square root"),
        FloatFunction::Logarithm | FloatFunction::Logarithm2 | FloatFunction::Logarithm10 => (is_negative()?, NO_LOGARITHM),
        FloatFunction::Trigonometric(function) => match function {
            Trigonometric::Sin | Trigonometric::Cos | Trigonometric::Tan | Trigonometric::Cot => (Expr::compare(Comparison::Eq, size().float_order(), float(f64::INFINITY, value.ty).float_order()), "infinity isn't an angle"),
            Trigonometric::Asin | Trigonometric::Acos => (is_beyond_one()?, "`asin` and `acos` only work for numbers from -1 to 1"),
            Trigonometric::Atanh => (is_beyond_one()?, "`atanh` only works for numbers from -1 to 1"),
            Trigonometric::Acosh => (against(Comparison::Lt, value.clone(), 1, 0)?, "`acosh` only works for numbers from 1 on"),
            Trigonometric::Atan | Trigonometric::Sinh | Trigonometric::Cosh | Trigonometric::Tanh | Trigonometric::Asinh => return Ok(result),
        },
        _ => return Ok(result),
    };
    unless(is_wrong, error, result)
}

/// `atan2(y, x)`
pub fn angle(y: Expr, x: Expr) -> Result<Expr> {
    let [y, x] = [real(y)?, real(x)?];
    Ok(if is_null(&y) || is_null(&x) { Expr::null(Type::Float64) } else { float_calculation(Arithmetic::Angle, y, x) })
}

/// A real number, multiplied with a constant.
pub fn times(value: Expr, factor: f64) -> Result<Expr> {
    let value = real(value)?;
    Ok(if is_null(&value) { value } else { float_calculation(Arithmetic::Multiply, value, float(factor, Type::Float64)) })
}

const NO_LOGARITHM: &str = "a negative number has no logarithm";

/// `log(base, value)`. As when dividing by 0, there's infinity for a base of 1.
pub fn logarithm(base: Expr, value: Expr) -> Result<Expr> {
    let [base, value] = [real(base)?, real(value)?];
    if is_null(&base) || is_null(&value) {
        return Ok(Expr::null(Type::Float64));
    }
    let known = constant(&base).map(|bits| f64::from_bits(bits as u64));
    if let Some(function) = match known { Some(2.0) => Some(FloatFunction::Logarithm2), Some(10.0) => Some(FloatFunction::Logarithm10), _ => None } {
        return of_real(function, value);
    }
    let is_negative = against(Comparison::Lt, base.clone(), 0, 0)?.or(against(Comparison::Lt, value.clone(), 0, 0)?);
    let [base, value] = [base, value].map(|value| of_float(FloatFunction::Logarithm10, value));
    unless(is_negative, NO_LOGARITHM, float_calculation(Arithmetic::Divide, value, base))
}

/// `power`. A negative number only has a real one if the exponent is a whole number.
pub fn power(base: Expr, exponent: Expr) -> Result<Expr> {
    let [base, exponent] = [real(base)?, real(exponent)?];
    let known = constant(&exponent).map(|bits| f64::from_bits(bits as u64));
    if known == Some(2.0) {
        // That's exact up to the last digit, and much faster.
        return Ok(float_calculation(Arithmetic::Multiply, base.clone(), base));
    }
    let result = float_calculation(Arithmetic::Power, base.clone(), exponent.clone());
    if is_null(&result) || known.is_some_and(|exponent| exponent.fract() == 0.0) {
        return Ok(result);
    }
    let is_negative = against(Comparison::Lt, base, 0, 0)?;
    let is_whole = compare(Comparison::Eq, of_float(FloatFunction::Floor, exponent.clone()), exponent)?;
    let has_no_power = is_negative.and(is_whole.negated());
    unless(has_no_power, "a negative number to a power that isn't a whole number has no real result", result)
}

// ---- Types that fit together ----

/// The type of a value that can come from several places with these types. As in DuckDB.
pub fn common(left: Type, right: Type) -> Result<Type> {
    if left == right {
        return Ok(left);
    }
    if let Some(float) = common_float(left, right) {
        return Ok(float);
    }
    match (left, right) {
        (Type::Small(left), Type::Small(right)) => Ok(integers::common(left, right)),
        (Type::Small(small), other) | (other, Type::Small(small)) => common(small.stored(), other),
        _ if is_moment(left) && is_moment(right) && let Some(zone) = left.zone().or(right.zone()) => {
            Ok(if left.has_nanos() || right.has_nanos() { Type::TimestampTzNs(zone) } else { Type::TimestampTz(zone) })
        }
        _ if is_day(left) && is_day(right) => Ok(if length_of_day(left) > length_of_day(right) { left } else { right }),
        (Type::Int32, Type::Int64) | (Type::Int64, Type::Int32) => Ok(Type::Int64),
        _ if left.is_time_of_day() && right.is_time_of_day() => Ok(Type::TimeNs),
        (Type::UInt64, other) | (other, Type::UInt64) => common(Type::Decimal { digits: 20, scale: 0 }, other),
        // Any text can stay what it is, but not all of it is JSON.
        (Type::Text, Type::Json) | (Type::Json, Type::Text) => Ok(Type::Text),
        (Type::Text, Type::Blob) | (Type::Blob, Type::Text) => Ok(Type::Blob),
        (Type::List(left), Type::List(right)) => common(*left, *right).map(Type::list),
        (Type::Struct(left), Type::Struct(right)) => structs::common(left, right),
        (Type::Map(left), Type::Map(right)) => Ok(Type::map(common(left.0, right.0)?, common(left.1, right.1)?)),
        (Type::Interval(left), Type::Interval(right)) => Ok(if [left, right].contains(&IntervalKind::Large) { intervals::LARGE } else { intervals::PARTS }),
        _ => {
            let (Some(l), Some(r)) = (digits(left), digits(right)) else { return unsupported(format!("choosing between {left} and {right}")) };
            let scale = l.1.max(r.1);
            Ok(Type::Decimal { digits: (scale + (l.0 - l.1).max(r.0 - r.1)).min(MAX_DIGITS), scale })
        }
    }
}

/// Whether all of them are intervals, or null.
fn are_intervals<'a>(values: impl IntoIterator<Item = &'a Expr>) -> bool {
    let mut others = values.into_iter().filter(|value| !is_null(value)).peekable();
    others.peek().is_some() && others.all(|value| is_interval(value.ty))
}

/// Constants that aren't negative can have the same type as a `UBIGINT`.
fn next_to_unsigned(value: Expr, others: &[Type]) -> Expr {
    let value = if others.contains(&Type::UInt64) { value.without_small() } else { value };
    let is_possible = others.contains(&Type::UInt64) && matches!(value.ty, Type::Int32 | Type::Int64) && constant(&value).is_some_and(|number| number >= 0);
    if is_possible { unsigned::of_signed(value) } else { value }
}

fn has_struct<'a>(values: impl IntoIterator<Item = &'a Expr>) -> bool {
    values.into_iter().any(|value| matches!(value.ty, Type::Struct(_)))
}

/// Gives values of different rows the same type, where text can be next to anything.
pub fn same_type_in_rows(values: Vec<Expr>) -> Result<Vec<Expr>> {
    if has_struct(&values) {
        let in_rows = |values: Vec<Option<Expr>>| same_type_in_rows(values.into_iter().map(|value| value.unwrap_or(Expr::null(Type::Int32))).collect());
        return structs::alike(values.into_iter().map(Some).collect(), &in_rows);
    }
    let all: Vec<Type> = values.iter().map(|value| value.ty).collect();
    let values: Vec<Expr> = values.into_iter().map(|value| next_to_unsigned(value, &all)).collect();
    if are_intervals(&values) {
        let kind = intervals::common_kind(values.iter());
        return values.into_iter().map(|value| intervals::as_kind(value, kind)).collect();
    }
    let ty = common_of(values.iter(), |a, b| if [a, b].contains(&Type::Text) && ![a, b].contains(&Type::Blob) { Ok(Type::Text) } else { common(a, b) })?;
    values.into_iter().map(|value| cast(value, ty)).collect()
}

/// Gives all of these the same type. The ones that are missing become null.
pub fn alternatives(values: Vec<Option<Expr>>) -> Result<Vec<Expr>> {
    if has_struct(values.iter().flatten()) {
        return structs::alike(values, &alternatives);
    }
    let all: Vec<Type> = values.iter().flatten().map(|value| value.ty).collect();
    let values: Vec<Option<Expr>> = values.into_iter().map(|value| value.map(|value| next_to_unsigned(value, &all))).collect();
    if are_intervals(values.iter().flatten()) {
        let kind = intervals::common_kind(values.iter().flatten());
        return values.into_iter().map(|value| value.map_or(Ok(Expr::null(Type::Interval(kind))), |value| intervals::as_kind(value, kind))).collect();
    }
    let ty = common_of(values.iter().flatten(), common)?;
    values.into_iter().map(|value| value.map_or(Ok(Expr::null(ty)), |value| cast(value, ty))).collect()
}

/// `coalesce`: the first one that isn't null. The others are only calculated if they are needed.
pub fn first_present(values: Vec<Expr>) -> Expr {
    values.into_iter().rev().reduce(|rest, value| value.or_else(rest)).unwrap_or(Expr::null(Type::Int32))
}

/// A number for some values. Those that are the same have the same one, also if one is an integer with 32 bits and the other one with 64, or both kinds of zero for
/// floats. Null counts as a value.
pub fn hash(values: Vec<Expr>) -> Result<Expr> {
    // Nothing has this number, as far as anybody would notice.
    const NULL: i64 = 0x3c6e_f372_fe94_f82b;
    values.iter().try_for_each(|value| structs::check(value.ty))?;
    let values = values.into_iter().flat_map(Expr::stored);
    let number = |value: Expr| {
        let number = match value.ty {
            _ if is_null(&value) => Expr::null(Type::Int64),
            intervals::PARTS => intervals::key(value).cast(Type::Int64),
            intervals::LARGE => Expr::of_text(TextFunction::LongHash, intervals::key(value)),
            ty if ty.is_text() => {
                let text = if lists::values_of(ty).is_some() { cast(value, Type::Text)? } else { value.as_text(Type::Text) };
                Expr::of_text(TextFunction::LongHash, text)
            }
            ty if ty.is_float() => cast(value, Type::Float64)?.ordered(),
            Type::UInt64 => unsigned::bits(value),
            _ => value.cast(Type::Int64),
        };
        Ok(first_present(vec![number, Expr::constant(NULL, Type::Int64)]))
    };
    Ok(Expr::hash(values.map(number).collect::<Result<_>>()?))
}

/// Whether two values are the same, where null is the same as null.
pub fn same_or_null(left: Expr, right: Expr) -> Expr {
    let are_null = left.clone().is_null().and(right.clone().is_null());
    compare(Comparison::Eq, left, right).expect("they have the same type").or(are_null)
}

/// Both conditions. If they are about the order of the same text, they become a single one.
pub fn and(left: Expr, right: Expr) -> Expr {
    and_with(left, right, Expr::and_if_needed)
}

/// The same for a condition that only matters if it's true.
pub fn and_if_true(left: Expr, right: Expr) -> Expr {
    and_with(left, right, Expr::and_if_true)
}

fn and_with(left: Expr, right: Expr, join: fn(Expr, Expr) -> Expr) -> Expr {
    let range = |expr: &Expr| match &expr.kind {
        ExprKind::OfText { function: TextFunction::Within(range), value } => Some((range.clone(), (**value).clone())),
        _ => None,
    };
    match (range(&left), range(&right)) {
        (Some((a, value)), Some((b, other))) if value == other => Expr::of_text(TextFunction::Within(a.and(b)), value),
        _ => join(left, right),
    }
}

/// Either condition. If they compare the same text or number with constants, they become a single list, which only takes one lookup.
pub fn or(left: Expr, right: Expr) -> Expr {
    or_with(left, right, Expr::or_if_needed)
}

/// The same for a condition that only matters if it's false.
pub fn or_if_false(left: Expr, right: Expr) -> Expr {
    or_with(left, right, Expr::or_if_false)
}

fn or_with(left: Expr, right: Expr, join: fn(Expr, Expr) -> Expr) -> Expr {
    let numbers = |expr: &Expr| match &expr.kind {
        ExprKind::Compare { op: Comparison::Eq, left, right } if let ExprKind::Constant(number) = right.kind => Some(((**left).clone(), vec![number])),
        ExprKind::In { value, list } => Some(((**value).clone(), list.to_vec())),
        _ => None,
    };
    if let (Some((value, first)), Some((other, second))) = (numbers(&left), numbers(&right))
        && value == other
    {
        return one_of_numbers(value, [first, second].concat());
    }
    let texts = |expr: &Expr| match &expr.kind {
        ExprKind::OfText { function: TextFunction::Equals(text), .. } => Some(vec![text.clone()]),
        ExprKind::OfText { function: TextFunction::In(list), .. } => Some(list.texts().to_vec()),
        _ => None,
    };
    if let (ExprKind::OfText { value, .. }, ExprKind::OfText { value: other, .. }) = (&left.kind, &right.kind)
        && value == other
        && let (Some(first), Some(second)) = (texts(&left), texts(&right))
    {
        return one_of_texts((**value).clone(), [first, second].concat());
    }
    join(left, right)
}

/// Fails if a pattern ends with the escape character, where there's nothing that it could be about.
pub fn unless_escaped_end(pattern: &Expr, escape: char, matches: Expr) -> Result<Expr> {
    let mut last = pattern;
    if let ExprKind::Concat(parts) = &pattern.kind {
        let end = &parts[parts.len() - 1];
        // Numbers are never empty, unlike other values.
        if !end.ty.is_text() && end.has_no_wildcards(Some(escape)) {
            return Ok(matches);
        }
        if matches!(&end.kind, ExprKind::Text(text) if String::from_utf8_lossy(text.bytes()).chars().any(|char| char != escape)) {
            last = end;
        }
    }
    // After an even number of them, each one is about the next one.
    let before = Trim::new(&escape.to_string(), false, true).map_or(last.clone(), |trim| Expr::of_text(TextFunction::Trim(trim), last.clone()));
    let count = calculation(Arithmetic::Subtract, characters(last.clone()), characters(before), Type::Int64);
    const ERROR: &str = "a pattern can't end with its escape character";
    match constant(&count) {
        Some(count) if count % 2 == 1 => Err(Error::NoResult(ERROR.into())),
        Some(_) => Ok(matches),
        None => unless(Expr::compare(Comparison::Eq, calculation(Arithmetic::Remainder, count, long(2), Type::Int64), long(1)), ERROR, matches),
    }
}

/// Whether the value is one of several texts.
pub fn one_of_texts(value: Expr, texts: Vec<Arc<[u8]>>) -> Expr {
    let function = match &texts[..] {
        [only] => TextFunction::Equals(only.clone()),
        _ => TextFunction::In(Arc::new(TextList::new(texts))),
    };
    Expr::of_text(function, value)
}

/// The same comparison for numbers with another scale.
fn to_scale(op: Comparison, number: i128, from: u8, to: u8) -> (Comparison, i128) {
    if from <= to {
        return (op, number.saturating_mul(10i128.pow((to - from) as u32)).clamp(-HUGE, HUGE));
    }
    divided(op, number, 10i128.pow((from - to) as u32))
}

/// Further away than any number, also after moving some constants, and than any [large decimal](crate::large).
const HUGE: i128 = LARGEST + 1;

/// Whether there are numbers with 64 bits on both sides of it.
fn is_inside(number: i128) -> bool {
    i64::MIN as i128 + 1 <= number && number < i64::MAX as i128
}

/// These hold for no number, and for all of them. Not for null.
const NEVER: (Comparison, i128) = (Comparison::Lt, -HUGE);
const ALWAYS: (Comparison, i128) = (Comparison::Ge, -HUGE);

/// Moves constants to the other side, so that `x + 1 < 5` becomes `x < 4`. As in DuckDB, this means that `x + 1`
/// can't fail there anymore.
fn without_constants(op: Comparison, value: Expr, number: i128) -> (Comparison, Expr, i128) {
    let ExprKind::Arithmetic { op: arithmetic, left, right } = &value.kind else { return (op, value, number) };
    if matches!(value.ty, Type::Decimal { .. }) {
        return (op, value, number);
    }
    let moved = match (arithmetic, constant(left), constant(right)) {
        (Arithmetic::Add, _, Some(constant)) => Some((op, left, number - constant as i128)),
        (Arithmetic::Add, Some(constant), _) => Some((op, right, number - constant as i128)),
        (Arithmetic::Subtract, _, Some(constant)) => Some((op, left, number + constant as i128)),
        (Arithmetic::Subtract, Some(constant), _) => Some((op.swapped(), right, constant as i128 - number)),
        (Arithmetic::Multiply, Some(0), _) | (Arithmetic::Multiply, _, Some(0)) => None,
        (Arithmetic::Multiply, _, Some(constant)) => {
            let (op, number) = divided(op, number, constant as i128);
            Some((op, left, number))
        }
        (Arithmetic::Multiply, Some(constant), _) => {
            let (op, number) = divided(op, number, constant as i128);
            Some((op, right, number))
        }
        _ => None,
    };
    match moved {
        Some((op, inner, number)) => without_constants(op, (**inner).clone(), number),
        None => (op, value, number),
    }
}

/// `x op number / factor`, from `x * factor op number`.
fn divided(op: Comparison, number: i128, factor: i128) -> (Comparison, i128) {
    // With a positive factor.
    let (op, number, factor) = if factor < 0 { (op.swapped(), -number, -factor) } else { (op, number, factor) };
    let below = number.div_euclid(factor);
    match op {
        _ if number.rem_euclid(factor) == 0 => (op, below),
        // It's between this number and the next one.
        Comparison::Lt | Comparison::Le => (Comparison::Le, below),
        Comparison::Gt | Comparison::Ge => (Comparison::Gt, below),
        Comparison::Eq => NEVER,
        Comparison::Ne => ALWAYS,
    }
}

/// If the constant is out of range, the comparison has the same result for all values. This turns it
/// into one that fits.
fn fit(op: Comparison, constant: i128, ty: Type) -> (Comparison, i64) {
    let (min, max) = (ty.stored().min(), ty.stored().max());
    if constant < min as i128 {
        match op {
            Comparison::Ne | Comparison::Gt | Comparison::Ge => (Comparison::Ge, min),
            _ => (Comparison::Lt, min),
        }
    } else if constant > max as i128 {
        match op {
            Comparison::Ne | Comparison::Lt | Comparison::Le => (Comparison::Le, max),
            _ => (Comparison::Gt, max),
        }
    } else {
        (op, constant as i64)
    }
}

/// Whether the value is one of several constants, each with its number of digits after the point.
pub fn one_of(value: Expr, constants: &[(i128, u8)]) -> Result<Expr> {
    let equal = |&(number, after): &(i128, u8)| {
        let (op, number) = to_scale(Comparison::Eq, number, after, scale(value.ty));
        // Of a `UBIGINT`, what's stored is that much smaller.
        (op == Comparison::Eq).then_some(if value.ty == Type::UInt64 { number - (1 << 63) } else { number })
    };
    let (small, large): (Vec<i128>, Vec<i128>) = constants.iter().filter_map(equal).partition(|number| i64::try_from(*number).is_ok());
    let is_small = one_of_numbers(value.clone(), small.into_iter().map(|number| number as i64).collect());
    let large = if value.ty.can_be_large() { large } else { vec![] };
    Ok(large.into_iter().map(|number| compared(Comparison::Eq, value.clone(), number)).fold(is_small, Expr::or))
}

/// The same for numbers as they are stored.
fn one_of_numbers(value: Expr, mut list: Vec<i64>) -> Expr {
    list.sort();
    list.dedup();
    Expr::boolean(ExprKind::In { value: Box::new(value), list: list.into() })
}

/// The same if at least one of them is a float.
pub fn one_of_floats(value: Expr, constants: Vec<Expr>) -> Result<Expr> {
    let is_double = [&value].into_iter().chain(&constants).any(|side| side.ty == Type::Float64);
    let ty = if is_double { Type::Float64 } else { Type::Float32 };
    let orders = constants.into_iter().map(|side| constant(&converted_float(side, ty).float_order()));
    let list = orders.collect::<Option<_>>().expect("all constants have a closest float");
    Ok(one_of_numbers(converted_float(value, ty).float_order(), list))
}
