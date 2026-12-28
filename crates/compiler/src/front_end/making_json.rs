//! Making JSON: `to_json(x)`, `json_object('a', 1)`, `json_array(1, 2)`, and what the aggregates `json_group_array(x)` and `json_group_object(k, x)` put together.
//!
//! All of it is text in the end. So an object is its constant parts and its values, one after the other, and a list is one text for each value with commas in between:
//!
//! ```text
//! json_object('a', x, 'b', s)    →    '{"a":' || x || ',"b":' || a string for s || '}'
//! ```

use super::{expression::{Scope, expression}, lists, types, unsupported};
use crate::{ConstantText, Expr, Result, TextFunction, Type, lists::Joined};
use sqlparser::ast;

/// How a value is written. Null stays null, because `to_json(NULL)` is.
pub fn to_json(value: Expr) -> Result<Expr> {
    let ty = value.ty;
    Ok(match ty.without_zone() {
        _ if types::is_null(&value) => Expr::null(Type::Json),
        Type::Json => value,
        Type::Text => Expr::of_text(TextFunction::JsonString, value).as_text(Type::Json),
        Type::Date | Type::Time | Type::Timestamp | Type::TimestampNs | Type::Interval(_) => types::concat(vec![Expr::text(b"\""), value, Expr::text(b"\"")])?.as_text(Type::Json),
        // JSON has neither infinity nor NaN. JavaScript also writes null in their place, and DuckDB something that isn't JSON.
        Type::Float32 | Type::Float64 => {
            let is_finite = types::is_finite(value.clone());
            let text = types::cast(value.clone(), Type::Text)?;
            let text = Expr::case_if_needed(is_finite, text, Expr::text(NULL));
            Expr::case_if_needed(value.is_present(), text, Expr::null(Type::Text)).as_text(Type::Json)
        }
        Type::List(_) => {
            let values = lists::each_value(value, Type::Text, &|value| Ok(to_json(value)?.as_text(Type::Text)))?;
            let joined = Joined { separator: ConstantText::new(b","), null: Some(ConstantText::new(NULL)), in_brackets: true };
            lists::joined(values, joined).as_text(Type::Json)
        }
        _ => types::cast(value, Type::Text)?.as_text(Type::Json),
    })
}

const NULL: &[u8] = b"null";

/// The same within an array or an object, where null is a value as well. As text.
pub fn part(value: Expr) -> Result<Expr> {
    let json = to_json(value)?.as_text(Type::Text);
    Ok(Expr::case_if_needed(json.clone().is_present(), json, Expr::text(NULL)))
}

/// `"key":value`, as text.
pub fn member(key: Expr, value: Expr) -> Result<Expr> {
    let key = types::cast(key, Type::Text)?;
    let is_null = key.clone().is_null();
    let key = if types::is_null(&key) { Expr::text(b"") } else { Expr::case_if_needed(is_null.clone(), Expr::text(b""), key) };
    let member = types::concat(vec![Expr::of_text(TextFunction::JsonString, key), Expr::text(b":"), part(value)?])?;
    types::unless(is_null, "the key of a value in JSON can't be null", member)
}

/// Everything between brackets, with commas in between.
fn between(brackets: [&[u8]; 2], parts: Vec<Expr>) -> Result<Expr> {
    let mut all = vec![Expr::text(brackets[0])];
    for (number, part) in parts.into_iter().enumerate() {
        all.extend((number > 0).then(|| Expr::text(b",")));
        all.push(part);
    }
    all.push(Expr::text(brackets[1]));
    Ok(types::concat(all)?.as_text(Type::Json))
}

/// `json_array(1, 'a')`
pub fn array(values: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    between([b"[", b"]"], values.iter().map(|value| part(expression(value, scope)?)).collect::<Result<_>>()?)
}

/// `json_object('key', 1, 'other', 'a')`
pub fn object(expr: &ast::Expr, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    if arguments.len() % 2 > 0 {
        return unsupported(format!("`{expr}`, because the last key has no value"));
    }
    of_fields(arguments.chunks(2).map(|pair| Ok((expression(&pair[0], scope)?, expression(&pair[1], scope)?))).collect::<Result<_>>()?)
}

/// An object, given the keys and the values of its fields.
pub fn of_fields(fields: Vec<(Expr, Expr)>) -> Result<Expr> {
    between([b"{", b"}"], fields.into_iter().map(|(key, value)| member(key, value)).collect::<Result<_>>()?)
}

/// What an aggregate returns, given all parts with commas in between. Without any rows, that's null.
pub fn of_rows(parts: Expr, is_object: bool) -> Expr {
    let brackets: [&[u8]; 2] = if is_object { [b"{", b"}"] } else { [b"[", b"]"] };
    let json = Expr::concat(vec![Expr::text(brackets[0]), parts.clone(), Expr::text(brackets[1])]);
    Expr::case_if_needed(parts.is_present(), json, Expr::null(Type::Text)).as_text(Type::Json)
}
