//! Getting values out of JSON in SQL: `n->'x'`, `n->>'$.x.y'`, `n.x`, `n['x']`, and the functions that do the same.

use super::{expression::{Scope, expression, integer, string}, types, unsupported};
use crate::{
    Error, Expr, JsonFunction, Result, Type,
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
