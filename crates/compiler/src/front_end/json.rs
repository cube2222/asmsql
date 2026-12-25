//! JSON in SQL: getting values out of it, such as with `n->'x'`, `n->>'$.x.y'`, `n.x` and `n['x']`, comparing them, and functions.

use super::{expression::{Scope, expression, integer, one_of_constants, string}, types, unsupported};
use crate::{
    Comparison, Error, Expr, JsonFunction, Result, Type,
    json_values::{Form, Step, path, position},
};
use sqlparser::ast::{self, AccessExpr, Ident, Subscript};

/// The column of a query that an expression stands for. If a name with several parts isn't one, it may still be a field of a column.
pub fn column<'a, S: Scope<'a> + ?Sized>(expr: &ast::Expr, scope: &mut S) -> Result<Option<Expr>> {
    match scope.column(expr) {
        Err(Error::UnknownColumn(_)) if let ast::Expr::CompoundIdentifier(_) = expr => Ok(None),
        column => column,
    }
}

/// `n.x.y`, where the first name is a column with JSON, or the first two are its table and the column.
pub fn field(names: &[Ident], scope: &mut dyn Scope) -> Result<Expr> {
    for count in [2, 1].into_iter().filter(|count| names.len() > *count) {
        let (first, fields) = names.split_at(count);
        let first = if let [name] = first { ast::Expr::Identifier(name.clone()) } else { ast::Expr::CompoundIdentifier(first.to_vec()) };
        match scope.column(&first) {
            Ok(Some(value)) if value.ty == Type::Json => return find(value, fields.iter().map(key).collect(), Form::Json),
            Ok(_) | Err(Error::UnknownColumn(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Err(Error::UnknownColumn(ast::Expr::CompoundIdentifier(names.to_vec()).to_string()))
}

fn key(name: &Ident) -> Step {
    Step::Key(name.value.as_str().into())
}

/// `n['x'][0].y`. The names before the first bracket are as in [`field`].
pub fn fields(expr: &ast::Expr, root: &ast::Expr, chain: &[AccessExpr], scope: &mut dyn Scope) -> Result<Expr> {
    let name = |part: &AccessExpr| if let AccessExpr::Dot(ast::Expr::Identifier(name)) = part { Some(name.clone()) } else { None };
    let first: Vec<Ident> = chain.iter().map_while(name).collect();
    // A single name isn't about a table.
    let named = |names: &[Ident]| {
        let all = [names, &first].concat();
        if let [name] = &all[..] { ast::Expr::Identifier(name.clone()) } else { ast::Expr::CompoundIdentifier(all) }
    };
    let (root, chain) = match root {
        ast::Expr::Identifier(name) => (named(std::slice::from_ref(name)), &chain[first.len()..]),
        ast::Expr::CompoundIdentifier(names) => (named(names), &chain[first.len()..]),
        root => (root.clone(), chain),
    };
    let step = |part: &AccessExpr| match part {
        AccessExpr::Dot(ast::Expr::Identifier(name)) => Some(key(name)),
        AccessExpr::Subscript(Subscript::Index { index }) => match string(index) {
            Some(ast::Value::SingleQuotedString(key)) => Some(Step::Key(key.as_str().into())),
            _ => integer(index).map(place),
        },
        _ => None,
    };
    let Some(path) = chain.iter().map(step).collect() else { return unsupported(expr) };
    let value = expression(&root, scope)?;
    if value.ty == Type::Json { find(value, path, Form::Json) } else { unsupported(format!("`{expr}`, because `{root}` isn't JSON")) }
}

fn place(number: i128) -> Step {
    position(number.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

/// `value->step`, or `value->>step`. The step is a key, a position, or a path that starts with `$`.
pub fn access(expr: &ast::Expr, value: &ast::Expr, step: &ast::Expr, form: Form, scope: &mut dyn Scope) -> Result<Expr> {
    let path = match (string(step), integer(step)) {
        (Some(ast::Value::SingleQuotedString(text)), _) if text.starts_with('$') => path(text).or_else(|reason| unsupported(format!("the path `{text}`: {reason}")))?,
        (Some(ast::Value::SingleQuotedString(key)), _) => vec![Step::Key(key.as_str().into())],
        (_, Some(number)) => vec![place(number)],
        _ => return unsupported(format!("`{expr}`, because only constants can say where a value in JSON is")),
    };
    let value = expression(value, scope)?;
    match value.ty {
        Type::Json => find(value, path, form),
        _ if types::is_null(&value) || value.ty == Type::Text => find(types::cast(value, Type::Json)?, path, form),
        ty => unsupported(format!("`{expr}`, because it's about {ty} and not JSON")),
    }
}

/// The value at a path in JSON.
fn find(json: Expr, path: Vec<Step>, form: Form) -> Result<Expr> {
    let is_same = path.is_empty() && form == Form::Json;
    Ok(if is_same { json } else { Expr::json(JsonFunction { path: path.into(), form }, json) })
}

// ---- Comparisons ----

/// A value in JSON if it's of this kind already, and otherwise null.
fn only(json: Expr, ty: Type) -> Expr {
    Expr::json(JsonFunction { path: [].into(), form: Form::Only(ty) }, json)
}

/// The number for comparing with one that's too large for any type.
pub fn as_number(value: Expr) -> Expr {
    if value.ty == Type::Json { only(value, Type::Float64) } else { value }
}

/// A value as a condition. In JSON, only `true` and `false` are one, and everything else is null.
pub fn as_condition(value: Expr) -> Expr {
    if value.ty == Type::Json { only(value, Type::Boolean) } else { value }
}

/// Floats have all whole numbers below this one, and none of the others is rounded to one of those.
const FIRST_WIDE: u64 = 1 << 53;

/// Whether a number can't be a float without rounding. For columns, that's about all numbers of their type.
fn is_wide(number: &Expr) -> bool {
    number.ty == Type::Int64 && types::constant(number).is_none_or(|number| number.unsigned_abs() >= FIRST_WIDE)
}

/// A condition about the number that a value in JSON is. Usually, it's a float for that. If that isn't exact enough, whole numbers are
/// compared as such.
fn by_number(json: Expr, is_wide: bool, condition: &mut dyn FnMut(Expr) -> Result<Expr>) -> Result<Expr> {
    let float = condition(only(json.clone(), Type::Float64))?;
    if !is_wide {
        return Ok(float);
    }
    let whole = only(json, Type::Int64);
    Ok(types::case(whole.clone().is_present(), condition(whole)?, float))
}

/// Compares a value in JSON with something of another type, going by what the value is. So the number 5 is the same as 5.0, but not as the
/// string `'5'`. For values that are of another kind, the result is null.
pub fn compare(op: Comparison, json: Expr, other: Expr) -> Result<Expr> {
    match other.ty {
        ty @ (Type::Text | Type::Boolean) => types::compare(op, only(json, ty), other),
        ty if types::is_number(ty) || ty.is_float() => by_number(json, is_wide(&other), &mut |number| types::compare(op, number, other.clone())),
        ty => unsupported(format!("comparing JSON with {ty}. It needs a cast, such as `x::{ty}`")),
    }
}

/// `x IN (...)` for a value in JSON.
pub fn one_of(json: Expr, list: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let (mut texts, mut numbers, mut others, mut is_any_wide) = (vec![], vec![], vec![], false);
    for expr in list {
        if string(expr).is_some() {
            texts.push(expr);
        } else if integer(expr).is_some_and(|number| i64::try_from(number).is_err()) {
            numbers.push(expr);
        } else {
            let value = expression(expr, scope)?;
            match types::constant(&value) {
                Some(_) if types::is_number(value.ty) || value.ty.is_float() => {
                    is_any_wide |= is_wide(&value);
                    numbers.push(expr);
                }
                _ => others.push(value),
            }
        }
    }
    let mut parts = vec![];
    if !texts.is_empty() {
        parts.push(one_of_constants(only(json.clone(), Type::Text), &texts, scope)?);
    }
    if !numbers.is_empty() {
        parts.push(by_number(json.clone(), is_any_wide, &mut |number| one_of_constants(number, &numbers, scope))?);
    }
    for other in others {
        parts.push(types::compare(Comparison::Eq, json.clone(), other)?);
    }
    Ok(parts.into_iter().reduce(types::or).expect("the list isn't empty"))
}

// ---- Functions ----

/// `json_type` and others, which are about the value itself, or about the one at a path.
pub fn function(expr: &ast::Expr, form: Form, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    match arguments {
        [value] => {
            let json = types::cast(expression(value, scope)?, Type::Json)?;
            Ok(Expr::json(JsonFunction { path: [].into(), form }, json))
        }
        [value, path] => access(expr, value, path, form, scope),
        _ => unsupported(expr),
    }
}

/// Whether there's a value at a path, also if it's null.
pub fn exists(expr: &ast::Expr, value: &ast::Expr, path: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let found = access(expr, value, path, Form::Json, scope)?;
    let is_null = expression(value, scope)?.is_null();
    Ok(types::case(is_null, Expr::null(Type::Boolean), found.is_present()))
}

/// Whether a text is JSON.
pub fn is_valid(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    match value.ty {
        _ if types::is_null(&value) => Ok(Expr::null(Type::Boolean)),
        Type::Text | Type::Json => Ok(Expr::can_be_parsed(value.as_text(Type::Text), Type::Json)),
        _ => unsupported(expr),
    }
}
