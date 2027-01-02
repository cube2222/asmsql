//! Making JSON: `to_json(x)`, also for a whole row as `to_json(t)`, `json_object('a', 1)`, `json_array(1, 2)`, and what the aggregates `json_group_array(x)` and `json_group_object(k, x)` put together.
//!
//! All of it is text in the end. So an object is its constant parts and its values, one after the other, and a list is one text for each value with commas in between:
//!
//! ```text
//! json_object('a', x, 'b', s)    →    '{"a":' || x || ',"b":' || a string for s || '}'
//! ```

use super::{Columns, expression::{Scope, expression}, lists, maps, structs, types, unsupported};
use crate::{ConstantText, Expr, Result, TextFunction, Type, lists::Joined};
use sqlparser::ast;

/// How a value is written. Null stays null, because `to_json(NULL)` is.
pub fn to_json(value: Expr) -> Result<Expr> {
    let ty = value.ty;
    Ok(match ty.without_zone() {
        _ if types::is_null(&value) => Expr::null(Type::Json),
        Type::Json => value,
        Type::Text => Expr::of_text(TextFunction::JsonString, value).as_text(Type::Json),
        Type::Blob => Expr::of_text(TextFunction::JsonString, types::cast(value, Type::Text)?).as_text(Type::Json),
        Type::Date | Type::Time | Type::TimeNs | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) | Type::Interval(_) | Type::Uuid => types::concat(vec![Expr::text(b"\""), value, Expr::text(b"\"")])?.as_text(Type::Json),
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
        Type::Struct(_) => structs::to_json(value)?,
        Type::Small(_) | Type::Array(_) => to_json(value.without_small())?,
        Type::Map(_) => maps::to_json(value)?,
        Type::Boolean | Type::Int32 | Type::Int64 | Type::UInt64 | Type::Decimal { .. } | Type::LargeDecimal { .. } => types::cast(value, Type::Text)?.as_text(Type::Json),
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

/// A value within JSON. The name of a table stands for an object with all of its columns, as in `to_json(t)`, and `{'a': 1}` is also one.
pub fn value(expr: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    match expr {
        ast::Expr::Nested(inner) => value(inner, scope),
        ast::Expr::Dictionary(fields) => of_fields(fields.iter().map(|field| Ok((Expr::text(field.key.value.as_bytes()), value(&field.value, scope)?))).collect::<Result<_>>()?),
        ast::Expr::Identifier(name) if let Some(row) = row(name, scope)? => Ok(row),
        _ => expression(expr, scope),
    }
}

/// The row of a table with this name.
fn row(table: &ast::Ident, scope: &mut dyn Scope) -> Result<Option<Expr>> {
    let Some(Columns { supported, unsupported: others, .. }) = scope.row(table) else { return Ok(None) };
    if let Some(column) = others.first() {
        return unsupported(format!("`{table}` as JSON, because of its column `{}`, {}", column.name, column.reason));
    }
    of_fields(supported.into_iter().map(|column| (Expr::text(column.name.as_bytes()), column.expr)).collect()).map(Some)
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
    of_values(values.iter().map(|item| value(item, scope)).collect::<Result<_>>()?)
}

/// An array with these values.
pub fn of_values(values: Vec<Expr>) -> Result<Expr> {
    between([b"[", b"]"], values.into_iter().map(part).collect::<Result<_>>()?)
}

/// The arguments of `json_object('key': 1, 'other' VALUE 'a')`, as in standard SQL. They become the same as for [`object`].
pub fn with_keys(function: &ast::Function) -> Option<Vec<ast::Expr>> {
    let ast::Function { args: ast::FunctionArguments::List(ast::FunctionArgumentList { duplicate_treatment: None, args, clauses }), .. } = function else { return None };
    // That's what happens anyway.
    let is_usual = |clause: &ast::FunctionArgumentClause| matches!(clause, ast::FunctionArgumentClause::JsonNullClause(ast::JsonNullClause::NullOnNull));
    let pair = |argument: &ast::FunctionArg| match argument {
        ast::FunctionArg::ExprNamed { name, arg: ast::FunctionArgExpr::Expr(value), operator: ast::FunctionArgOperator::Colon | ast::FunctionArgOperator::Value } => Some([name.clone(), value.clone()]),
        _ => None,
    };
    if clauses.iter().all(is_usual) { args.iter().map(pair).collect::<Option<Vec<_>>>().map(|pairs| pairs.concat()) } else { None }
}

/// `json_object('key', 1, 'other', 'a')`
pub fn object(expr: &ast::Expr, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    if arguments.len() % 2 > 0 {
        return unsupported(format!("`{expr}`, because the last key has no value"));
    }
    of_fields(arguments.chunks(2).map(|pair| Ok((expression(&pair[0], scope)?, value(&pair[1], scope)?))).collect::<Result<_>>()?)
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
