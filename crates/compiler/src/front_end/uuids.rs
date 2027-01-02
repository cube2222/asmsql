//! The type `UUID`: its casts, new ones, and what's in them. How they are stored and written is in [`text::uuid`](crate::uuid).
//!
//! The functions see one as two numbers with 64 bits, where the first bit of each is flipped, so that they have the same order:
//!
//! ```text
//! 019b76da-a800-7abc-8def-0123456789ab
//! the milliseconds since 1970, in version 7
//!               ^ the version
//!                    ^ the variant. The first two bits are 1 and 0 in all UUIDs that the standard is about
//! ```

use super::{expression::{Scope, expression}, types::{self, calculation, long, unless}, unsupported};
use crate::{Arithmetic, Comparison, Error, Expr, ExprKind, Result, RowFunction, SmallInt, TextFunction, Type, text::cannot_convert, uuid};
use extension::{UUID_LEN, calendar};
use sqlparser::ast;

/// A cast where one of both types is a `UUID`. With `or_null`, it's null if it isn't possible.
pub fn cast(value: Expr, ty: Type, or_null: bool) -> Result<Expr> {
    match (value.ty, ty) {
        _ if types::is_null(&value) => Ok(Expr::null(ty)),
        (Type::Text, Type::Uuid) => match &value.kind {
            ExprKind::Text(text) => match uuid::read(text.bytes()) {
                Some(bytes) => Ok(Expr { ty, ..Expr::text(&bytes) }),
                None if or_null => Ok(Expr::null(ty)),
                None => Err(Error::NotConverted(cannot_convert(text.bytes(), ty))),
            },
            _ if or_null => Ok(Expr::parsed_or_null(value, ty)),
            _ => Ok(Expr::parsed(value, ty)),
        },
        (Type::Json, Type::Uuid) => cast(types::text_of_json(value), ty, or_null),
        (Type::Blob, Type::Uuid) => {
            let is_wrong = types::compare(Comparison::Ne, Expr::of_text(TextFunction::Length, value.clone()), long(UUID_LEN as i64))?;
            let same = value.as_text(ty);
            if or_null { Ok(Expr::case_if_needed(is_wrong, Expr::null(ty), same)) } else { unless(is_wrong, "a UUID has exactly 16 bytes", same) }
        }
        (Type::Uuid, Type::Blob) => Ok(value.as_text(ty)),
        (Type::Uuid, Type::Text) => types::concat(vec![value]),
        (from, to) => unsupported(format!("casting {from} to {to}")),
    }
}

/// The functions about a UUID, if this is one of them.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let of: fn(Expr, &dyn Scope) -> Result<Expr> = match name {
        "uuid_extract_version" => |id, _| Ok(version(id)),
        "uuid_extract_timestamp" => |id, scope| time(id, Type::TimestampTz(scope.around().context.zone)),
        _ => return None,
    };
    let [value] = arguments else { return Some(unsupported(expr)) };
    Some(expression(value, scope).and_then(|value| match value.ty {
        Type::Uuid => of(value, scope),
        // As for all functions, that's only for constants.
        Type::Text if matches!(value.kind, ExprKind::Text(_)) => of(cast(value, Type::Uuid, false)?, scope),
        _ if types::is_null(&value) => of(Expr::null(Type::Uuid), scope),
        ty => unsupported(format!("`{expr}`, because that's a {ty}, and not a UUID")),
    }))
}

fn bits(op: Arithmetic, left: Expr, right: i64) -> Expr {
    calculation(op, left, long(right), Type::Int64)
}

fn halves(id: Expr) -> [Expr; 2] {
    [TextFunction::Prefix(64), TextFunction::SecondHalf].map(|half| Expr::of_text(half, id.clone()))
}

/// The value, or null for all UUIDs that the standard isn't about.
fn if_standard(second: Expr, value: Expr) -> Expr {
    let is_standard = [(Comparison::Ge, 0), (Comparison::Lt, 1 << 62)].map(|(op, limit)| Expr::compare(op, second.clone(), long(limit)));
    let ty = value.ty;
    Expr::case(is_standard.into_iter().reduce(Expr::and).expect("there are two"), value, Expr::null(ty))
}

fn number_of_version(first: Expr) -> Expr {
    bits(Arithmetic::And, bits(Arithmetic::ShiftRight, first, 12), 15)
}

/// As in PostgreSQL, a `SMALLINT`.
fn version(id: Expr) -> Expr {
    let [first, second] = halves(id);
    let ty = Type::Small(SmallInt::Int16);
    if_standard(second, number_of_version(first)).cast(ty.without_small()).with_small(ty)
}

/// When it was made, in versions 1 and 7. All others don't say that, so it's null for them, as in PostgreSQL.
fn time(id: Expr, ty: Type) -> Result<Expr> {
    let [first, second] = halves(id);
    let is_version = |number: i64| Expr::compare(Comparison::Eq, number_of_version(first.clone()), long(number));
    let sum = |parts: Vec<Expr>| parts.into_iter().reduce(|sum, part| calculation(Arithmetic::Add, sum, part, Type::Int64)).expect("there are some");
    // The first bit is flipped, which makes it that much smaller.
    let millis = sum(vec![bits(Arithmetic::ShiftRight, first.clone(), 16), long(1 << 47)]);
    let of_7 = bits(Arithmetic::Multiply, millis, 1000);
    // Steps of 100 ns since the Gregorian calendar started, on 1582-10-15. The low bits come first.
    const START: i64 = 141_427 * calendar::DAY;
    let low = sum(vec![bits(Arithmetic::ShiftRight, first.clone(), 32), long(1 << 31)]);
    let middle = bits(Arithmetic::Multiply, bits(Arithmetic::And, first.clone(), 0xffff_0000), 1 << 16);
    let high = bits(Arithmetic::Multiply, bits(Arithmetic::And, first.clone(), 0xfff), 1 << 48);
    let of_1 = bits(Arithmetic::Subtract, bits(Arithmetic::Floor, sum(vec![low, middle, high]), 10), START);
    let micros = Expr::case(is_version(7), of_7, Expr::case(is_version(1), of_1, Expr::null(Type::Int64)));
    Ok(if_standard(second, micros.cast(ty)))
}

/// A new one of version 4, or of version 7 if there's a time in microseconds, given two random numbers.
pub fn new([first, second]: [Expr; 2], time: Option<i64>) -> Expr {
    let first = match time {
        None => bits(Arithmetic::Or, bits(Arithmetic::And, first, !0xf000), 0x4000),
        Some(micros) => bits(Arithmetic::Or, bits(Arithmetic::And, first, 0xfff), i64::MIN + (micros.div_euclid(1000) << 16) + 0x7000),
    };
    Expr::of_row(RowFunction::Uuid, vec![first, bits(Arithmetic::And, second, (1 << 62) - 1)])
}
