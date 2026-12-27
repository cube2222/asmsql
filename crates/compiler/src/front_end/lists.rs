//! Lists in SQL: `ARRAY[1, 2]`, `a[1]`, `a[2:3]`, `x = ANY(a)`, their order, and functions.

use super::{expression::{Scope, expression, literal_of, string}, types, unsupported};
use crate::{
    Comparison, Expr, ExprKind, ListFunction, Result, RowFunction, TextFunction, Type,
    lists::{Item, List, ListKind, ListRow, MOST_MADE, same_float},
};
use sqlparser::ast::{self, Subscript};

pub use crate::lists::values_of;

fn of_list(kind: ListKind, list: Expr) -> Expr {
    let of = values_of(list.ty).expect("it's a list");
    Expr::of_text(TextFunction::List(ListFunction { of, kind }), list)
}

fn of_row(kind: ListRow, of: Type, values: Vec<Expr>) -> Expr {
    Expr::of_row(RowFunction::List { of, kind }, values)
}

fn long(number: i64) -> Expr {
    Expr::constant(number, Type::Int64)
}

/// A list has only one kind of zero and of NaN, so what's compared with its values needs the same one.
fn as_item(value: Expr) -> Expr {
    let ty = value.ty;
    match value.kind {
        _ if !ty.is_float() => value,
        ExprKind::Null => value,
        ExprKind::Constant(number) => Expr::constant(same_float(number, ty), ty),
        _ => value.float_order().from_float_order(ty),
    }
}

// ---- Making them ----

/// `ARRAY[...]`, or `[...]` as in DuckDB. All of the values already have the same type.
pub fn make(values: Vec<Expr>) -> Result<Expr> {
    let Some(first) = values.first() else { return Ok(Expr::list(Type::Int32, &[])) };
    let (of, count) = (first.ty, values.len());
    let list = of_row(ListRow::Make(count), of, values.into_iter().map(as_item).collect());
    let is_constant = matches!(list.kind, ExprKind::Text(_));
    if count > MOST_MADE && !is_constant { unsupported(format!("`ARRAY[...]` with more than {MOST_MADE} values that aren't constants")) } else { Ok(list) }
}

/// Whether it's a constant list without any values apart from nulls, so that nothing says what their type is.
pub fn fits_any(value: &Expr) -> bool {
    match (&value.kind, value.ty) {
        (ExprKind::Text(bytes), Type::List(of)) => has_no_values(*of, bytes.bytes()),
        _ => false,
    }
}

fn has_no_values(of: Type, list: &[u8]) -> bool {
    List::new(of, list).iter().flatten().all(|item| match (item, of) {
        (Item::Bytes(bytes), Type::List(of)) => has_no_values(*of, bytes),
        _ => false,
    })
}

/// A value of a constant list as a constant.
pub fn constant_of(item: Option<Item>, ty: Type) -> Expr {
    match item {
        None => Expr::null(ty),
        Some(Item::Number(number)) => Expr::constant(number, ty),
        Some(Item::Bytes(bytes)) => Expr { ty, ..Expr::text(bytes) },
    }
}

/// The same list with values of another type.
pub fn cast(list: Expr, to: Type) -> Result<Expr> {
    let (from, ty) = (list.ty, Type::list(to));
    let not_supported = || unsupported(format!("casting {from} to {ty}"));
    let Some(of) = values_of(from) else { return not_supported() };
    let values: Vec<Expr> = match list.kind {
        ExprKind::Text(bytes) => {
            let values: Vec<Expr> = List::new(of, bytes.bytes()).iter().map(|item| constant_of(item, of)).collect();
            if values.is_empty() {
                return Ok(Expr::list(to, &[]));
            }
            // What doesn't have a type yet can have any.
            values.into_iter().map(|value| if fits_any(&value) && let Some(to) = values_of(to) { cast(value, to) } else { types::cast(value, to) }).collect::<Result<_>>()?
        }
        ExprKind::OfRow { function: RowFunction::List { kind: ListRow::Make(_), .. }, values } => values.into_iter().map(|value| types::cast(value, to)).collect::<Result<_>>()?,
        _ => return not_supported(),
    };
    make(values)
}

// ---- Looking into them ----

/// A part of a list: `a[1]`, or `a[2:3]`.
pub fn part(expr: &ast::Expr, list: Expr, part: &Subscript, scope: &mut dyn Scope) -> Result<Expr> {
    let mut place = |place: &ast::Expr| {
        let place = expression(place, scope)?;
        let is_whole = types::is_null(&place) || matches!(place.ty, Type::Int32 | Type::Int64);
        if is_whole { types::cast(place, Type::Int64) } else { unsupported(format!("`{expr}`, because a place in a list has to be a whole number")) }
    };
    match part {
        Subscript::Index { index } => {
            let place = place(index)?;
            Ok(item(list, place))
        }
        Subscript::Slice { lower_bound, upper_bound, stride: None } => {
            let from = lower_bound.as_ref().map_or(Ok(long(1)), &mut place)?;
            let to = upper_bound.as_ref().map_or(Ok(long(i64::MAX)), &mut place)?;
            let of = values_of(list.ty).expect("it's a list");
            Ok(of_row(ListRow::Slice, of, vec![list, from, to]))
        }
        Subscript::Slice { .. } => unsupported(expr),
    }
}

/// The value at a place, or null.
fn item(list: Expr, place: Expr) -> Expr {
    let of = values_of(list.ty).expect("it's a list");
    let get = |kind: ListRow| of_row(kind, of, vec![list.clone(), place.clone()]);
    let (has, value) = (get(ListRow::Has), get(ListRow::Get));
    match (&has.kind, types::constant(&has)) {
        (ExprKind::Null, _) | (_, Some(0)) => Expr::null(of),
        (_, Some(_)) => value,
        _ => Expr::case(has, value, Expr::null(of)),
    }
}

/// How many values it has.
pub fn length(list: Expr) -> Expr {
    of_list(ListKind::Length, list)
}

/// `array_length(a, 1)`, where the 1 is the dimension. As in PostgreSQL, it's null for an empty list.
pub fn length_or_null(list: Expr) -> Expr {
    let length = length(list);
    null_if_zero(length)
}

fn null_if_zero(number: Expr) -> Expr {
    match types::constant(&number) {
        Some(0) => Expr::null(number.ty),
        Some(_) => number,
        None => Expr::case(Expr::compare(Comparison::Ne, number.clone(), long(0)), number, Expr::null(Type::Int64)),
    }
}

// ---- Finding values ----

/// What a list can have, as an expression that has the type of its values.
enum Wanted {
    Value(Expr),
    /// No value of this type is the same.
    Impossible,
}

/// Finds the value of the list's type that is the same as this one. `expr` is what it's from.
fn wanted(value: Expr, of: Type) -> Result<Wanted> {
    if types::is_null(&value) {
        return Ok(Wanted::Value(Expr::null(of)));
    }
    if value.ty == of || types::common(value.ty, of)? == of {
        return Ok(Wanted::Value(as_item(types::cast(value, of)?)));
    }
    // A constant can still be one, such as `1.0 = ANY(ARRAY[1, 2])`.
    if types::constant(&value).is_some() {
        let same = types::cast(value.clone(), of).ok().filter(|same| types::constant(same).is_some());
        let is_same = |same: &Expr| types::compare(Comparison::Eq, same.clone(), value.clone()).map(|is_same| types::constant(&is_same.simplified(&|_| unreachable!("there are no columns"))) == Some(1));
        return Ok(match same {
            Some(same) if is_same(&same)? => Wanted::Value(as_item(same)),
            _ => Wanted::Impossible,
        });
    }
    unsupported(format!("looking for {} in {}", value.ty, Type::list(of)))
}

/// A value next to a list. A string can stand for something else.
fn value_for(value: &ast::Expr, of: Type, scope: &mut dyn Scope) -> Result<Expr> {
    match string(value) {
        Some(text) if !of.is_text() => literal_of(text, of),
        _ => expression(value, scope),
    }
}

/// `x op ANY(list)`: whether that's true for any of its values. If it's not, but there are nulls, nobody knows.
pub fn any(value: &ast::Expr, op: Comparison, list: Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let Some(of) = values_of(list.ty) else { return unsupported(format!("`ANY` or `ALL` of {}", list.ty)) };
    let value = value_for(value, of, scope)?;
    if !matches!(op, Comparison::Eq | Comparison::Ne) && values_of(of).is_some() {
        return unsupported(format!("`ANY` or `ALL` of {} with anything but `=` and `<>`", list.ty));
    }
    let no = || Expr::constant(0, Type::Boolean);
    let nobody_knows = {
        let has_nulls = of_list(ListKind::HasNulls, list.clone());
        match types::constant(&has_nulls) {
            Some(0) => no(),
            Some(_) => Expr::null(Type::Boolean),
            None => Expr::case(has_nulls, Expr::null(Type::Boolean), no()),
        }
    };
    let value = match wanted(value, of)? {
        Wanted::Value(value) => value,
        Wanted::Impossible if op == Comparison::Eq => return Ok(nobody_knows),
        Wanted::Impossible => return unsupported(format!("comparing a constant that isn't {of} with {}", list.ty)),
    };
    let found = of_row(ListRow::Any(op), of, vec![list.clone(), value.clone()]);
    Ok(unless_empty(list, value, found.or(nobody_knows)))
}

/// Whether something holds for any value of a list. Without any values, it's false, even if it's about null.
fn unless_empty(list: Expr, value: Expr, holds: Expr) -> Expr {
    if matches!(value.kind, ExprKind::Constant(_) | ExprKind::Text(_)) {
        return holds;
    }
    let is_empty = Expr::compare(Comparison::Eq, length(list), long(0));
    Expr::case(value.is_null().and(is_empty), Expr::constant(0, Type::Boolean), holds)
}

/// `array_contains(list, x)`. Unlike for `ANY`, nulls in the list make no difference.
pub fn contains(list: Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let of = values_of(list.ty).expect("it's a list");
    Ok(match wanted(value_for(value, of, scope)?, of)? {
        Wanted::Value(value) => {
            let found = of_row(ListRow::Any(Comparison::Eq), of, vec![list.clone(), value.clone()]);
            unless_empty(list, value, found)
        }
        Wanted::Impossible => Expr::case(list.is_null(), Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean)),
    })
}

/// `array_position(list, x)`: the first place where a value is, or null. Here, null is the same as null.
pub fn position(list: Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let of = values_of(list.ty).expect("it's a list");
    let Wanted::Value(value) = wanted(value_for(value, of, scope)?, of)? else { return Ok(Expr::null(Type::Int64)) };
    let of_null = || null_if_zero(of_list(ListKind::FirstNull, list.clone()));
    match value.kind {
        ExprKind::Null => Ok(of_null()),
        _ => {
            let place = null_if_zero(of_row(ListRow::Position, of, vec![list.clone(), value.clone()]));
            Ok(if matches!(value.kind, ExprKind::Constant(_) | ExprKind::Text(_)) { place } else { Expr::case(value.is_null(), of_null(), place) })
        }
    }
}

// ---- `array_agg` ----

/// What's collected for a value, which can be null. The text of all of them together is something for [`of_items`].
pub fn as_collected(value: Expr) -> Expr {
    let value = as_item(value);
    of_row(ListRow::Item, value.ty, vec![value])
}

/// The list of what was collected.
pub fn of_items(items: Expr, of: Type) -> Expr {
    Expr::of_text(TextFunction::List(ListFunction { of, kind: ListKind::OfItems }), items)
}

// ---- Order ----

/// Compares two lists, whose values can have different types.
pub fn compare(op: Comparison, left: Expr, right: Expr) -> Result<Expr> {
    let mut both = types::alternatives(vec![Some(left), Some(right)])?.into_iter();
    let (left, right) = (both.next().expect("there are two"), both.next().expect("there are two"));
    Ok(match op {
        // They're the same if their bytes are.
        Comparison::Eq | Comparison::Ne => Expr::compare_texts(op, left, right),
        _ => Expr::compare_texts(op, sort_key(left, false), sort_key(right, false)),
    })
}

/// Something with the same order as a value that isn't in the order of its bytes.
pub fn in_order(value: Expr) -> Expr {
    if values_of(value.ty).is_some() { sort_key(value, false) } else { value }
}

fn sort_key(list: Expr, with_list: bool) -> Expr {
    of_list(ListKind::SortKey { with_list }, list)
}

/// The same with the list in it, so that [`of_sort_key`] can get it back.
pub fn sort_key_with_list(list: Expr) -> Expr {
    sort_key(list, true)
}

/// The list in its key.
pub fn of_sort_key(key: Expr, of: Type) -> Expr {
    Expr::of_text(TextFunction::List(ListFunction { of, kind: ListKind::OfSortKey }), key)
}

/// `greatest` or `least`.
pub fn extreme(largest: bool, left: Expr, right: Expr) -> Expr {
    let Some(of) = values_of(left.ty) else { return Expr::extreme(largest, left, right) };
    let [left, right] = [left, right].map(sort_key_with_list);
    of_sort_key(Expr::extreme(largest, left, right), of)
}
