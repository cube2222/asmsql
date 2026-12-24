//! The types of results, and conversions between types. Mostly as in DuckDB, except that we don't have integers
//! with less than 32 or more than 64 bits.

use super::unsupported;
use crate::{
    Arithmetic, Column, Comparison, End, Expr, ExprKind, Pattern, Result, TextFunction, TextList, TextRange, Type, converted as closest, float_order,
    from_float_order, plan::power_of_ten,
};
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
    ty.scale()
}

/// The type that both sides get if at least one of them is a float.
fn common_float(left: Type, right: Type) -> Option<Type> {
    let can_be_float = |ty: Type| ty.is_float() || is_number(ty);
    match (left, right) {
        (Type::Float64, other) | (other, Type::Float64) if can_be_float(other) => Some(Type::Float64),
        (Type::Float32, other) | (other, Type::Float32) if can_be_float(other) => Some(Type::Float32),
        _ => None,
    }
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

/// From a float to another type, or the other way around.
fn converted_float(value: Expr, ty: Type) -> Expr {
    if value.ty == ty {
        return value;
    }
    match constant(&value).and_then(|number| closest(number, value.ty, ty)) {
        Some(number) => Expr::constant(number, ty),
        None => value.convert(ty),
    }
}

/// Of two floats with the same type.
fn float_calculation(op: Arithmetic, left: Expr, right: Expr) -> Expr {
    let ty = left.ty;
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
    if let Some(ty) = common_float(left.ty, right.ty).filter(|_| op != Arithmetic::Divide) {
        let [left, right] = [left, right].map(|side| converted_float(side, ty));
        return Ok(float_calculation(op, left, right));
    }
    let ty = match (left.ty, op, right.ty) {
        (Type::Int32, _, Type::Int32) => Type::Int32,
        (Type::Int32 | Type::Int64, _, Type::Int32 | Type::Int64) => Type::Int64,
        (Type::Date, Arithmetic::Add | Arithmetic::Subtract, Type::Int32 | Type::Int64) => Type::Date,
        (Type::Int32 | Type::Int64, Arithmetic::Add, Type::Date) => Type::Date,
        (Type::Date, Arithmetic::Subtract, Type::Date) => Type::Int64,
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

fn decimal(op: Arithmetic, left: Expr, right: Expr, l: (u8, u8), r: (u8, u8)) -> Result<Expr> {
    if op != Arithmetic::Multiply {
        let scale = l.1.max(r.1);
        // A sum can have one more, but not what's left after dividing.
        let digits = (scale + (l.0 - l.1).max(r.0 - r.1) + (op != Arithmetic::Remainder) as u8).min(MAX_DIGITS);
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
    if value.ty.is_float() {
        // The negative of 0 is -0, unlike `0 - 0`.
        let zero = Expr::constant(value.ty.stored().min(), value.ty);
        return Ok(float_calculation(Arithmetic::Subtract, zero, value));
    }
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
        (Int32 | Int64 | Decimal { .. } | Float32 | Float64, Boolean) => against(Comparison::Ne, value, 0, 0),
        (Float32 | Float64, Int32 | Int64 | Decimal { .. } | Float32 | Float64) => Ok(converted_float(value, ty)),
        (Boolean | Int32 | Int64 | Decimal { .. }, Float32 | Float64) => Ok(converted_float(value, ty)),
        // A date is the number of days since 1970.
        (Boolean | Date, Int32 | Int64) | (Int32 | Int64, Int32 | Int64 | Date) => Ok(converted(value, ty)),
        (Boolean | Int32 | Int64 | Decimal { .. }, Decimal { digits, scale: to }) if scale(value.ty) < to => Ok(rescaled(value, digits, to)),
        (from @ (Boolean | Int32 | Int64 | Decimal { .. }), Int32 | Int64 | Decimal { .. }) if scale(from) == scale(ty) => Ok(converted(value, ty)),
        // The largest power of 10 that fits in 64 bits.
        (Decimal { scale: from, .. }, Int32 | Int64 | Decimal { .. }) if from - scale(ty) <= 18 => Ok(converted(without_digits(value, from - scale(ty)), ty)),
        (from, to) => unsupported(format!("casting {from} to {to}")),
    }
}

/// The number divided by a power of 10. Rounds to the closest number, or to the one further away from 0 in the middle.
fn without_digits(value: Expr, digits: u8) -> Expr {
    let calculate = |op, left: Expr, right: i64| calculation(op, left, Expr::constant(right, Type::Int64), Type::Int64);
    let factor = 10i64.pow(digits as u32);
    let quotient = calculate(Arithmetic::Divide, value.clone(), factor);
    let rest = calculate(Arithmetic::Multiply, calculate(Arithmetic::Remainder, value, factor), 2);
    // 1 or -1 from the middle on.
    let more = calculate(Arithmetic::Divide, rest, factor);
    calculation(Arithmetic::Add, quotient, more, Type::Int64)
}

/// The same number as another type.
fn converted(value: Expr, ty: Type) -> Expr {
    match constant(&value) {
        Some(number) if ty.limits().contains(number as i128) => Expr::constant(number, ty),
        _ => value.cast(ty),
    }
}

pub fn compare(op: Comparison, left: Expr, right: Expr) -> Result<Expr> {
    if let Some(ty) = common_float(left.ty, right.ty) {
        return Ok(match (constant(&left), constant(&right)) {
            (None, Some(number)) if left.ty != ty && right.ty == ty => against_float(op, left, number, ty),
            (Some(_), None) => return compare(op.swapped(), right, left),
            _ => {
                let [left, right] = [left, right].map(|side| converted_float(side, ty).float_order());
                Expr::compare(op, left, right)
            }
        });
    }
    match (constant(&left), constant(&right)) {
        (_, Some(number)) if is_number(left.ty) && is_number(right.ty) => against(op, left, number as i128, scale(right.ty)),
        (Some(number), _) if is_number(right.ty) && is_number(left.ty) => against(op.swapped(), right, number as i128, scale(left.ty)),
        _ if is_number(left.ty) && is_number(right.ty) => {
            let to = scale(left.ty).max(scale(right.ty));
            let [left, right] = [left, right].map(|side| rescaled(side, MAX_DIGITS, to));
            Ok(Expr::compare(op, left, right))
        }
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

/// Compares a value of another type with a constant float, by finding out which of its numbers become a smaller float, and
/// which ones the same. This way, only whole numbers are compared, which can also be done with statistics.
fn against_float(op: Comparison, value: Expr, constant: i64, float: Type) -> Expr {
    let (from, number) = (value.ty, value.ordered());
    let order = |number: i64| {
        let value = if from.is_float() { from_float_order(number, from.stored()) } else { number };
        float_order(closest(value, from, float).expect("every number has a closest float"), float.stored())
    };
    let constant = float_order(constant, float.stored());
    let (min, max) = Column::widest(from);
    // The first number that's at least the constant, and the first larger one. They can be one more than the largest.
    let first = |is_before: &dyn Fn(i64) -> bool| {
        let (mut low, mut high) = (min as i128, max as i128 + 1);
        while low < high {
            let middle = (low + high).div_euclid(2);
            if is_before(middle as i64) { low = middle + 1 } else { high = middle }
        }
        low
    };
    let (start, end) = (first(&|number| order(number) < constant), first(&|number| order(number) <= constant));
    let against = |op, limit: i128| {
        let (op, number, limit) = without_constants(op, number.clone(), limit);
        let ((op, limit), ty) = (fit(op, limit, number.ty), number.ty);
        Expr::compare(op, number, Expr::constant(limit, ty))
    };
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

/// A constant. Infinity if it's too large.
pub fn float(number: f64, ty: Type) -> Expr {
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

pub fn like(value: Expr, pattern: Pattern) -> Expr {
    let function = match pattern.only() {
        Some(text) => TextFunction::Equals(text.into()),
        None => TextFunction::Like(Arc::new(pattern)),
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

/// The same if at least one of them is a float.
pub fn one_of_floats(value: Expr, constants: Vec<Expr>) -> Result<Expr> {
    if constants.len() > LONGEST_LIST {
        return unsupported(format!("lists of more than {LONGEST_LIST} constants"));
    }
    let is_double = [&value].into_iter().chain(&constants).any(|side| side.ty == Type::Float64);
    let ty = if is_double { Type::Float64 } else { Type::Float32 };
    let orders = constants.into_iter().map(|side| constant(&converted_float(side, ty).float_order()));
    let mut list: Vec<i64> = orders.collect::<Option<_>>().expect("all constants have a closest float");
    list.sort();
    list.dedup();
    Ok(Expr::boolean(ExprKind::In { value: Box::new(converted_float(value, ty).float_order()), list }))
}
