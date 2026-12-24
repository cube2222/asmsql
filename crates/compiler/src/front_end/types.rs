//! The types of results, and conversions between types. Mostly as in DuckDB, except that we don't have integers
//! with less than 32 or more than 64 bits.

use super::unsupported;
use crate::{Arithmetic, Comparison, End, Expr, ExprKind, Pattern, Result, TextFunction, TextList, TextRange, Type};
use std::sync::Arc;

pub const MAX_DIGITS: u8 = 38;

/// How many digits a type needs as a decimal, and how many of them come after the point.
fn digits(ty: Type) -> Option<(u8, u8)> {
    match ty {
        Type::Int32 => Some((10, 0)),
        Type::Int64 => Some((19, 0)),
        Type::Decimal { digits, scale } => Some((digits, scale)),
        Type::Boolean | Type::Date | Type::Float32 | Type::Float64 | Type::Text => None,
    }
}

pub fn is_number(ty: Type) -> bool {
    digits(ty).is_some()
}

pub fn scale(ty: Type) -> u8 {
    digits(ty).map_or(0, |(_, scale)| scale)
}

pub fn constant(expr: &Expr) -> Option<i64> {
    if let ExprKind::Constant(value) = expr.kind { Some(value) } else { None }
}

/// Calculates it right away if both sides are constants, unless that fails.
fn calculation(op: Arithmetic, left: Expr, right: Expr, ty: Type) -> Expr {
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

pub fn arithmetic(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    let ty = match (left.ty, op, right.ty) {
        (Type::Int32, _, Type::Int32) => Type::Int32,
        (Type::Int32 | Type::Int64, _, Type::Int32 | Type::Int64) => Type::Int64,
        (Type::Date, Arithmetic::Add | Arithmetic::Subtract, Type::Int32 | Type::Int64) => Type::Date,
        (Type::Int32 | Type::Int64, Arithmetic::Add, Type::Date) => Type::Date,
        (Type::Date, Arithmetic::Subtract, Type::Date) => Type::Int64,
        (l, _, r) => {
            let (Some(l), Some(r)) = (digits(l), digits(r)) else { return unsupported(format!("calculating with {l} and {r}")) };
            return decimal(op, left, right, l, r);
        }
    };
    Ok(calculation(op, left, right, ty))
}

fn decimal(op: Arithmetic, left: Expr, right: Expr, l: (u8, u8), r: (u8, u8)) -> Result<Expr> {
    if op != Arithmetic::Multiply {
        let scale = l.1.max(r.1);
        let digits = (scale + (l.0 - l.1).max(r.0 - r.1) + 1).min(MAX_DIGITS);
        let [left, right] = [left, right].map(|side| rescaled(side, digits, scale));
        return Ok(calculation(op, left, right, Type::Decimal { digits, scale }));
    }
    let (digits, scale) = (l.0 + r.0, l.1 + r.1);
    if scale > MAX_DIGITS {
        return unsupported(format!("decimals with {scale} digits after the point"));
    }
    // 18 digits are what fits in 64 bits. DuckDB prefers to stay there, even if the result may need more.
    let digits = if l.0.max(r.0) <= 18 && scale < 18 { digits.min(18) } else { digits.min(MAX_DIGITS) };
    Ok(calculation(op, left, right, Type::Decimal { digits, scale }))
}

pub fn negative(value: Expr) -> Result<Expr> {
    if digits(value.ty).is_none() {
        return unsupported(format!("the negative of {}", value.ty));
    }
    let ty = value.ty;
    Ok(calculation(Arithmetic::Subtract, Expr::constant(0, ty), value, ty))
}

pub fn cast(value: Expr, ty: Type) -> Result<Expr> {
    use Type::*;
    match (value.ty, ty) {
        (from, to) if from == to => Ok(value),
        (Int32 | Int64 | Decimal { .. }, Boolean) => against(Comparison::Ne, value, 0, 0),
        // A date is the number of days since 1970.
        (Boolean | Date, Int32 | Int64) | (Int32 | Int64, Int32 | Int64 | Date) => Ok(converted(value, ty)),
        (Boolean | Int32 | Int64 | Decimal { .. }, Decimal { digits, scale: to }) if scale(value.ty) < to => Ok(rescaled(value, digits, to)),
        (from @ (Boolean | Int32 | Int64 | Decimal { .. }), Int32 | Int64 | Decimal { .. }) if scale(from) == scale(ty) => Ok(converted(value, ty)),
        (from, to) => unsupported(format!("casting {from} to {to}")),
    }
}

/// The same number as another type.
fn converted(value: Expr, ty: Type) -> Expr {
    match constant(&value) {
        Some(number) if ty.limits().contains(number as i128) => Expr::constant(number, ty),
        _ => value.cast(ty),
    }
}

pub fn compare(op: Comparison, left: Expr, right: Expr) -> Result<Expr> {
    let with_constant = |ty: Type| ty.is_float() || is_number(ty);
    match (constant(&left), constant(&right)) {
        (_, Some(number)) if with_constant(left.ty) && is_number(right.ty) => against(op, left, number as i128, scale(right.ty)),
        (Some(number), _) if with_constant(right.ty) && is_number(left.ty) => against(op.swapped(), right, number as i128, scale(left.ty)),
        _ if is_number(left.ty) && is_number(right.ty) => {
            let to = scale(left.ty).max(scale(right.ty));
            let [left, right] = [left, right].map(|side| rescaled(side, MAX_DIGITS, to));
            Ok(Expr::compare(op, left, right))
        }
        _ if left.ty == right.ty && left.ty.is_float() => Ok(Expr::compare(op, left.float_order(), right.float_order())),
        (Some(_), None) if left.ty == right.ty => Ok(Expr::compare(op.swapped(), right, left)),
        _ if left.ty == right.ty => Ok(Expr::compare(op, left, right)),
        _ => unsupported(format!("comparing {} with {}", left.ty, right.ty)),
    }
}

/// Compares with a constant that has some digits after the point, and that doesn't have to be one that the
/// value's type can have.
pub fn against(op: Comparison, value: Expr, number: i128, digits_after: u8) -> Result<Expr> {
    if value.ty.is_float() {
        let number = float(number as f64 / 10f64.powi(digits_after as i32), value.ty);
        return Ok(Expr::compare(op, value.float_order(), number.float_order()));
    }
    if digits(value.ty).is_none() {
        return unsupported(format!("comparing {} with a number", value.ty));
    }
    let (op, number) = to_scale(op, number, digits_after, scale(value.ty));
    let (op, value, number) = without_constants(op, value, number);
    let (op, number) = fit(op, number, value.ty);
    let ty = value.ty;
    Ok(Expr::compare(op, value, Expr::constant(number, ty)))
}

fn float(number: f64, ty: Type) -> Expr {
    // The bits have a sign, like all numbers with 32 bits.
    let bits = if ty == Type::Float32 { (number as f32).to_bits() as i32 as i64 } else { number.to_bits() as i64 };
    Expr::constant(bits, ty)
}

/// Compares text with a constant.
pub fn against_text(op: Comparison, value: Expr, text: &str) -> Result<Expr> {
    let is_same = |value| Expr::of_text(TextFunction::Equals(text.as_bytes().into()), value);
    match op {
        Comparison::Eq => Ok(is_same(value)),
        Comparison::Ne => Ok(is_same(value).negated()),
        Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge => {
            let end = Some(End::new(text.as_bytes(), matches!(op, Comparison::Le | Comparison::Ge)));
            let is_start = matches!(op, Comparison::Gt | Comparison::Ge);
            let range = if is_start { TextRange { from: end, to: None } } else { TextRange { from: None, to: end } };
            Ok(Expr::of_text(TextFunction::Within(range), value))
        }
    }
}

/// Both conditions. If they are about the order of the same text, they become a single one.
pub fn and(left: Expr, right: Expr) -> Expr {
    let range = |expr: &Expr| match &expr.kind {
        ExprKind::OfText { function: TextFunction::Within(range), value } => Some((range.clone(), (**value).clone())),
        _ => None,
    };
    match (range(&left), range(&right)) {
        (Some((a, value)), Some((b, other))) if value == other => Expr::of_text(TextFunction::Within(a.and(b)), value),
        _ => left.and(right),
    }
}

pub fn like(value: Expr, pattern: &Pattern) -> Expr {
    let function = match pattern.only() {
        Some(text) => TextFunction::Equals(text.into()),
        None => TextFunction::Like(Arc::new(pattern.clone())),
    };
    Expr::of_text(function, value)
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
    let factor = 10i128.pow((from - to) as u32);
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

/// Further away than any number, also after moving some constants.
const HUGE: i128 = 1 << 120;

/// These hold for no number, and for all of them. Not for null.
const NEVER: (Comparison, i128) = (Comparison::Lt, -HUGE);
const ALWAYS: (Comparison, i128) = (Comparison::Ge, -HUGE);

/// Moves constants to the other side, so that `x + 1 < 5` becomes `x < 4`. As in DuckDB, this means that `x + 1`
/// can't fail there anymore.
fn without_constants(op: Comparison, value: Expr, number: i128) -> (Comparison, Expr, i128) {
    let ExprKind::Arithmetic { op: arithmetic, left, right } = &value.kind else { return (op, value, number) };
    if !matches!(value.ty, Type::Int32 | Type::Int64) || left.ty == Type::Date || right.ty == Type::Date {
        return (op, value, number);
    }
    let moved = match (arithmetic, constant(left), constant(right)) {
        (Arithmetic::Add, _, Some(constant)) => Some((op, left, number - constant as i128)),
        (Arithmetic::Add, Some(constant), _) => Some((op, right, number - constant as i128)),
        (Arithmetic::Subtract, _, Some(constant)) => Some((op, left, number + constant as i128)),
        (Arithmetic::Subtract, Some(constant), _) => Some((op.swapped(), right, constant as i128 - number)),
        (Arithmetic::Multiply, Some(0), _) | (Arithmetic::Multiply, _, Some(0)) => None,
        (Arithmetic::Multiply, _, Some(constant)) => divided(op, number, constant as i128).map(|(op, number)| (op, left, number)),
        (Arithmetic::Multiply, Some(constant), _) => divided(op, number, constant as i128).map(|(op, number)| (op, right, number)),
        _ => None,
    };
    match moved {
        Some((op, inner, number)) => without_constants(op, (**inner).clone(), number),
        None => (op, value, number),
    }
}

/// `x op number / factor`, from `x * factor op number`. `None` if that can't be said with an integer.
fn divided(op: Comparison, number: i128, factor: i128) -> Option<(Comparison, i128)> {
    if number % factor == 0 {
        return Some((if factor < 0 { op.swapped() } else { op }, number / factor));
    }
    match op {
        Comparison::Eq => Some(NEVER),
        Comparison::Ne => Some(ALWAYS),
        _ => None,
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

/// Each one is compared with the value, so the code gets longer.
const LONGEST_LIST: usize = 5000;

/// Whether the value is one of several constants, each with its number of digits after the point.
pub fn one_of(value: Expr, constants: &[(i128, u8)]) -> Result<Expr> {
    if constants.len() > LONGEST_LIST {
        return unsupported(format!("lists of more than {LONGEST_LIST} constants"));
    }
    let equal = |&(number, after): &(i128, u8)| {
        let (op, number) = to_scale(Comparison::Eq, number, after, scale(value.ty));
        (op == Comparison::Eq).then(|| number.try_into().ok()).flatten()
    };
    let mut list: Vec<i64> = constants.iter().filter_map(equal).collect();
    list.sort();
    list.dedup();
    Ok(Expr::boolean(ExprKind::In { value: Box::new(value), list }))
}
