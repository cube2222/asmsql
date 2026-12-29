//! Functions of texts that hardly need anything from the rest of the front end.

use super::{
    expression::{Scope, constant_text, is_null, like, of_regex, of_text, text, whole_number},
    types::{self, calculation, either, long, unless},
    unsupported,
};
use crate::{Arithmetic, CalculatedRegex, Comparison, Expr, NumberForm, Result, RowFunction, TextFunction, Type};
use sqlparser::ast;

/// `None` if there's no function with this name here.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let of = |function: TextFunction, value: &ast::Expr, scope: &mut dyn Scope| of_text(expr, function, value, scope);
    Some(match (name, arguments) {
        ("ascii", [value]) => of(TextFunction::CodePoint, value, scope),
        ("bit_length", [value]) => of(TextFunction::Length, value, scope).map(|bytes| calculation(Arithmetic::Multiply, bytes, long(8), Type::Int64)),
        // In bytes.
        ("strlen" | "octet_length", [value]) => of(TextFunction::Length, value, scope),
        ("sha256", [value]) => of(TextFunction::Sha256, value, scope),
        ("chr", [number]) => whole_number(expr, number, scope).and_then(character),
        ("translate", [value, from, to]) => translated(expr, [value, from, to], scope),
        ("overlay", [value, new, start, len @ ..]) if len.len() <= 1 => overlaid(expr, [value, new, start], len.first(), scope),
        _ => return None,
    })
}

/// The character with a number. There's none for the halves of a pair in UTF-16, and 0 isn't allowed in PostgreSQL.
fn character(number: Expr) -> Result<Expr> {
    let is = |op, limit: i64| Expr::compare(op, number.clone(), long(limit));
    let is_half = is(Comparison::Ge, 0xd800).and(is(Comparison::Le, 0xdfff));
    let is_wrong = is(Comparison::Le, 0).or(is(Comparison::Gt, char::MAX as i64)).or(is_half);
    unless(is_wrong, "there's no character with this number", Expr::in_form(number, NumberForm::Character))
}

fn translated(expr: &ast::Expr, values: [&ast::Expr; 3], scope: &mut dyn Scope) -> Result<Expr> {
    Ok(Expr::of_row(RowFunction::Translate, values.into_iter().map(|value| text(expr, value, scope)).collect::<Result<_>>()?))
}

/// `overlay(value PLACING new FROM start FOR len)`: the same text with another one in place of a part. If there's no length, it's as long as the new part.
pub fn overlaid(expr: &ast::Expr, [value, new, start]: [&ast::Expr; 3], len: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let (value, new, start) = (text(expr, value, scope)?, text(expr, new, scope)?, whole_number(expr, start, scope)?);
    let len = len.map_or_else(|| Ok(Expr::of_text(TextFunction::Characters, new.clone())), |len| whole_number(expr, len, scope))?;
    // No text is as long as that, and nothing overflows with it.
    let within = |number: Expr| {
        let [least, most] = [long(-(u32::MAX as i64)), long(u32::MAX as i64)];
        let number = either(Expr::compare(Comparison::Gt, number.clone(), most.clone()), most, number);
        either(Expr::compare(Comparison::Lt, number.clone(), least.clone()), least, number)
    };
    let is_before = Expr::compare(Comparison::Lt, start.clone(), long(1));
    let from = calculation(Arithmetic::Subtract, within(start), long(1), Type::Int64);
    let to = calculation(Arithmetic::Add, from.clone(), within(len), Type::Int64);
    let part = |from: Expr, to: Expr| Expr::of_row(RowFunction::Substring, vec![value.clone(), from, to]);
    let result = types::concat(vec![part(long(0), from), new, part(to, long(RowFunction::NO_END))])?;
    unless(is_before, "the first character of `overlay` has the number 1", result)
}

/// `value SIMILAR TO pattern`
pub fn similar(expr: &ast::Expr, value: &ast::Expr, pattern: &ast::Expr, escape: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let special = |char: char| "|*+?{}()[]".contains(char);
    if constant_text(pattern).is_some_and(|pattern| !pattern.contains(special)) || escape.is_some_and(is_null) {
        return like(expr, value, pattern, escape, false, scope);
    }
    let escape = match escape.map(constant_text) {
        None => Some('\\'),
        Some(Some(text)) if text.chars().count() <= 1 => text.chars().next(),
        _ => return unsupported(format!("`{expr}`, because the escape character isn't a single constant one")),
    };
    of_regex(expr, value, &[pattern], Ok(CalculatedRegex::similar(escape)), scope)
}
