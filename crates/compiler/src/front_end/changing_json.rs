//! Changing JSON: `a || b`, `a - 'key'` and `a #- '{a,b}'` as in PostgreSQL, and `json_set`, `json_insert` and others as in both PostgreSQL and DuckDB.
//!
//! The two disagree on what a path is, so the path says which of them is meant. In PostgreSQL, it's a list of texts such as `'{a,0}'`, and a number in there can be a key as well. DuckDB has
//! paths such as `$.a[0]`, and makes objects that are missing on the way.

use super::{expression::{Scope, constant_text, expression}, json, lists, making_json, types, unsupported};
use crate::{
    Error, Expr, ExprKind, Result, RowFunction, Type,
    json_values::{Form, JsonChange, JsonFunction, Path, Shape, Step},
    lists::Item,
};
use sqlparser::ast;

fn change(how: JsonChange, values: Vec<Expr>) -> Expr {
    Expr::of_row(RowFunction::Json(how), values)
}

fn list(texts: &[String]) -> Expr {
    Expr::list(Type::Text, &texts.iter().map(|text| Some(Item::Bytes(text.as_bytes()))).collect::<Vec<_>>())
}

/// `a || b`, if that's about JSON. Like PostgreSQL, this takes a constant for JSON as well if the other side is, but only if it's an object or an array. In DuckDB, all of them are texts.
pub fn join(first: &Expr, second: &Expr) -> Option<Expr> {
    let as_json = |value: &Expr, other: &Expr| match &value.kind {
        _ if value.ty == Type::Json => Some(value.clone()),
        ExprKind::Text(text) if value.ty == Type::Text && other.ty == Type::Json && text.bytes().trim_ascii().starts_with(b"{") | text.bytes().trim_ascii().starts_with(b"[") => types::cast(value.clone(), Type::Json).ok(),
        _ => None,
    };
    Some(change(JsonChange::Join, vec![as_json(first, second)?, as_json(second, first)?]))
}

/// The value, if it's an array or an object, and otherwise an error.
fn nested(value: Expr, shape: Shape) -> Result<Expr> {
    let is_nested = Expr::json(JsonFunction { path: [].into(), form: Form::Is(shape) }, value.clone());
    Ok(Expr::case_if_needed(is_nested, value, Expr::null(Type::Json)))
}

/// `value - other`: without a key, without several of them, or without what's at a place in an array.
pub fn without(expr: &ast::Expr, value: Expr, other: Expr) -> Result<Expr> {
    match other.ty {
        _ if types::is_null(&other) => Ok(Expr::null(Type::Json)),
        Type::Text => Ok(change(JsonChange::WithoutKeys, vec![nested(value, Shape::Either)?, lists::make(vec![other])?])),
        Type::Int32 | Type::Int64 | Type::UInt64 => Ok(change(JsonChange::Without(Path::Texts), vec![nested(value, Shape::Array)?, lists::make(vec![types::cast(other, Type::Text)?])?])),
        ty if lists::values_of(ty) == Some(Type::Text) || lists::fits_any(&other) => Ok(change(JsonChange::WithoutKeys, vec![nested(value, Shape::Either)?, Expr { ty: Type::list(Type::Text), ..other }])),
        ty => unsupported(format!("`{expr}`, because {ty} is neither a key nor a place")),
    }
}

/// Whether a path is one as in PostgreSQL.
fn is_of_texts(path: &ast::Expr) -> bool {
    constant_text(path).is_none_or(|text| text.starts_with('{'))
}

/// A path as in PostgreSQL: `'{a,b,0}'`, or a list of texts.
fn texts_path(expr: &ast::Expr, path: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    if let Some(text) = constant_text(path) {
        let Some(keys) = json::texts_of_array(&text) else { return unsupported(format!("`{expr}`, because `{text}` isn't a path such as `{{a,b,0}}`")) };
        return Ok(list(&keys));
    }
    let path = expression(path, scope)?;
    match path.ty {
        _ if types::is_null(&path) => Ok(path),
        ty if lists::values_of(ty) == Some(Type::Text) => Ok(path),
        _ if lists::fits_any(&path) => Ok(list(&[])),
        ty => unsupported(format!("`{expr}`, because a path is a constant or a list of texts, and not {ty}")),
    }
}

/// `value #- path`
pub fn without_path(expr: &ast::Expr, value: &ast::Expr, path: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let (value, path) = (json::json_of(expr, value, scope)?, texts_path(expr, path, scope)?);
    Ok(change(JsonChange::Without(Path::Texts), vec![nested(value, Shape::Either)?, path]))
}

/// A path as in DuckDB: `$.a[0]`, `/a/0`, or a key. `None` if it's the value itself. Something can be added at `[#]`, which is the end of an array.
fn marked_path(expr: &ast::Expr, path: &ast::Expr) -> Result<Option<Expr>> {
    let Some(text) = constant_text(path) else { return unsupported(format!("`{expr}`, because only a constant can say where a value in JSON is")) };
    let mut steps: Vec<String> = vec![];
    if let Some(keys) = text.strip_prefix('/') {
        steps.extend(keys.split('/').map(|key| format!("/{}", key.replace("~1", "/").replace("~0", "~"))));
    } else {
        let (start, is_at_end) = text.strip_suffix("[#]").filter(|_| text.starts_with('$')).map_or((&text[..], false), |start| (start, true));
        for step in json::steps_of(start)? {
            steps.push(match step {
                Step::Key(key) => format!(".{key}"),
                Step::Position(position) => format!("[{position}"),
                _ => return unsupported(format!("`{expr}`, because the path can lead to several values")),
            });
        }
        steps.extend(is_at_end.then(|| "[#".into()));
    }
    Ok((!steps.is_empty()).then(|| list(&steps)))
}

/// The new value. Like the others, this reads a text as JSON, so `'"a"'` is a string, and `to_json(x)` makes one of any text.
fn new_value(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let new = making_json::value(value, scope)?;
    if new.ty != Type::Text {
        return making_json::to_json(new);
    }
    types::cast(new, Type::Json).map_err(|error| match error {
        Error::NotConverted(_) if let Some(text) = constant_text(value) => Error::Unsupported(format!("`{expr}`, because `{text}` isn't JSON. A string needs quotes in there, or `to_json({value})`")),
        error => error,
    })
}

/// A function that changes a value, if this is one.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let is_true = |value: &ast::Expr| if let ast::Expr::Value(value) = value && let ast::Value::Boolean(value) = value.value { Some(value) } else { None };
    let at_texts = |how: JsonChange, value: Expr, path: &ast::Expr, new: Expr, scope: &mut dyn Scope| Ok(change(how, vec![nested(value, Shape::Either)?, texts_path(expr, path, scope)?, new]));
    let with_texts = |adds: bool| JsonChange::With { path: Path::Texts, replaces: true, adds };
    Some(match (name, arguments) {
        ("json_set" | "json_insert", [value, path, new, flag]) if is_of_texts(path) && let Some(flag) = is_true(flag) => {
            let how = if name == "json_set" { with_texts(flag) } else { JsonChange::Insert { is_after: flag } };
            json::json_of(expr, value, scope).and_then(|value| at_texts(how, value, path, new_value(expr, new, scope)?, scope))
        }
        ("json_set" | "json_insert" | "json_replace", [value, changes @ ..]) if !changes.is_empty() && changes.len() % 2 == 0 => {
            let (replaces, adds) = (name != "json_insert", name != "json_replace");
            changes.chunks(2).try_fold(json::json_of(expr, value, scope), |value, pair| {
                let (value, new) = (value?, new_value(expr, &pair[1], scope)?);
                if is_of_texts(&pair[0]) {
                    let how = if replaces { with_texts(adds) } else { JsonChange::Insert { is_after: false } };
                    return Ok(at_texts(how, value, &pair[0], new, scope));
                }
                Ok(Ok(match marked_path(expr, &pair[0])? {
                    Some(path) => change(JsonChange::With { path: Path::Marked, replaces, adds }, vec![value, path, new]),
                    None if replaces => Expr::case_if_needed(value.is_present(), new, Expr::null(Type::Json)),
                    None => value,
                }))
            }).and_then(|value| value)
        }
        ("json_remove", [value, paths @ ..]) if !paths.is_empty() => {
            paths.iter().try_fold(json::json_of(expr, value, scope), |value, path| {
                Ok(Ok(match marked_path(expr, path)? {
                    Some(path) => change(JsonChange::Without(Path::Marked), vec![value?, path]),
                    None => Expr::null(Type::Json),
                }))
            }).and_then(|value| value)
        }
        ("json_merge_patch", [value, patches @ ..]) if !patches.is_empty() => {
            patches.iter().try_fold(json::json_of(expr, value, scope), |value, patch| {
                // As in the standard, nothing is the same as an object without fields.
                let value = types::first_present(vec![value?, types::cast(Expr::text(b"{}"), Type::Json)?]);
                Ok(Ok(change(JsonChange::Patch, vec![value, json::json_of(expr, patch, scope)?])))
            }).and_then(|value| value)
        }
        ("json_strip_nulls", [value]) => json::json_of(expr, value, scope).map(|value| change(JsonChange::WithoutNulls, vec![value])),
        // It's for people, so it's a text, and other functions can't take it for the usual form.
        ("json_pretty", [value]) => json::json_of(expr, value, scope).map(|value| change(JsonChange::Pretty, vec![value]).as_text(Type::Text)),
        _ => return None,
    })
}
