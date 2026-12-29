//! Whole numbers: types that are stored as larger ones, and what's about single bits.

use super::{types::{self, compare, constant, is_null, unless}, unsigned, unsupported};
use crate::{Arithmetic, Bounds, Comparison, Expr, NumberForm, Result, Type};
use sqlparser::ast::DataType;

/// A type for which we use a larger one. A cast makes sure that a number fits, but calculating with it can have any result that the larger one allows.
pub struct Small {
    name: &'static str,
    pub stored: Type,
    limits: Bounds,
}

/// If it's one of these.
pub fn small(ty: &DataType) -> Option<Small> {
    let (name, stored, min, max) = match &ty.to_string().to_uppercase()[..] {
        "TINYINT" | "INT1" => ("TINYINT", Type::Int32, i8::MIN as i64, i8::MAX as i64),
        "SMALLINT" | "INT2" | "INT16" | "SHORT" => ("SMALLINT", Type::Int32, i16::MIN as i64, i16::MAX as i64),
        "UTINYINT" | "UINT8" | "TINYINT UNSIGNED" => ("UTINYINT", Type::Int32, 0, u8::MAX as i64),
        "USMALLINT" | "UINT16" | "SMALLINT UNSIGNED" => ("USMALLINT", Type::Int32, 0, u16::MAX as i64),
        "UINTEGER" | "UINT32" | "INTEGER UNSIGNED" | "INT UNSIGNED" => ("UINTEGER", Type::Int64, 0, u32::MAX as i64),
        _ => return None,
    };
    Some(Small { name, stored, limits: Bounds::new(min, max) })
}

impl Small {
    pub fn cast(&self, value: Expr) -> Result<Expr> {
        let number = types::cast(value, self.stored)?;
        unless(self.is_outside(&number)?, &format!("a number doesn't fit in {}", self.name), number)
    }

    /// The same, but null for what can't be converted.
    pub fn try_cast(&self, value: Expr) -> Result<Expr> {
        let number = types::try_cast(value, self.stored)?;
        Ok(Expr::case_if_needed(self.is_outside(&number)?, Expr::null(self.stored), number))
    }

    fn is_outside(&self, number: &Expr) -> Result<Expr> {
        let is_beyond = |op, limit: i64| compare(op, number.clone(), Expr::constant(limit, self.stored));
        Ok(types::or(is_beyond(Comparison::Lt, self.limits.min)?, is_beyond(Comparison::Gt, self.limits.max)?))
    }
}

/// If it's one of the names for `UBIGINT`.
pub fn is_unsigned(ty: &DataType) -> bool {
    ["UBIGINT", "UINT64", "BIGINT UNSIGNED"].contains(&&ty.to_string().to_uppercase()[..])
}

/// `&`, `|`, `xor`, `<<` or `>>`.
pub fn of_bits(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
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
    check([&value])?;
    if value.ty == Type::UInt64 {
        return Ok(unsigned::flipped(value));
    }
    let ty = value.ty;
    Ok(types::calculation(Arithmetic::Subtract, Expr::constant(-1, ty), value, ty))
}

/// `bit_count`. A negative number has as many bits as its type.
pub fn count_bits(value: Expr) -> Result<Expr> {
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
