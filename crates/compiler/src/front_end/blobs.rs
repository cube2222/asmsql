//! Bytes, as the type `BLOB`. They are stored like texts, so nearly everything is a function of the text that has the same bytes. How they are written is in [`text::blobs`](crate::blobs).

use super::{expression::{Scope, constant_text, expression, no_text, string}, types::{self, unless}, unsupported};
use crate::{Encoding, Error, Expr, ExprKind, Result, TextFunction, Type, blobs::{START, read}, text::cannot_convert};
use sqlparser::ast;
use std::sync::Arc;

/// What [`try`](super::tries) calls `decode`, so that bytes that aren't valid UTF-8 give null. Nobody can write it like that.
pub const TRY_DECODE: &str = "try decode";

fn known(bytes: &[u8]) -> Expr {
    Expr { ty: Type::Blob, ..Expr::text(bytes) }
}

/// A cast from text.
pub fn of_text(value: Expr) -> Result<Expr> {
    match &value.kind {
        ExprKind::Text(text) => read(text.bytes()).map(|bytes| known(&bytes)).ok_or_else(|| Error::NotConverted(cannot_convert(text.bytes(), Type::Blob))),
        _ => Ok(Expr::parsed(value, Type::Blob)),
    }
}

/// `X'00ff'`
pub fn of_digits(digits: &str) -> Result<Expr> {
    if !Encoding::Hex.simple_is_encoded(digits.as_bytes()) {
        return unsupported(format!("`X'{digits}'`. It needs pairs of hexadecimal digits"));
    }
    Ok(known(&Encoding::Hex.simple_decode(digits.as_bytes())))
}

/// As a text: `\x00ff`.
pub fn printed(value: Expr) -> Expr {
    Expr::concat(vec![Expr::text(START), Expr::of_text(TextFunction::Encode(Encoding::Hex), value.as_text(Type::Text))])
}

/// The bytes that a constant stands for next to a `BLOB` or a `UUID`, if it's one.
pub fn constant(expr: &ast::Expr, ty: Type, scope: &mut dyn Scope) -> Result<Option<Arc<[u8]>>> {
    let value = expression(expr, scope)?;
    let value = if string(expr).is_some() { types::cast(value, ty)? } else { value };
    Ok(if let ExprKind::Text(bytes) = &value.kind && value.ty == ty { Some(bytes.bytes().into()) } else { None })
}

/// A constant text next to bytes becomes bytes, too.
pub fn next_to_each_other(written: [&ast::Expr; 2], [left, right]: [Expr; 2]) -> Result<[Expr; 2]> {
    let next_to = |side: Expr, written: &ast::Expr, other: Type| if other == Type::Blob && (string(written).is_some() || types::is_null(&side)) { types::cast(side, other) } else { Ok(side) };
    let (left_ty, right_ty) = (left.ty, right.ty);
    Ok([next_to(left, written[0], right_ty)?, next_to(right, written[1], left_ty)?])
}

/// One right after the other.
pub fn joined(parts: Vec<Expr>) -> Expr {
    Expr::concat(parts.into_iter().map(|part| part.as_text(Type::Text)).collect()).as_text(Type::Blob)
}

/// An argument of a function that takes texts as well as bytes.
pub fn or_text(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    match value.ty {
        _ if types::is_null(&value) => Ok(Expr::null(Type::Text)),
        Type::Blob => Ok(value),
        ty if ty.is_string() => Ok(value.as_text(Type::Text)),
        ty => no_text(expr, ty),
    }
}

/// An argument that has to be bytes. A constant text becomes some.
pub fn expected(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let known = expression(value, scope)?;
    match known.ty {
        _ if types::is_null(&known) => Ok(Expr::null(Type::Blob)),
        Type::Blob => Ok(known),
        _ if string(value).is_some() => types::cast(known, Type::Blob),
        ty => unsupported(format!("`{expr}`, because `{value}` is a {ty}, and not a BLOB")),
    }
}

/// Whether that's the name of the only encoding that texts have.
pub fn is_utf8(encoding: &ast::Expr) -> bool {
    constant_text(encoding).is_some_and(|name| ["utf8", "utf-8", "utf_8"].contains(&&name.to_lowercase()[..]))
}

/// The text that has these bytes. If they aren't valid UTF-8, that's an error, or null.
pub fn characters(bytes: Expr, or_null: bool) -> Result<Expr> {
    let text = bytes.as_text(Type::Text);
    let is_right = Expr::of_text(TextFunction::IsUtf8, text.clone());
    if or_null { Ok(Expr::case(is_right, text, Expr::null(Type::Text))) } else { unless(is_right.negated(), "bytes aren't valid UTF-8, so they are no text", text) }
}
