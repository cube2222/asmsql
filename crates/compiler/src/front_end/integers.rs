//! Whole numbers: types that are stored as larger ones, and what's about single bits.

use super::{types::{self, compare, constant, is_null, unless}, unsigned, unsupported};
use crate::{Arithmetic, Comparison, Expr, NumberForm, Result, SmallInt, Type};
use sqlparser::ast::DataType;

/// If it's one of these.
pub fn small(ty: &DataType) -> Option<SmallInt> {
    Some(match &ty.to_string().to_uppercase()[..] {
        "TINYINT" | "INT1" => SmallInt::Int8,
        "SMALLINT" | "INT2" | "INT16" | "SHORT" => SmallInt::Int16,
        "UTINYINT" | "UINT8" | "TINYINT UNSIGNED" => SmallInt::UInt8,
        "USMALLINT" | "UINT16" | "SMALLINT UNSIGNED" => SmallInt::UInt16,
        "UINTEGER" | "UINT32" | "INTEGER UNSIGNED" | "INT UNSIGNED" => SmallInt::UInt32,
        _ => return None,
    })
}

/// A whole number of the type that stands for a small one, as that one. If it doesn't fit, that's an error, or null without one.
fn fitted(number: Expr, to: SmallInt, error: Option<&str>) -> Result<Expr> {
    let is_beyond = |op, limit: i64| compare(op, number.clone(), Expr::constant(limit, to.stored()));
    let is_outside = types::or(is_beyond(Comparison::Lt, to.limits().min)?, is_beyond(Comparison::Gt, to.limits().max)?);
    let number = match error {
        Some(error) => unless(is_outside, error, number)?,
        None => Expr::case_if_needed(is_outside, Expr::null(to.stored()), number),
    };
    Ok(number.with_small(Type::Small(to)))
}

/// A cast to a small number. If the value is one with a smaller range, it always fits.
pub fn cast(value: Expr, to: SmallInt, or_null: bool) -> Result<Expr> {
    if let Type::Small(from) = value.ty && from.stored() == to.stored() && from.limits().min >= to.limits().min && from.limits().max <= to.limits().max {
        return Ok(value.without_small().with_small(Type::Small(to)));
    }
    let value = value.without_small();
    if or_null { fitted(types::try_cast(value, to.stored())?, to, None) } else { fitted(types::cast(value, to.stored())?, to, Some(&format!("a number doesn't fit in {to}"))) }
}

/// The smallest type that has all values of both.
pub fn common(left: SmallInt, right: SmallInt) -> Type {
    let holds = |ty: &SmallInt| [left, right].iter().all(|side| side.limits().min >= ty.limits().min && side.limits().max <= ty.limits().max);
    match [SmallInt::Int8, SmallInt::UInt8, SmallInt::Int16, SmallInt::UInt16, SmallInt::UInt32].into_iter().find(holds) {
        Some(small) => Type::Small(small),
        None if [left, right].contains(&SmallInt::UInt32) => Type::Int64,
        None => Type::Int32,
    }
}

/// Calculates something with small numbers. If all of them have a sign, the result is one as well, and it's an error if it doesn't fit. All three others do that for two
/// `SMALLINT`. Next to anything else, and without a sign, a small number is a larger one.
pub fn calculated<const N: usize>(sides: [Expr; N], calculate: impl FnOnce([Expr; N]) -> Result<Expr>) -> Result<Expr> {
    let small = |side: &Expr| if let Type::Small(small) = side.ty { Some(small).filter(|small| small.is_signed()) } else { None };
    let to = sides.iter().map(small).collect::<Option<Vec<_>>>().and_then(|all| all.into_iter().max_by_key(|small| small.limits().max));
    let result = calculate(sides.map(Expr::without_small))?;
    match to {
        Some(to) if types::is_number(result.ty) => {
            let error = format!("a result doesn't fit in {to}. It has more room if one of the numbers is cast to INTEGER");
            fitted(types::cast(result, to.stored())?, to, Some(&error))
        }
        _ => Ok(result),
    }
}

/// If it's one of the names for `UBIGINT`.
pub fn is_unsigned(ty: &DataType) -> bool {
    ["UBIGINT", "UINT64", "BIGINT UNSIGNED"].contains(&&ty.to_string().to_uppercase()[..])
}

/// `&`, `|`, `xor`, `<<` or `>>`.
pub fn of_bits(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    // A null doesn't say anything about the type.
    let [left, right] = [left, right].map(|side| if is_null(&side) { side.without_small() } else { side });
    let is_small = |side: &Expr| matches!(side.ty, Type::Small(_));
    if is_small(&left) || is_small(&right) {
        return calculated([left, right], |[left, right]| of_bits(op, left, right));
    }
    check([&left, &right])?;
    let is_shift = matches!(op, Arithmetic::ShiftLeft | Arithmetic::ShiftRight);
    let right = if is_shift && right.ty == Type::UInt64 { types::cast(right, Type::Int64)? } else { right };
    if [left.ty, right.ty].contains(&Type::UInt64) {
        return unsigned::calculated_bits(op, left, right);
    }
    let is_large = |side: &Expr| side.ty == Type::Int64 && !is_null(side);
    let ty = match op {
        // As for any other calculation, bits that don't fit are an error. With 64 of them, that's rare.
        Arithmetic::ShiftLeft => Type::Int64,
        Arithmetic::ShiftRight => left.ty,
        _ if is_large(&left) || is_large(&right) => Type::Int64,
        _ => Type::Int32,
    };
    // Comparisons with constants know what to do with these, and so do statistics.
    let same = |op| if op == Arithmetic::ShiftLeft { Arithmetic::Multiply } else { Arithmetic::Floor };
    match (op, constant(&right)) {
        (Arithmetic::ShiftLeft | Arithmetic::ShiftRight, Some(by @ 0..=62)) => Ok(types::calculation(same(op), left, types::long(1 << by), ty)),
        _ => Ok(types::calculation(op, left, right, ty)),
    }
}

/// `~`
pub fn flipped(value: Expr) -> Result<Expr> {
    if let Type::Small(_) = value.ty {
        return calculated([value], |[value]| flipped(value));
    }
    check([&value])?;
    if value.ty == Type::UInt64 {
        return Ok(unsigned::flipped(value));
    }
    let ty = value.ty;
    Ok(types::calculation(Arithmetic::Subtract, Expr::constant(-1, ty), value, ty))
}

/// `bit_count`. A negative number has as many bits as its type.
pub fn count_bits(value: Expr) -> Result<Expr> {
    if let Type::Small(small) = value.ty && small.is_signed() {
        // A negative one only has as many as its own type.
        let all = 2 * small.limits().max + 1;
        return count_bits(types::calculation(Arithmetic::And, types::converted(value.without_small(), Type::Int64), types::long(all), Type::Int64));
    }
    let value = value.without_small();
    check([&value])?;
    let bits = match value.ty {
        Type::Int32 => types::calculation(Arithmetic::And, value, types::long(u32::MAX as i64), Type::Int64),
        Type::UInt64 => unsigned::bits(value),
        _ => value,
    };
    Ok(match constant(&bits) {
        Some(bits) => Expr::constant(bits.count_ones() as i64, Type::Int32),
        None if is_null(&bits) => Expr::null(Type::Int32),
        None => bits.count_bits(),
    })
}

/// `to_hex` and `to_binary`, with a digit for each 4 bits or for every single one. As in DuckDB and DataFusion, a negative number has all 64 bits.
pub fn as_digits(value: Expr, each: u8) -> Result<Expr> {
    check([&value])?;
    let bits = if value.ty == Type::UInt64 { unsigned::bits(value) } else { value };
    Ok(Expr::in_form(bits, NumberForm::Bits(each)))
}

fn check<const N: usize>(sides: [&Expr; N]) -> Result<()> {
    match sides.into_iter().find(|side| !is_null(side) && !matches!(side.ty, Type::Int32 | Type::Int64 | Type::UInt64)) {
        Some(other) => unsupported(format!("the bits of {}", other.ty)),
        None => Ok(()),
    }
}
