//! Lists in SQL: `ARRAY[1, 2]`, `a[1]`, `a[2:3]`, `x = ANY(a)`, their order, and functions.

use super::{arrays, expression::{Scope, expression, literal_of, string}, intervals, lambda::Items, maps, structs, types, unsupported};
use crate::{
    Comparison, ConstantText, Each, Expr, ExprKind, IntervalKind, JsonFunction, ListFunction, Result, RowFunction, TextFunction, Type,
    intervals::{simple_length, simple_pack_large, unpacked},
    json_values::{Form, Shape, Step},
    lists::{Item, Joined, List, ListKind, ListOrder, ListRow, MOST_MADE, SplitItems, list_of, same_float},
};
use sqlparser::ast::{self, Subscript};

pub use crate::lists::{quoted, values_of};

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
    if first.is_composite() {
        let ty = Type::list(first.ty);
        let mut parts = vec![vec![]; first.ty.stored_types().len()];
        values.into_iter().for_each(|value| parts.iter_mut().zip(value.stored()).for_each(|(part, value)| part.push(value)));
        return Ok(Expr { ty, kind: ExprKind::Composite(parts.into_iter().map(make).collect::<Result<_>>()?) });
    }
    let (of, count) = (first.ty, values.len());
    let list = of_row(ListRow::Make(count), of, values.into_iter().map(as_item).collect());
    let is_constant = matches!(list.kind, ExprKind::Text(_));
    if count > MOST_MADE && !is_constant { unsupported(format!("`ARRAY[...]` with more than {MOST_MADE} values that aren't constants")) } else { Ok(list) }
}

/// Whether it's a constant list without any values apart from nulls, so that nothing says what their type is.
pub fn fits_any(value: &Expr) -> bool {
    match (&value.kind, value.ty) {
        (ExprKind::Text(bytes), Type::List(of)) => has_no_values(*of, bytes.bytes()),
        // Such as `map {}`.
        (ExprKind::Composite(parts), Type::Map(_)) => parts.iter().all(fits_any),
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

/// The same list with values of another type. If `or_null`, those that can't be converted become null, and otherwise, that's an error.
pub fn cast(list: Expr, to: Type, or_null: bool) -> Result<Expr> {
    each_value(list, to, &|value| match (value.ty, to) {
        // What doesn't have a type yet can have any.
        (Type::List(_), Type::List(to)) if fits_any(&value) => cast(value, *to, false),
        _ => if or_null { types::try_cast(value, to) } else { types::cast(value, to) },
    })
}

/// A list of structs is a list for [each of their columns](Type::stored_types). This makes another one by doing the same with each of these.
pub fn each_part(list: Expr, change: impl FnMut(Expr) -> Expr) -> Expr {
    Expr { ty: list.ty, kind: ExprKind::Composite(list.stored().into_iter().map(change).collect()) }
}

/// A list without any values.
pub fn empty(of: Type) -> Expr {
    Expr::each_stored(Type::list(of), &mut |ty| Expr::list(values_of(ty).expect("it's a list"), &[]))
}

/// The same list, or null if it has no values, as `array_agg` returns for no rows.
pub fn null_if_empty(list: Expr) -> Expr {
    let has_values = Expr::compare(Comparison::Gt, length(list.clone()), long(0));
    Expr::case(has_values, list.clone(), Expr::null(list.ty))
}

/// For `coalesce(value, other)`: if the value is only [null because it's empty](null_if_empty), and the other one is an empty list, the list itself is the same.
pub fn before_empty(value: Expr, other: &Expr) -> Expr {
    if values_of(value.ty).is_none_or(|of| *other != empty(of)) {
        return value;
    }
    let list = |part: Expr| if let ExprKind::Case { then, .. } = part.kind { Some(*then) } else { None };
    let Some(mut lists) = value.clone().stored().into_iter().map(list).collect::<Option<Vec<Expr>>>().map(Vec::into_iter) else { return value };
    let list = Expr::each_stored(value.ty, &mut |_| lists.next().expect("there's one for each part"));
    if null_if_empty(list.clone()) == value { list } else { value }
}

/// A list with something calculated from each value of another one, which has this type.
pub fn each_value(list: Expr, to: Type, calculate: &dyn Fn(Expr) -> Result<Expr>) -> Result<Expr> {
    if let Some(values) = known_values(&list, usize::MAX) {
        let values: Vec<Expr> = values.into_iter().map(calculate).collect::<Result<_>>()?;
        return if values.is_empty() { Ok(empty(to)) } else { make(values) };
    }
    let items = Items::of(list);
    let value = calculate(items.value())?;
    Ok(items.each(value, None))
}

/// Only the values for which something is true.
pub fn filtered(list: Expr, filter: &dyn Fn(Expr) -> Result<Expr>) -> Result<Expr> {
    let items = Items::of(list);
    let filter = filter(items.value())?;
    Ok(items.each(items.value(), Some(filter)))
}

/// Whether some of its values are null.
pub fn has_nulls(list: Expr) -> Expr {
    of_list(ListKind::HasNulls, list.stored().swap_remove(0))
}

/// A list with its values in this order. They are numbers or texts.
pub fn sorted(list: Expr, order: ListOrder) -> Expr {
    of_list(ListKind::Sorted(order), list)
}

/// Where the values are, in this order.
pub fn places_in_order(list: Expr, order: ListOrder) -> Expr {
    sorted(list, ListOrder { of_places: true, ..order })
}

/// The values of a list at these places, in that order.
pub fn at_places(list: Expr, places: Expr) -> Expr {
    let at = |list: Expr| {
        let value = item(Expr::column(Each::OTHERS, list.ty), Expr::column(Each::VALUE, Type::Int64));
        Expr::each_value(places.clone(), vec![list], Each::of(value))
    };
    if list.is_composite() { each_part(list, at) } else { at(list) }
}

/// The values of an array in JSON. Everything else that isn't null is an error, or null if `or_null`.
pub fn of_json(json: Expr, to: Type, or_null: bool) -> Result<Expr> {
    // As text, they have no quotes.
    let form = if to == Type::Text { Form::Text } else { Form::Json };
    let values = parts_of_json(json, Shape::Array, JsonFunction { path: [Step::Values(Shape::Array)].into(), form }, or_null);
    if values.ty == Type::list(to) {
        return Ok(values);
    }
    each_value(values, to, &|value| if or_null { types::try_cast(value, to) } else { types::cast(value, to) })
}

/// A list that a function makes from JSON. It's an error if that isn't null and doesn't have this shape, or null if `or_null`.
pub fn parts_of_json(json: Expr, shape: Shape, function: JsonFunction, or_null: bool) -> Expr {
    let (has_shape, ty) = (JsonFunction { path: [].into(), form: Form::Is(shape) }, function.ty());
    let has_shape = if or_null { Expr::json_or_null(has_shape, json.clone()) } else { Expr::json(has_shape, json.clone()) };
    Expr::case_if_needed(has_shape, Expr::json(function, json), Expr::null(ty))
}

// ---- As text ----

/// How it's printed, as in DuckDB: `[a, 'b, c', NULL]`.
pub fn as_text(list: Expr) -> Result<Expr> {
    let texts = each_value(list, Type::Text, &as_part)?;
    Ok(joined(texts, Joined { separator: ConstantText::new(b", "), null: Some(ConstantText::new(b"NULL")), in_brackets: true }))
}

/// How a value is printed within a list or a struct, with quotes if it could be mistaken for something else.
pub fn as_part(value: Expr) -> Result<Expr> {
    // Colons need quotes, and nothing else that isn't text has any of the other characters.
    let can_need_quotes = matches!(value.ty.without_zone(), Type::Text | Type::Timestamp | Type::TimestampNs | Type::Time | Type::TimeNs | Type::Interval(_));
    let text = types::cast(value, Type::Text)?;
    Ok(if can_need_quotes { Expr::of_text(TextFunction::Quote, text) } else { text })
}

pub fn joined(texts: Expr, joined: Joined) -> Expr {
    of_list(ListKind::Joined(joined), texts)
}

/// `array_to_string(list, separator, null)`. Without the last one, nulls are left out.
pub fn to_string(list: Expr, separator: &str, null: Option<&str>) -> Result<Expr> {
    if values_of(values_of(list.ty).expect("it's a list")).is_some() {
        return unsupported(format!("`array_to_string` of {}", list.ty));
    }
    let texts = each_value(list, Type::Text, &|value| types::cast(value, Type::Text))?;
    let constant = |text: &str| ConstantText::new(text.as_bytes());
    Ok(joined(texts, Joined { separator: constant(separator), null: null.map(constant), in_brackets: false }))
}

/// `string_to_array(text, separator, null)`. If the separator is null, every character is a value.
pub fn of_string(text: Expr, separator: Option<&[u8]>, null: Option<&[u8]>) -> Expr {
    let split = SplitItems { separator: separator.map(ConstantText::new), null: null.map(ConstantText::new) };
    of_items(Expr::of_text(TextFunction::List(ListFunction { of: Type::Text, kind: ListKind::SplitItems(split) }), text), Type::Text)
}

// ---- Putting them together ----

/// `left || right`, if one of them is a list. The other one can be a value for it.
pub fn concat(left: Expr, right: Expr) -> Result<Expr> {
    let is_value = |value: &Expr, list: &Expr| depth(value.ty) < depth(list.ty);
    match (is_value(&left, &right), is_value(&right, &left)) {
        (true, _) => both(make(vec![left])?, right),
        (_, true) => both(left, make(vec![right])?),
        _ => both(left, right),
    }
}

/// How deep the values of a type are nested.
fn depth(ty: Type) -> usize {
    match ty {
        Type::List(of) => 1 + depth(*of),
        Type::Array(_) => 1,
        _ => 0,
    }
}

/// `array_append`, or `array_prepend` if the value comes first. It can be null.
pub fn with_value(list: Expr, value: Expr, is_first: bool) -> Result<Expr> {
    let value = make(vec![value])?;
    if is_first { both(value, list) } else { both(list, value) }
}

/// The values of two lists. Null is like an empty one, unless both are.
pub fn both(left: Expr, right: Expr) -> Result<Expr> {
    let lists = types::alternatives(vec![Some(left), Some(right)])?;
    let ty = lists[0].ty;
    if values_of(ty).is_none() {
        return unsupported(format!("putting {ty} together as lists"));
    }
    let mut parts: Vec<_> = lists.into_iter().map(|list| list.stored().into_iter()).collect();
    Ok(Expr::each_stored(ty, &mut |ty| of_row(ListRow::Concat, values_of(ty).expect("it's a list"), parts.iter_mut().map(|parts| parts.next().expect("they have the same type")).collect())))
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
            let slice = |list: Expr| of_row(ListRow::Slice, values_of(list.ty).expect("it's a list"), vec![list, from.clone(), to.clone()]);
            Ok(if list.is_composite() { each_part(list, slice) } else { slice(list) })
        }
        Subscript::Slice { .. } => unsupported(expr),
    }
}

/// The first values of a list.
pub fn first(list: Expr, count: usize) -> Expr {
    let first = |list: Expr| of_list(ListKind::Slice(1, count as i64), list);
    if list.is_composite() { each_part(list, first) } else { first(list) }
}

/// The values of `ARRAY[...]`. If all that's needed is one of them, or what they are like, the list never has to be made.
fn values_made(list: &Expr) -> Option<&[Expr]> {
    if let ExprKind::OfRow { function: RowFunction::List { kind: ListRow::Make(_), .. }, values } = &list.kind { Some(values) } else { None }
}

/// The value at a place, or null.
pub fn item(list: Expr, place: Expr) -> Expr {
    let of = values_of(list.ty).expect("it's a list");
    if list.is_composite() {
        let mut parts = list.stored().into_iter();
        return Expr::each_stored(of, &mut |_| item(parts.next().expect("there's one for each part"), place.clone()));
    }
    if let (Some(values), Some(place)) = (values_made(&list), types::constant(&place)) {
        let number = if place > 0 { place - 1 } else { values.len() as i64 + place };
        let value = usize::try_from(number).ok().filter(|_| place != 0).and_then(|number| values.get(number));
        return value.cloned().unwrap_or(Expr::null(of));
    }
    let get = |kind: ListRow| of_row(kind, of, vec![list.clone(), place.clone()]);
    let (has, value) = (get(ListRow::Has), get(ListRow::Get));
    match (&has.kind, types::constant(&has)) {
        (ExprKind::Null, _) | (_, Some(0)) => Expr::null(of),
        (_, Some(_)) => value,
        _ => Expr::case(has, value, Expr::null(of)),
    }
}

/// All values, if they are known one by one and there are at most so many.
pub fn known_values(list: &Expr, most: usize) -> Option<Vec<Expr>> {
    let of = values_of(list.ty).expect("it's a list");
    match &list.kind {
        ExprKind::Composite(parts) => {
            let mut parts = parts.iter().map(|part| known_values(part, most).map(Vec::into_iter)).collect::<Option<Vec<_>>>()?;
            let count = parts[0].len();
            let value = |_| {
                let mut parts = parts.iter_mut();
                Expr::each_stored(of, &mut |_| parts.next().and_then(Iterator::next).expect("they all have as many values"))
            };
            Some((0..count).map(value).collect())
        }
        ExprKind::Text(bytes) if List::new(of, bytes.bytes()).len() <= most => Some(List::new(of, bytes.bytes()).iter().map(|item| constant_of(item, of)).collect()),
        _ => values_made(list).filter(|values| values.len() <= most).map(<[Expr]>::to_vec),
    }
}

/// How many values it has.
pub fn length(list: Expr) -> Expr {
    // All parts have as many.
    let list = list.stored().swap_remove(0);
    if let Some(values) = values_made(&list) { long(values.len() as i64) } else { of_list(ListKind::Length, list) }
}

// ---- Finding values ----

/// Places are counted from 1, and 0 says that there's none.
fn null_if_zero(number: Expr) -> Expr {
    match types::constant(&number) {
        Some(0) => Expr::null(number.ty),
        Some(_) => number,
        None => Expr::case(Expr::compare(Comparison::Ne, number.clone(), long(0)), number, Expr::null(Type::Int64)),
    }
}

/// What a list can have, as an expression that has the type of its values.
enum Wanted {
    Value(Expr),
    /// No value of this type is the same.
    Impossible,
}

/// A constant list of intervals with all of their parts, but only with [what they're compared by](intervals::key). For large ones, that's a text.
fn with_lengths(list: Expr, next_to_large: bool) -> Expr {
    let (ExprKind::Text(text), Some(of @ (intervals::PARTS | intervals::LARGE))) = (&list.kind, values_of(list.ty)) else { return list };
    if next_to_large || of == intervals::LARGE {
        let lengths: Vec<Option<Vec<u8>>> = List::new(of, text.bytes()).iter().map(|item| item.map(|item| if let Item::Bytes(bytes) = item { simple_length(&simple_pack_large(unpacked(bytes))) } else { unreachable!("they have several parts") })).collect();
        let lengths: Vec<Option<Item>> = lengths.iter().map(|length| length.as_deref().map(Item::Bytes)).collect();
        return Expr::list(Type::Text, &lengths);
    }
    let length = |item| if let Item::Bytes(bytes) = item { TextFunction::Prefix(64).apply(bytes) } else { unreachable!("they have several parts") };
    let lengths: Vec<Option<Item>> = List::new(intervals::PARTS, text.bytes()).iter().map(|item| item.map(length).map(Item::Number)).collect();
    Expr { ty: Type::list(intervals::LENGTH), ..Expr::text(&list_of(intervals::LENGTH, &lengths)) }
}

/// A value to look for in a list, with the type of the list's values. If that type can't have all of them, the list gets another one.
fn wanted(value: Expr, list: Expr) -> Result<(Wanted, Expr)> {
    let [value, list] = [value, list].map(Expr::without_small);
    if list.is_composite() || value.is_composite() {
        // Structs are the same if their texts are.
        let mut both = types::alternatives(vec![Some(make(vec![value])?), Some(list)])?.into_iter().map(|list| each_value(list, Type::Text, &structs::packed));
        let (value, list) = (both.next().expect("there are two")?, both.next().expect("there are two")?);
        return wanted(item(value, long(1)), list);
    }
    let is_about_lengths = values_of(list.ty).is_some_and(intervals::is_interval) && intervals::is_interval(value.ty);
    let list = with_lengths(list, value.ty == intervals::LARGE);
    let of = values_of(list.ty).expect("it's a list");
    if types::is_null(&value) {
        return Ok((Wanted::Value(Expr::null(of)), list));
    }
    if intervals::is_interval(of) && !intervals::has_parts(of) && intervals::is_interval(value.ty) {
        // Those of the list are only their length.
        return Ok((Wanted::Value(types::converted(intervals::key(value), of)), list));
    }
    if of == Type::Text && is_about_lengths {
        return Ok((Wanted::Value(intervals::key(intervals::as_kind(value, IntervalKind::Large)?)), list));
    }
    let common = types::common(value.ty, of)?;
    if common == of {
        return Ok((Wanted::Value(as_item(types::cast(value, of)?)), list));
    }
    // A constant can still be one, such as `1.0 = ANY(ARRAY[1, 2])`.
    if types::constant(&value).is_some() {
        let same = types::cast(value.clone(), of).ok().filter(|same| types::constant(same).is_some());
        let is_same = |same: &Expr| types::compare(Comparison::Eq, same.clone(), value.clone()).map(|is_same| types::constant(&is_same.simplified(&|_| unreachable!("there are no columns"))) == Some(1));
        return Ok(match same {
            Some(same) if is_same(&same)? => (Wanted::Value(as_item(same)), list),
            _ => (Wanted::Impossible, list),
        });
    }
    Ok((Wanted::Value(as_item(types::cast(value, common)?)), cast(list, common, false)?))
}

/// A value next to a list. A string can stand for something else.
pub fn value_for(value: &ast::Expr, of: Type, scope: &mut dyn Scope) -> Result<Expr> {
    match string(value) {
        Some(text) if !(of.is_text() || of.is_composite()) || intervals::is_interval(of) => literal_of(text, of),
        _ => expression(value, scope),
    }
}

/// With up to this many values, `x = ANY(ARRAY[a, b])` is the same as `x = a OR x = b`.
const FEW_VALUES: usize = 8;

/// `x op ANY(list)`: whether that's true for any of its values. If it's not, but there are nulls, nobody knows.
pub fn any(value: &ast::Expr, op: Comparison, list: Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let list = arrays::as_list(list);
    let Some(of) = values_of(list.ty) else { return unsupported(format!("`ANY` or `ALL` of {}", list.ty)) };
    any_of(value_for(value, of, scope)?, op, list)
}

/// The same for a value that's known already.
pub fn any_of(value: Expr, op: Comparison, list: Expr) -> Result<Expr> {
    let of = values_of(list.ty).expect("it's a list");
    if !matches!(op, Comparison::Eq | Comparison::Ne) && (values_of(of).is_some() || of.is_composite()) {
        return unsupported(format!("`ANY` or `ALL` of {} with anything but `=` and `<>`", list.ty));
    }
    let (wanted, list) = wanted(value, list)?;
    let of = values_of(list.ty).expect("it's still one");
    let no = || Expr::constant(0, Type::Boolean);
    let nobody_knows = {
        let has_nulls = of_list(ListKind::HasNulls, list.clone());
        match types::constant(&has_nulls) {
            Some(0) => no(),
            Some(_) => Expr::null(Type::Boolean),
            None => Expr::case(has_nulls, Expr::null(Type::Boolean), no()),
        }
    };
    let value = match wanted {
        Wanted::Value(value) => value,
        Wanted::Impossible if op == Comparison::Eq => return Ok(nobody_knows),
        Wanted::Impossible => return unsupported(format!("comparing a constant that isn't {of} with {}", list.ty)),
    };
    if let Some(values) = values_made(&list).filter(|values| values.len() <= FEW_VALUES) {
        let mut found = values.iter().map(|other| types::compare(op, value.clone(), other.clone()));
        let first = found.next().expect("it isn't empty, or it would be a constant")?;
        return found.try_fold(first, |all, found| Ok(all.or_if_needed(found?)));
    }
    intervals::check_key(list.ty)?;
    let found = of_row(ListRow::Any(op), of, vec![list.clone(), value.clone()]);
    Ok(unless_empty(list, value, found.or(nobody_knows)))
}

/// Whether `value op x` is true for any value of a list with the same type. If the list or the value is null, it isn't.
pub fn is_true_for_any(value: Expr, op: Comparison, list: Expr) -> Expr {
    types::first_present(vec![of_row(ListRow::Any(op), value.ty, vec![list, value]), Expr::constant(0, Type::Boolean)])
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
    let (wanted, list) = wanted(value_for(value, of, scope)?, list)?;
    intervals::check_key(list.ty)?;
    Ok(match wanted {
        Wanted::Value(value) => {
            let of = values_of(list.ty).expect("it's still one");
            let found = of_row(ListRow::Any(Comparison::Eq), of, vec![list.clone(), value.clone()]);
            unless_empty(list, value, found)
        }
        Wanted::Impossible => Expr::case(list.is_null(), Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean)),
    })
}

/// `array_position(list, x)`: the first place where a value is, or null. Here, null is the same as null.
pub fn position(list: Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let of = values_of(list.ty).expect("it's a list");
    place_of(list, value_for(value, of, scope)?)
}

/// The same for any value.
pub fn place_of(list: Expr, value: Expr) -> Result<Expr> {
    let (Wanted::Value(value), list) = wanted(value, list)? else { return Ok(Expr::null(Type::Int64)) };
    intervals::check_key(list.ty)?;
    let of = values_of(list.ty).expect("it's still one");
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
    if left.is_composite() {
        return structs::compare(op, left, right);
    }
    intervals::check_key(left.ty)?;
    Ok(match op {
        // They're the same if their bytes are.
        Comparison::Eq | Comparison::Ne => Expr::compare_texts(op, left, right),
        _ => Expr::compare_texts(op, sort_key(left, false), sort_key(right, false)),
    })
}

/// Something with the same order as a value that isn't in the order of its bytes. For an interval with several parts, that's its length.
pub fn in_order(value: Expr) -> Expr {
    if values_of(value.ty).is_some() { sort_key(value, false) } else { intervals::sortable(value) }
}

/// Whether [`in_order`] changes values of this type.
pub fn has_other_order(ty: Type) -> bool {
    intervals::has_parts(ty) || values_of(ty).is_some()
}

fn sort_key(list: Expr, with_list: bool) -> Expr {
    of_list(ListKind::SortKey { with_list }, list)
}

/// A text whose order is the one of a value of any type, where null comes last. It can be followed by others.
pub fn order_key(value: Expr) -> Result<Expr> {
    let value = value.without_small();
    match value.ty {
        Type::Struct(_) => types::concat(structs::order_columns(value)?.into_iter().map(order_key).collect::<Result<_>>()?),
        Type::List(_) if value.is_composite() => order_key(each_value(value, Type::Text, &order_key)?),
        Type::Map(_) => maps::in_order(value),
        ty => {
            intervals::check_key(ty)?;
            Ok(sort_key(make(vec![value])?, false))
        }
    }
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
pub fn extreme(largest: bool, left: Expr, right: Expr) -> Result<Expr> {
    let ty = left.ty;
    if ty != ty.without_small() {
        return extreme(largest, left.without_small(), right.without_small()).map(|value| value.with_small(ty));
    }
    if left.is_composite() {
        return structs::extreme(largest, left, right);
    }
    let Some(of) = values_of(left.ty) else { return Ok(Expr::extreme(largest, left, right)) };
    let [left, right] = [left, right].map(sort_key_with_list);
    Ok(of_sort_key(Expr::extreme(largest, left, right), of))
}
