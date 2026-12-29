//! Maps: `map {'a': 1, 'b': 2}`, their values, and functions.
//!
//! A map is two lists with the same length, its keys and its values. The planner only knows these, as for [`structs`]. So `m['a']` is the value at the place where the key is, and
//! `map_keys(m)` is one of the lists.

use super::{
    expression::{Scope, certain, exact},
    list_functions::{self, list},
    lists::{self, values_of},
    making_json, structs,
    types::{self, unless},
    unsupported,
};
use crate::{Comparison, ConstantText, Expr, ExprKind, JsonFunction, Result, TextFunction, Type, json_values::{Form, Shape, Step}, lists::Joined};
use sqlparser::ast;

/// The types of the keys and the values, if it's a map.
pub fn parts_of(ty: Type) -> Option<(Type, Type)> {
    if let Type::Map(of) = ty { Some(*of) } else { None }
}

/// The lists with its keys and its values.
fn taken_apart(map: Expr) -> (Expr, Expr) {
    let (key, value) = parts_of(map.ty).expect("it's a map");
    let mut columns = map.stored().into_iter();
    let mut next = |_| columns.next().expect("there's one for each part");
    (Expr::each_stored(Type::list(key), &mut next), Expr::each_stored(Type::list(value), &mut next))
}

/// Both lists have the same length, and are null together.
fn put_together(keys: Expr, values: Expr) -> Expr {
    let of = |list: &Expr| values_of(list.ty).expect("it's a list");
    let ty = Type::map(of(&keys), of(&values));
    Expr { ty, kind: ExprKind::Composite(keys.stored().into_iter().chain(values.stored()).collect()) }
}

// ---- Making them ----

/// From any lists. It's an error if they don't have the same length, or if a key is null or comes twice, or null if `or_null`.
fn checked(keys: Expr, values: Expr, or_null: bool) -> Result<Expr> {
    let count = || lists::length(keys.clone());
    let differs = |other: Expr| Expr::compare(Comparison::Ne, other, count());
    let is_null = keys.clone().is_null().or(values.clone().is_null());
    let ty = Type::map(values_of(keys.ty).expect("it's a list"), values_of(values.ty).expect("it's a list"));
    let checks = [
        (differs(lists::length(values.clone())), "a map needs as many values as keys"),
        (lists::has_nulls(keys.clone()), "the key of a map can't be null"),
        (differs(lists::length(list_functions::distinct(keys.clone().without_small())?)), "each key of a map has to be another one"),
    ];
    if or_null {
        let is_wrong = checks.into_iter().map(|(is_wrong, _)| is_wrong).fold(is_null, |any, is_wrong| Expr::or(any, is_wrong));
        return Ok(Expr::case_if_needed(is_wrong, Expr::null(ty), put_together(keys, values)));
    }
    // Every use of the map has the first part, or one of the others, so all of them say what's wrong.
    let part = |part: Expr| checks.iter().try_fold(part, |part, (is_wrong, error)| unless(is_wrong.clone(), error, part));
    let parts = keys.stored().into_iter().chain(values.stored()).map(part).collect::<Result<_>>()?;
    Ok(Expr::case_if_needed(is_null, Expr::null(ty), Expr { ty, kind: ExprKind::Composite(parts) }))
}

/// `map {'a': 1, 'b': x}`
pub fn literal(entries: &[ast::MapEntry], scope: &mut dyn Scope) -> Result<Expr> {
    if entries.is_empty() {
        return Ok(put_together(lists::empty(Type::Int32), lists::empty(Type::Int32)));
    }
    let mut same_type = |part: &dyn Fn(&ast::MapEntry) -> &ast::Expr| {
        let values = entries.iter().map(|entry| exact(part(entry), scope).map(Some)).collect::<Result<_>>()?;
        lists::make(types::alternatives(values)?)
    };
    let (keys, values) = (same_type(&|entry| &entry.key)?, same_type(&|entry| &entry.value)?);
    checked(keys, values, false)
}

/// The keys and values as a list of structs.
fn entries(map: Expr) -> Result<Expr> {
    let (keys, values) = taken_apart(map);
    let of = |list: &Expr| values_of(list.ty).expect("it's a list");
    let ty = Type::list(Type::with_fields(vec![("key".into(), of(&keys)), ("value".into(), of(&values))]));
    let are_there = lists::each_value(keys.clone(), Type::Boolean, &|_| Ok(Expr::constant(1, Type::Boolean)))?;
    let parts = [are_there].into_iter().chain(keys.stored()).chain(values.stored()).collect();
    Ok(Expr { ty, kind: ExprKind::Composite(parts) })
}

/// The other way round, for any list of structs or rows with two fields.
fn of_entries(expr: &ast::Expr, list: Expr) -> Result<Expr> {
    if types::is_null(&list) || lists::fits_any(&list) {
        let empty = || lists::empty(Type::Int32);
        return Ok(if types::is_null(&list) { Expr::null(Type::map(Type::Int32, Type::Int32)) } else { put_together(empty(), empty()) });
    }
    let of = values_of(list.ty).and_then(structs::fields_of).filter(|of| of.fields.len() == 2);
    let Some(of) = of else { return unsupported(format!("`{expr}` of {}, because it needs a list of keys and values", list.ty)) };
    let mut parts = list.stored().into_iter().skip(1);
    let mut next = |field: usize| Expr::each_stored(Type::list(of.fields[field].1), &mut |_| parts.next().expect("there's one for each part"));
    let keys = next(0);
    checked(keys, next(1), false)
}

// ---- Looking into them ----

/// `m['a']`, or null if there's no such key.
pub fn value_of(map: Expr, key: Expr) -> Result<Expr> {
    let (keys, values) = taken_apart(map);
    Ok(lists::item(values, lists::place_of(keys, key)?))
}

/// The same with a key from the query, which can also be written as a text if it's a date or the like.
pub fn at(map: Expr, key: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let (of, _) = parts_of(map.ty).expect("it's a map");
    value_of(map, lists::value_for(key, of, scope)?)
}

fn argument(expr: &ast::Expr, map: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let map = exact(map, scope)?;
    match parts_of(map.ty) {
        Some(_) => Ok(map),
        None if types::is_null(&map) => Ok(Expr::null(Type::map(Type::Int32, Type::Int32))),
        None => unsupported(format!("`{expr}`, because it's about {} and not a map", map.ty)),
    }
}

/// `None` if there's no function with this name here, or if it's about something else.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let mut map = |scope: &mut dyn Scope| argument(expr, &arguments[0], scope);
    Some(match (name, arguments) {
        ("map", []) => literal(&[], scope),
        ("map", [keys, values]) => list(expr, keys, scope).and_then(|keys| checked(keys, list(expr, values, scope)?, false)),
        ("map_from_entries", [entries]) => list(expr, entries, scope).and_then(|entries| of_entries(expr, entries)),
        ("cardinality", [value]) => match exact(value, scope) {
            Ok(map) if parts_of(map.ty).is_some() => Ok(lists::length(taken_apart(map).0)),
            // It's about a list.
            Ok(_) => return None,
            Err(error) => Err(error),
        },
        ("map_keys", [_]) => map(scope).map(|map| taken_apart(map).0),
        ("map_values", [_]) => map(scope).map(|map| taken_apart(map).1),
        ("map_entries", [_]) => map(scope).and_then(entries),
        ("map_extract_value", [_, key]) => map(scope).and_then(|map| at(map, key, scope)),
        // A list with the value, or without any.
        ("map_extract" | "element_at", [_, key]) => map(scope).and_then(|map| {
            let is_null = map.clone().is_null();
            let (keys, values) = taken_apart(map);
            let key = lists::value_for(key, values_of(keys.ty).expect("it's a list"), scope)?;
            let place = lists::place_of(keys, key)?;
            let of = values_of(values.ty).expect("it's a list");
            let found = Expr::case_if_needed(place.clone().is_null(), lists::empty(of), lists::make(vec![lists::item(values, place)])?);
            Ok(Expr::case_if_needed(is_null, Expr::null(found.ty), found))
        }),
        ("map_contains", [_, key]) => map(scope).and_then(|map| lists::contains(taken_apart(map).0, key, scope)),
        ("map_contains_value", [_, value]) => map(scope).and_then(|map| lists::contains(taken_apart(map).1, value, scope)),
        ("map_contains_entry", [_, key, value]) => map(scope).and_then(|map| {
            let is_null = map.clone().is_null();
            let found = at(map, key, scope)?;
            let value = lists::value_for(value, found.ty, scope)?;
            let is_there = types::compare(Comparison::Eq, found, value).map(certain)?;
            Ok(Expr::case_if_needed(is_null, Expr::null(Type::Boolean), is_there))
        }),
        ("map_concat", [_, others @ ..]) => map(scope).and_then(|first| others.iter().try_fold(first, |all, other| with_others(all, argument(expr, other, scope)?))),
        _ => return None,
    })
}

/// All entries of both. If a key is in both, the value of the second one counts. Null is like a map without any.
fn with_others(first: Expr, second: Expr) -> Result<Expr> {
    let mut both = types::alternatives(vec![Some(first), Some(second)])?.into_iter();
    let (first, second) = (both.next().expect("there are two"), both.next().expect("there are two"));
    let (first_is_null, second_is_null) = (first.clone().is_null(), second.clone().is_null());
    let merged = {
        let ((first_keys, _), (keys, values)) = (taken_apart(first.clone()), taken_apart(second.clone()));
        let (key, value) = parts_of(first.ty).expect("it's a map");
        let replaced = lists::each_value(entries(first.clone())?, value, &|entry| {
            let place = lists::place_of(keys.clone(), structs::nth(entry.clone(), 0))?;
            Ok(Expr::case_if_needed(place.clone().is_null(), structs::nth(entry, 1), lists::item(values.clone(), place)))
        })?;
        let more = lists::filtered(entries(second.clone())?, &|entry| Ok(lists::place_of(first_keys.clone(), structs::nth(entry, 0))?.is_null()))?;
        let part = |field: usize, of: Type| lists::each_value(more.clone(), of, &|entry| Ok(structs::nth(entry, field)));
        put_together(lists::both(first_keys, part(0, key)?)?, lists::both(replaced, part(1, value)?)?)
    };
    Ok(Expr::case_if_needed(first_is_null, second, Expr::case_if_needed(second_is_null, first, merged)))
}

// ---- As something else ----

/// Something that's written for each entry, with a separator in between.
fn written(map: Expr, separator: &[u8], entry: &dyn Fn(Expr, Expr) -> Result<Expr>) -> Result<Expr> {
    let is_null = map.clone().is_null();
    let texts = lists::each_value(entries(map)?, Type::Text, &|of| entry(structs::nth(of.clone(), 0), structs::nth(of, 1)))?;
    let all = lists::joined(texts, Joined { separator: ConstantText::new(separator), null: None, in_brackets: false });
    let text = types::concat(vec![Expr::text(b"{"), all, Expr::text(b"}")])?;
    Ok(Expr::case_if_needed(is_null, Expr::null(Type::Text), text))
}

/// As it's printed in DuckDB: `{a=1, 'b c'='x, y'}`.
pub fn as_text(map: Expr) -> Result<Expr> {
    written(map, b", ", &|key, value| types::concat(vec![structs::part_as_text(key)?, Expr::text(b"="), structs::part_as_text(value)?]))
}

/// An object. Keys of all types are texts there.
pub fn to_json(map: Expr) -> Result<Expr> {
    let entry = |key: Expr, value: Expr| types::concat(vec![Expr::of_text(TextFunction::JsonString, types::cast(key, Type::Text)?), Expr::text(b":"), making_json::part(value)?]);
    Ok(written(map, b",", &entry)?.as_text(Type::Json))
}

/// The fields of an object in JSON.
pub fn of_json(json: Expr, (key, value): (Type, Type), or_null: bool) -> Result<Expr> {
    let part = |path: &[Step], form: Form, to: Type| {
        let values = lists::parts_of_json(json.clone(), Shape::Object, JsonFunction { path: path.into(), form }, or_null);
        lists::each_value(values, to, &|value| if or_null { types::try_cast(value, to) } else { types::cast(value, to) })
    };
    let keys = part(&[], Form::Keys(Shape::Object), key)?;
    checked(keys, part(&[Step::Values(Shape::Object)], if value == Type::Text { Form::Text } else { Form::Json }, value)?, or_null)
}

/// A struct, whose names become keys.
pub fn of_struct(value: Expr, (key, of): (Type, Type), or_null: bool) -> Result<Expr> {
    let cast = |value: Expr, to: Type| if or_null { types::try_cast(value, to) } else { types::cast(value, to) };
    let (is_there, fields) = structs::all_fields(value)?;
    let (names, values): (Vec<String>, Vec<Expr>) = fields.into_iter().unzip();
    let keys = lists::make(names.iter().map(|name| cast(Expr::text(name.as_bytes()), key)).collect::<Result<_>>()?)?;
    let map = checked(keys, lists::make(values.into_iter().map(|value| cast(value, of)).collect::<Result<_>>()?)?, or_null)?;
    Ok(Expr::case_if_needed(is_there.is_null(), Expr::null(map.ty), map))
}

/// A map with other types.
pub fn cast(map: Expr, (key, value): (Type, Type), or_null: bool) -> Result<Expr> {
    let (keys, values) = taken_apart(map);
    let has_same_keys = values_of(keys.ty) == Some(key);
    let (keys, values) = (lists::cast(keys, key, or_null)?, lists::cast(values, value, or_null)?);
    // Otherwise, two of them could be the same now.
    if has_same_keys { Ok(put_together(keys, values)) } else { checked(keys, values, or_null) }
}

/// The entries as a value whose order is known.
pub fn in_order(map: Expr) -> Result<Expr> {
    lists::order_key(entries(map)?)
}
