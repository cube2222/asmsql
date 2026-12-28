//! JSON in SQL: getting values out of it, such as with `n->'x'`, `n->>'$.x.y'`, `n.x` and `n['x']`, comparing them, and functions.

use super::{expression::{Scope, constant_text, expression, integer, one_of_constants, string}, lists, types, unsupported};
use crate::{
    Comparison, Error, Expr, ExprKind, JsonFunction, Result, Type,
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
    // The first ones can look into a list, whose values can be JSON.
    let (mut value, mut chain) = (expression(&root, scope)?, chain);
    while let (Type::List(_), Some((AccessExpr::Subscript(part), rest))) = (value.ty, chain.split_first()) {
        (value, chain) = (lists::part(expr, value, part, scope)?, rest);
    }
    if chain.is_empty() {
        return Ok(value);
    }
    let step = |part: &AccessExpr| match part {
        AccessExpr::Dot(ast::Expr::Identifier(name)) => Some(key(name)),
        AccessExpr::Subscript(Subscript::Index { index }) => match constant_text(index) {
            Some(key) => Some(Step::Key(key.as_str().into())),
            _ => integer(index).map(place),
        },
        _ => None,
    };
    let Some(path) = chain.iter().map(step).collect() else { return unsupported(expr) };
    if value.ty == Type::Json { find(value, path, Form::Json) } else { unsupported(format!("`{expr}`, because `{root}` is {} and neither a list nor JSON", value.ty)) }
}

fn place(number: i128) -> Step {
    position(number.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

/// `value->step`, or `value->>step`. The step is a key, a position, or a path that starts with `$`.
pub fn access(expr: &ast::Expr, value: &ast::Expr, step: &ast::Expr, form: Form, scope: &mut dyn Scope) -> Result<Expr> {
    let path = match (constant_text(step), integer(step)) {
        (Some(text), _) if text.starts_with('$') => path(&text).or_else(|reason| unsupported(format!("the path `{text}`: {reason}")))?,
        (Some(key), _) => vec![Step::Key(key.as_str().into())],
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

/// The value itself in another form.
fn in_form(json: Expr, form: Form) -> Expr {
    Expr::json(JsonFunction { path: [].into(), form }, json)
}

/// Text that's compared with a value in JSON is read as JSON as well. It fails if it isn't valid.
fn read(text: Expr) -> Result<Expr> {
    let is_constant = matches!(text.kind, ExprKind::Text(_));
    types::cast(text, Type::Json).map_err(|error| match error {
        Error::NotConverted(what) if is_constant => Error::NotJson(what.trim_end_matches(" to JSON").into()),
        error => error,
    })
}

/// The number for comparing with others. It fails for values that aren't one.
pub fn as_number(value: Expr) -> Expr {
    if value.ty == Type::Json { in_form(value, Form::Cast(Type::Float64)) } else { value }
}

/// A value as a condition.
pub fn as_condition(value: Expr) -> Expr {
    if value.ty == Type::Json { in_form(value, Form::Cast(Type::Boolean)) } else { value }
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
    let float = condition(as_number(json.clone()))?;
    if !is_wide {
        return Ok(float);
    }
    let whole = in_form(json, Form::Whole);
    Ok(Expr::case_if_needed(whole.clone().is_present(), condition(whole)?, float))
}

/// Whether a value in JSON is the same number as a whole one. It's either an equality of two whole numbers, or never true, so it can also
/// connect two tables.
fn is_whole(json: Expr, other: Expr) -> Result<Expr> {
    let whole = in_form(json.clone(), Form::Whole);
    let are_numbers = as_number(json).is_present().and(other.clone().is_present());
    let is_other = Expr::case_if_needed(are_numbers, Expr::constant(0, Type::Boolean), Expr::null(Type::Boolean));
    Ok(Expr::case_if_needed(whole.clone().is_present(), types::compare(Comparison::Eq, whole, other)?, is_other))
}

/// Compares a value in JSON with something of another type, which is the same as casting it first. So it fails for values that can't be
/// converted. Only text is read as JSON instead, and then both are compared by how they are written.
///
/// Numbers are floats for that, whatever the type of the other side is. In DuckDB, 7.5 is the same as 8, because it's rounded first.
pub fn compare(op: Comparison, json: Expr, other: Expr) -> Result<Expr> {
    match other.ty {
        Type::Text => types::compare(op, json, read(other)?),
        Type::Int64 if op == Comparison::Eq && is_wide(&other) => is_whole(json, other),
        ty if types::is_number(ty) || ty.is_float() => by_number(json, is_wide(&other), &mut |number| types::compare(op, number, other.clone())),
        ty => types::compare(op, types::cast(json, ty)?, other),
    }
}

/// What a value in JSON is for [`compare`], as far as it matters for whether it's null.
pub fn compared_with(json: Expr, other: Type) -> Result<Expr> {
    match other {
        Type::Text | Type::Json => Ok(json),
        ty if types::is_number(ty) || ty.is_float() => Ok(as_number(json)),
        ty => types::cast(json, ty),
    }
}

/// `x IN (...)` for a value in JSON. If it's the same as one of the strings, it doesn't have to be a number.
pub fn one_of(json: Expr, list: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let (mut texts, mut numbers, mut others, mut is_any_wide) = (vec![], vec![], vec![], false);
    for expr in list {
        if string(expr).is_some() {
            let ExprKind::Text(text) = read(expression(expr, scope)?)?.kind else { return unsupported(expr) };
            texts.push(text.bytes().into());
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
    let texts = (!texts.is_empty()).then(|| types::one_of_texts(json.clone(), texts));
    let numbers = if numbers.is_empty() { None } else { Some(by_number(json.clone(), is_any_wide, &mut |number| one_of_constants(number, &numbers, scope))?) };
    let mut parts = match (texts, numbers) {
        (Some(texts), Some(numbers)) => vec![Expr::case_if_needed(texts, Expr::constant(1, Type::Boolean), numbers)],
        (texts, numbers) => texts.into_iter().chain(numbers).collect(),
    };
    for other in others {
        parts.push(types::compare(Comparison::Eq, json.clone(), other)?);
    }
    Ok(parts.into_iter().reduce(Expr::or_if_needed).expect("the list isn't empty"))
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
    Ok(Expr::case_if_needed(is_null, Expr::null(Type::Boolean), found.is_present()))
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
