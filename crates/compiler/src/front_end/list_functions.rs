//! Functions of whole lists, as in DuckDB: `list_sum(a)`, `list_sort(a, 'DESC')`, `list_has_any(a, b)`. Nearly all of them have two names, which start with `list_` and `array_`.
//! What looks into a list, or makes one, is in [`lists`].

use super::{
    arrays,
    expression::{Scope, constant_text, exact, is_null, whole_number},
    intervals, json,
    lists::{self, values_of},
    structs,
    types::{self, calculation, either, long, unless},
    unsupported,
};
use crate::{
    Arithmetic, Comparison, Expr, ExprKind, FloatFunction, ListFunction, Result, RowFunction, TextFunction, Type,
    lists::{Fold, ListKind, ListOrder, ListRow, OfVectors},
};
use sqlparser::ast;

/// `None` if there's no function with this name here.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let short = match name {
        "flatten" => name,
        "cosine_distance" | "inner_product" | "l1_distance" | "l2_distance" => name,
        _ => name.strip_prefix("list_").or_else(|| name.strip_prefix("array_"))?,
    };
    if let [left, right] = arguments && let Some(function) = of_vectors(short) {
        return Some(how_far(expr, [left, right], function, scope));
    }
    let mut list = |number: usize| list(expr, &arguments[number], scope);
    // These return some of the values, or a list of them.
    let has_values = ["reverse", "distinct", "sort", "reverse_sort", "flatten", "slice", "extract", "element", "pop_back", "pop_front", "min", "max", "first", "last", "any_value", "mode"];
    let of_one = |short: &str, list: Result<Expr>, function: &dyn Fn(Expr) -> Result<Expr>| list.and_then(|list| {
        if has_values.contains(&short) { of_same(list, function) } else { function(list.without_small()) }
    });
    Some(match (short, arguments.len()) {
        ("reverse", 1) => of_one(short, list(0), &|list| Ok(of_list(ListKind::Turned, list))),
        ("distinct", 1) => of_one(short, list(0), &distinct),
        ("unique", 1) => of_one(short, list(0), &|list| Ok(lists::length(distinct(list)?))),
        ("sort" | "reverse_sort" | "grade_up", 1..=3) => {
            let order = order(expr, short, &arguments[1..]);
            order.and_then(|order| of_one(short, list(0), &|list| sorted(expr, list, order)))
        }
        ("flatten", 1) => of_one(short, list(0), &|list| flat(expr, list)),
        ("has_any" | "has_all" | "intersect", 2) => list(0).and_then(|first| common(expr, short, first, list(1)?)),
        ("zip", 1..) => {
            let is_cut = if let ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Boolean(is_cut), .. }) = &arguments[arguments.len() - 1] { Some(*is_cut) } else { None };
            let count = arguments.len() - is_cut.is_some() as usize;
            (0..count).map(list).collect::<Result<Vec<_>>>().and_then(|lists| zipped(expr, lists, is_cut == Some(true)))
        }
        ("resize", 2 | 3) => list(0).and_then(|list| resized(expr, list, &arguments[1], arguments.get(2), scope)),
        ("slice", 3) => list(0).and_then(|list| {
            let [from, to] = [&arguments[1], &arguments[2]].map(|place| whole_number(expr, place, scope));
            Ok(of_row(ListRow::Slice, list, vec![from?, to?]))
        }),
        ("extract" | "element", 2) => list(0).and_then(|list| Ok(lists::item(list, whole_number(expr, &arguments[1], scope)?))),
        ("pop_back" | "pop_front", 1) => of_one(short, list(0), &|list| {
            let [from, to] = if short == "pop_back" { [1, -2] } else { [2, i64::MAX] };
            Ok(of_list(ListKind::Slice(from, to), list))
        }),
        ("aggregate" | "aggr", 2..) => {
            let Some(name) = constant_text(&arguments[1]) else { return Some(unsupported(format!("`{expr}`, because the name of the aggregate isn't a constant"))) };
            let name = name.to_lowercase();
            of_one(&name, list(0), &|list| aggregate(expr, &name, list, &arguments[2..])?.map_or_else(|| unsupported(expr), Ok))
        }
        (_, 1..) => {
            let mut is_known = true;
            let result = list(0).and_then(|list| {
                let mut of = |list: Expr| {
                    let result = aggregate(expr, short, list, &arguments[1..])?;
                    is_known = result.is_some();
                    Ok(result.unwrap_or(Expr::null(Type::Boolean)))
                };
                if has_values.contains(&short) { of_same(list, of) } else { of(list.without_small()) }
            });
            return is_known.then_some(result);
        }
        _ => return None,
    })
}

/// An argument that has to be a list. A null that has no type is one as well. Of an array, it's only the list, because others can have any length.
pub fn list(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    as_list(expr, exact(value, scope)?)
}

fn as_list(expr: &ast::Expr, value: Expr) -> Result<Expr> {
    let value = arrays::as_list(value);
    match values_of(value.ty) {
        Some(_) => Ok(value),
        None if types::is_null(&value) => Ok(Expr::null(Type::list(Type::Int32))),
        None => unsupported(format!("`{expr}` with {} instead of a list", value.ty)),
    }
}

/// Does something with a list that returns some of its values, which still have the same type then.
fn of_same(list: Expr, function: impl FnOnce(Expr) -> Result<Expr>) -> Result<Expr> {
    let types = [Some(list.ty), values_of(list.ty)];
    let result = function(list.without_small())?;
    let same = types.into_iter().flatten().find(|ty| ty.without_small() == result.ty);
    Ok(match same {
        Some(ty) => result.with_small(ty),
        None => result,
    })
}

/// For a list of structs, that's only possible if it does the same with each part.
fn of_list(kind: ListKind, list: Expr) -> Expr {
    if list.is_composite() {
        return of_parts(list, &|list| of_list(kind.clone(), list));
    }
    let of = values_of(list.ty).expect("it's a list");
    Expr::of_text(TextFunction::List(ListFunction { of, kind }), list)
}

fn of_row(kind: ListRow, list: Expr, others: Vec<Expr>) -> Expr {
    if list.is_composite() {
        return of_parts(list, &|list| of_row(kind, list, others.clone()));
    }
    let of = values_of(list.ty).expect("it's a list");
    Expr::of_row(RowFunction::List { of, kind }, [vec![list], others].concat())
}

/// `flatten` returns something else than another list of the same values.
fn of_parts(list: Expr, change: &dyn Fn(Expr) -> Expr) -> Expr {
    let of = values_of(list.ty).expect("it's a list");
    let parts: Vec<Expr> = list.clone().stored().into_iter().map(change).collect();
    let is_same = parts[0].ty == list.ty.stored_types()[0];
    let mut parts = parts.into_iter();
    Expr::each_stored(if is_same { list.ty } else { of }, &mut |_| parts.next().expect("there's one for each part"))
}

/// Does something with a list where it only matters which values are the same. Structs are [texts](structs::packed) for that. If the result has some of the values, they are
/// structs again afterwards.
fn by_equality(list: Expr, function: &dyn Fn(Expr) -> Result<Expr>) -> Result<Expr> {
    if !list.is_composite() {
        return function(list);
    }
    let of = values_of(list.ty).expect("it's a list");
    let result = function(packed(list)?)?;
    match result.ty {
        Type::Text => Ok(structs::unpacked(result, of)),
        ty if values_of(ty) == Some(Type::Text) => lists::each_value(result, of, &|packed| Ok(structs::unpacked(packed, of))),
        _ => Ok(result),
    }
}

fn packed(list: Expr) -> Result<Expr> {
    lists::each_value(list, Type::Text, &structs::packed)
}

fn number(value: f64) -> Expr {
    Expr::constant(value.to_bits() as i64, Type::Float64)
}

// ---- Order ----

/// Each value once, in any order, and no nulls.
pub fn distinct(list: Expr) -> Result<Expr> {
    if list.is_composite() {
        return by_equality(list, &distinct);
    }
    intervals::check_key(list.ty)?;
    Ok(of_list(ListKind::Sorted(ListOrder::DISTINCT), list))
}

/// `'ASC'` or `'DESC'`, and `'NULLS FIRST'` or `'NULLS LAST'`, which is the default for both.
fn order(expr: &ast::Expr, name: &str, options: &[ast::Expr]) -> Result<ListOrder> {
    let mut order = ListOrder { descending: name == "reverse_sort", nulls_first: false, is_distinct: false, of_places: name == "grade_up" };
    for (number, option) in options.iter().enumerate() {
        match (constant_text(option).map(|option| option.to_uppercase()).as_deref(), number) {
            (Some(direction @ ("ASC" | "DESC")), 0) if name != "reverse_sort" => order.descending = direction == "DESC",
            (Some(nulls @ ("NULLS FIRST" | "NULLS LAST")), _) => order.nulls_first = nulls == "NULLS FIRST",
            _ => return unsupported(format!("`{expr}`, because `{option}` isn't an order")),
        }
    }
    Ok(order)
}

fn sorted(expr: &ast::Expr, list: Expr, order: ListOrder) -> Result<Expr> {
    let of = values_of(list.ty).expect("it's a list");
    if intervals::has_parts(of) {
        return unsupported(format!("`{expr}`, because intervals of the same length can look different"));
    }
    let kind = ListKind::Sorted(order);
    if list.is_composite() {
        let keys = lists::each_value(list.clone(), Type::Text, &|value| {
            let is_missing = value.clone().is_null();
            Ok(either(is_missing, Expr::null(Type::Text), lists::order_key(value)?))
        })?;
        let places = of_list(ListKind::Sorted(ListOrder { of_places: true, ..order }), keys);
        return Ok(if order.of_places { places } else { lists::at_places(list, places) });
    }
    if values_of(of).is_none() {
        return Ok(of_list(kind, list));
    }
    // Their bytes aren't in the order of the lists.
    intervals::check_key(of)?;
    let keys = lists::each_value(list, Type::Text, &|list| Ok(lists::sort_key_with_list(list)))?;
    let keys = of_list(kind, keys);
    if order.of_places { Ok(keys) } else { lists::each_value(keys, of, &|key| Ok(of_sort_key(key, of))) }
}

fn of_sort_key(key: Expr, of: Type) -> Expr {
    lists::of_sort_key(key, values_of(of).expect("it's a list"))
}

// ---- Several lists ----

/// The values of all lists in a list, one after the other. Those that are null are left out.
pub fn flat(expr: &ast::Expr, list: Expr) -> Result<Expr> {
    if types::is_null(&list) {
        return Ok(list);
    }
    let of = values_of(list.ty).expect("it's a list");
    if values_of(of).is_none() {
        return unsupported(format!("`{expr}` of {}", list.ty));
    }
    Ok(of_list(ListKind::Flat, list))
}

/// `a && b`: whether two lists have a value in common.
pub fn overlap(expr: &ast::Expr, left: &ast::Expr, right: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let [left, right] = [exact(left, scope)?, exact(right, scope)?].map(arrays::as_list);
    if let Some(other) = [&left, &right].into_iter().find(|side| !types::is_null(side) && values_of(side.ty).is_none()) {
        return unsupported(format!("`{expr}`, because it's about {} and not a list", other.ty));
    }
    if [&left, &right].into_iter().any(types::is_null) { Ok(Expr::null(Type::Boolean)) } else { common(expr, "has_any", left, right) }
}

/// `a @> b`: whether a list has all values of another one. As in PostgreSQL and DataFusion, it never has a null. For anything else, it's about JSON.
pub fn contains(expr: &ast::Expr, list: &ast::Expr, wanted: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let [first, second] = [exact(list, scope), exact(wanted, scope)].map(|side| side.map(arrays::as_list));
    let (Ok(first), Ok(second)) = (first, second) else { return json::contains_at_top(expr, list, wanted, scope) };
    let is_list = |side: &Expr| values_of(side.ty).is_some();
    if !(is_list(&first) && (is_list(&second) || types::is_null(&second)) || is_list(&second) && types::is_null(&first)) {
        return json::contains_at_top(expr, list, wanted, scope);
    }
    if [&first, &second].into_iter().any(types::is_null) {
        return Ok(Expr::null(Type::Boolean));
    }
    let has_nulls = of_list(ListKind::HasNulls, if second.is_composite() { packed(second.clone())? } else { second.clone().without_small() });
    let has_all = common(expr, "has_all", first.clone(), second)?;
    Ok(Expr::case(has_nulls.and(first.is_present()), Expr::constant(0, Type::Boolean), has_all))
}

fn common(expr: &ast::Expr, name: &str, first: Expr, second: Expr) -> Result<Expr> {
    let both = types::alternatives(vec![Some(first), Some(second)])?;
    let ty = both[0].ty;
    if ty != ty.without_small() {
        let mut both = both.into_iter().map(Expr::without_small);
        let (Some(first), Some(second)) = (both.next(), both.next()) else { return unsupported(expr) };
        let result = common(expr, name, first, second)?;
        return Ok(if name == "intersect" { result.with_small(ty) } else { result });
    }
    if both[0].is_composite() {
        let of = values_of(both[0].ty).expect("it's a list");
        let mut both = both.into_iter().map(packed);
        let (Some(first), Some(second)) = (both.next(), both.next()) else { return unsupported(expr) };
        let result = common(expr, name, first?, second?)?;
        return if name == "intersect" { lists::each_value(result, of, &|packed| Ok(structs::unpacked(packed, of))) } else { Ok(result) };
    }
    let mut lists = both.into_iter().map(distinct);
    let (Some(first), Some(second)) = (lists.next(), lists.next()) else { return unsupported(expr) };
    let (first, second) = (first?, second?);
    if name == "intersect" {
        return Ok(of_row(ListRow::Common, first, vec![second]));
    }
    let count = of_row(ListRow::CountCommon, first, vec![second.clone()]);
    Ok(if name == "has_any" { Expr::compare(Comparison::Gt, count, long(0)) } else { Expr::compare(Comparison::Eq, count, lists::length(second)) })
}

/// A list of rows with the values at the same place in each of these. The shorter ones are filled up with nulls, or the longer ones are cut.
fn zipped(expr: &ast::Expr, lists: Vec<Expr>, is_cut: bool) -> Result<Expr> {
    // Null counts as an empty list.
    let lists: Vec<Expr> = lists.into_iter().map(|list| {
        let empty = lists::empty(values_of(list.ty).expect("it's a list"));
        list.or_else(empty)
    }).collect();
    let Some(count) = lists.iter().map(|list| lists::length(list.clone())).reduce(|left, right| Expr::extreme(!is_cut, left, right)) else { return unsupported(expr) };
    let lists: Vec<Expr> = lists.into_iter().map(|list| of_row(ListRow::Resize { fills: false }, list, vec![count.clone()])).collect();
    let are_there = lists::each_value(lists[0].clone(), Type::Boolean, &|_| Ok(Expr::constant(1, Type::Boolean)))?;
    let of = Type::with_fields(lists.iter().map(|list| (String::new(), values_of(list.ty).expect("it's a list"))).collect());
    let mut parts = [are_there].into_iter().chain(lists.into_iter().flat_map(Expr::stored));
    Ok(Expr::each_stored(Type::list(of), &mut |_| parts.next().expect("there's one for each part")))
}

/// With this many values. Those that are missing are nulls, or another value.
fn resized(expr: &ast::Expr, list: Expr, count: &ast::Expr, fill: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let count = whole_number(expr, count, scope)?;
    let list = match fill.filter(|fill| !is_null(fill)) {
        Some(fill) => lists::with_value(list, exact(fill, scope)?, false)?,
        None => list,
    };
    Ok(of_row(ListRow::Resize { fills: fill.is_some_and(|fill| !is_null(fill)) }, list, vec![count]))
}

// ---- Aggregates ----

/// What an aggregate with this name returns for the values of a list. `None` if there's none.
pub fn aggregate(expr: &ast::Expr, name: &str, list: Expr, others: &[ast::Expr]) -> Result<Option<Expr>> {
    let of = values_of(list.ty).expect("it's a list");
    let is_number = types::is_number(of) || of.is_float();
    let not_possible = || unsupported(format!("`{expr}` of {}", list.ty));
    // Whether they are there is the first part of structs.
    let first_part = || list.clone().stored().swap_remove(0);
    let count = || of_list(ListKind::Fold(Fold::Count), first_part());
    let if_there_are = |least: i64, value: Expr| {
        let ty = value.ty;
        either(Expr::compare(Comparison::Ge, count(), long(least)), value, Expr::null(ty))
    };
    let folded = |fold: Fold| of_list(ListKind::Fold(fold), list.clone());
    // Decimals are calculated as the numbers that stand for them.
    let scaled = |value: Expr, by: i32| match of.scale() {
        0 => value,
        scale => Expr::float_arithmetic(Arithmetic::Divide, value, number(10f64.powi(scale as i32 * by))),
    };
    let value = match (name, others) {
        ("count", []) => count(),
        ("sum", []) if is_number || of == Type::Boolean => if_there_are(1, sum(list.clone())),
        ("avg" | "mean", []) if is_number => if_there_are(1, scaled(folded(Fold::Average), 1)),
        ("product", []) if is_number && of.scale() == 0 => if_there_are(1, folded(Fold::Product)),
        ("sum" | "avg" | "mean" | "product", []) => return not_possible(),
        ("min" | "max", []) => extreme(expr, list.clone(), name == "max", &if_there_are)?,
        ("bool_and" | "bool_or", []) if of == Type::Boolean => if_there_are(1, folded(Fold::Extreme { largest: name == "bool_or" })),
        ("first", []) => lists::item(list, long(1)),
        ("last", []) => lists::item(list, long(-1)),
        ("any_value", []) => {
            let place = of_list(ListKind::FirstPresent, first_part());
            lists::item(list, place)
        }
        ("median", []) => median(expr, list.clone(), count())?,
        ("mode", []) if list.is_composite() => by_equality(list, &|list| aggregate(expr, name, list, others).map(|value| value.expect("there's one for texts")))?,
        ("mode", []) => {
            intervals::check_key(list.ty)?;
            // Only its number is known to be the same, so it doesn't matter in which order the values are.
            let sorted = of_list(ListKind::Sorted(ListOrder { is_distinct: false, ..ListOrder::DISTINCT }), list.clone());
            let place = of_list(ListKind::LongestRun, sorted.clone());
            lists::item(sorted, place)
        }
        ("string_agg" | "group_concat" | "listagg", separator) if separator.len() <= 1 => {
            let Some(separator) = separator.first().map_or(Some(",".into()), constant_text) else { return unsupported(format!("`{expr}`, because the separator isn't a constant")) };
            string_agg(list.clone(), &separator)?
        }
        (_, []) if let Some((of_sample, is_root)) = spread(name) => {
            if !is_number {
                return not_possible();
            }
            let squares = scaled(folded(Fold::Squares), 2);
            let least = 1 + of_sample as i64;
            let others = calculation(Arithmetic::Subtract, count(), long(of_sample as i64), Type::Int64);
            let result = Expr::float_arithmetic(Arithmetic::Divide, squares, others.convert(Type::Float64));
            if_there_are(least, if is_root { Expr::of_float(FloatFunction::SquareRoot, result) } else { result })
        }
        _ => return Ok(None),
    };
    Ok(Some(value))
}

/// All values as a text with something in between. Null if there are none.
pub fn string_agg(list: Expr, separator: &str) -> Result<Expr> {
    let count = of_list(ListKind::Fold(Fold::Count), list.clone().stored().swap_remove(0));
    Ok(either(Expr::compare(Comparison::Ge, count, long(1)), lists::to_string(list, separator, None)?, Expr::null(Type::Text)))
}

/// Whether it's about a sample, and whether it's the root.
fn spread(name: &str) -> Option<(bool, bool)> {
    Some(match name {
        "var_samp" | "variance" => (true, false),
        "var_pop" => (false, false),
        "stddev" | "stddev_samp" => (true, true),
        "stddev_pop" => (false, true),
        _ => return None,
    })
}

/// The sum, which fails if it doesn't fit in 64 bits.
fn sum(list: Expr) -> Expr {
    let of = values_of(list.ty).expect("it's a list");
    let function = TextFunction::List(ListFunction { of, kind: ListKind::Fold(Fold::Sum) });
    let sum = Expr::of_text(function.clone(), list.clone());
    if !function.has_errors() {
        return sum;
    }
    let error = Expr::second_of_text(function, list);
    Expr { ty: sum.ty, kind: ExprKind::Parsed { value: Box::new(sum), error: Box::new(error) } }
}

fn extreme(expr: &ast::Expr, list: Expr, largest: bool, if_there_are: &dyn Fn(i64, Expr) -> Expr) -> Result<Expr> {
    let of = values_of(list.ty).expect("it's a list");
    if of.is_composite() {
        // Null comes last in both directions.
        let sorted = sorted(expr, list, ListOrder { descending: largest, nulls_first: false, is_distinct: false, of_places: false })?;
        return Ok(lists::item(sorted, long(1)));
    }
    let kind = ListKind::Fold(Fold::Extreme { largest });
    if values_of(of).is_none() {
        return if intervals::has_parts(of) { unsupported(format!("`{expr}`, because intervals of the same length can look different")) } else { Ok(if_there_are(1, of_list(kind, list))) };
    }
    intervals::check_key(of)?;
    let keys = lists::each_value(list, Type::Text, &|list| Ok(lists::sort_key_with_list(list)))?;
    Ok(if_there_are(1, of_sort_key(of_list(kind, keys), of)))
}

fn median(expr: &ast::Expr, list: Expr, count: Expr) -> Result<Expr> {
    let of = values_of(list.ty).expect("it's a list");
    let sorted = sorted(expr, list, ListOrder { is_distinct: false, ..ListOrder::DISTINCT })?;
    let half = |more: i64| calculation(Arithmetic::Divide, calculation(Arithmetic::Add, count.clone(), long(more), Type::Int64), long(2), Type::Int64);
    let [lower, upper] = [half(1), half(2)].map(|place| lists::item(sorted.clone(), place));
    Ok(if types::has_middle(of) { types::median(lower, upper) } else { lower })
}

// ---- Vectors ----

/// The function with this name, and whether it's what's missing to 1, or the opposite.
fn of_vectors(name: &str) -> Option<(OfVectors, bool)> {
    Some(match name {
        "dot_product" | "inner_product" => (OfVectors::Dot, false),
        "negative_dot_product" | "negative_inner_product" => (OfVectors::Dot, true),
        "distance" | "l2_distance" => (OfVectors::SquaredDistance, false),
        "l1_distance" => (OfVectors::Differences, false),
        "cosine_similarity" => (OfVectors::Cosine, false),
        "cosine_distance" => (OfVectors::Cosine, true),
        _ => return None,
    })
}

/// Whether it's a list of numbers that are written in the query, such as `[0.5, -1.2e-05]` or `'[0.5, -1.2e-05]'`, and each of them fits into a `REAL`.
fn are_small_floats(expr: &ast::Expr) -> bool {
    if let Some(text) = constant_text(expr) {
        return text.trim_matches([' ', '[', ']']).split(',').all(|number| number.trim().parse().is_ok_and(f32::is_finite));
    }
    fn is_small(expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::UnaryOp { op: ast::UnaryOperator::Minus, expr } => is_small(expr),
            ast::Expr::Value(ast::ValueWithSpan { value: ast::Value::Number(text, false), .. }) => text.parse().is_ok_and(f32::is_finite),
            _ => false,
        }
    }
    match expr {
        ast::Expr::Nested(inner) => are_small_floats(inner),
        ast::Expr::Array(ast::Array { elem, .. }) => elem.iter().all(is_small),
        _ => false,
    }
}

/// How many bytes the [numbers](ListKind::Numbers) of a list have.
pub fn bytes_of_numbers(list: Expr) -> Expr {
    Expr::of_text(TextFunction::Length, of_list(ListKind::Numbers, list))
}

/// How far two vectors are from each other, or something like that. Next to one, a text that's written in the query is a vector as well, such as `'[1, 2.5]'`.
pub fn how_far(expr: &ast::Expr, sides: [&ast::Expr; 2], (function, is_opposite): (OfVectors, bool), scope: &mut dyn Scope) -> Result<Expr> {
    let texts = sides.map(constant_text);
    let is_next_to_text = texts.iter().flatten().count() == 1;
    let mut vector = |side: usize| match &texts[side] {
        Some(text) if is_next_to_text => types::cast(Expr::text(text.as_bytes()), Type::list(Type::Float64)),
        _ => exact(sides[side], scope),
    };
    let [first, second] = [vector(0)?, vector(1)?];
    if let (Type::Array((_, length)), Type::Array((_, other))) = (first.ty, second.ty)
        && length != other
    {
        return unsupported(format!("`{expr}` of {} and {}, because both vectors need the same length", first.ty, second.ty));
    }
    vectors(expr, sides, function, is_opposite, [as_list(expr, first)?.without_small(), as_list(expr, second)?.without_small()])
}

fn vectors(expr: &ast::Expr, sides: [&ast::Expr; 2], function: OfVectors, is_opposite: bool, lists: [Expr; 2]) -> Result<Expr> {
    let types = [&lists[0], &lists[1]].map(|list| values_of(list.ty).expect("it's a list"));
    if types.iter().any(|of| !types::is_number(*of) && !of.is_float()) {
        return unsupported(format!("`{expr}` of {} and {}", lists[0].ty, lists[1].ty));
    }
    // Next to a `REAL`, constants don't need more digits either. That also goes for `1.2e-05`, which is a `DOUBLE` elsewhere.
    let needs_more = types.iter().zip(sides).any(|(of, side)| *of == Type::Float64 && !are_small_floats(side));
    let to = if types.contains(&Type::Float32) && !needs_more { Type::Float32 } else { Type::Float64 };
    let [first, second] = lists.map(|list| if values_of(list.ty) == Some(to) { Ok(list) } else { lists::cast(list, to, false) });
    let (first, second) = (first?, second?);
    // Only their numbers, because these can stay where they are in a file.
    let [first, second] = [first, second].map(|list| of_list(ListKind::Numbers, list));
    let [first_length, second_length] = [&first, &second].map(|vector| Expr::of_text(TextFunction::Length, vector.clone()));
    // Each null adds a byte to all of them.
    let has_nulls = [&first_length, &second_length].map(|length| Expr::compare(Comparison::Ne, calculation(Arithmetic::Remainder, length.clone(), long(2), Type::Int64), long(0)));
    let result = Expr::of_row(RowFunction::List { of: to, kind: ListRow::OfVectors(function) }, vec![first, second]);
    let float = |value: f64| types::float(value, to);
    let result = match (function, is_opposite) {
        (OfVectors::SquaredDistance, _) => Expr::of_float(FloatFunction::SquareRoot, result),
        (OfVectors::Dot, true) => Expr::float_arithmetic(Arithmetic::Subtract, float(0.0), result),
        (OfVectors::Cosine, true) => Expr::float_arithmetic(Arithmetic::Subtract, float(1.0), result),
        _ => result,
    };
    let result = if function == OfVectors::Cosine { either(Expr::compare(Comparison::Eq, first_length.clone(), long(0)), Expr::null(to), result) } else { result };
    let [first_nulls, second_nulls] = has_nulls;
    let nulls = first_nulls.or(second_nulls);
    let without_nulls = |result: Expr| unless(nulls.clone(), "a vector can't have nulls in it", result);
    // With a null, there's a byte more, which looks like another length. So for constants, nulls are checked first, as in DuckDB. For rows, either of the two checks can be the first one, and that's why
    // the other one is about nulls as well.
    without_nulls(result.clone())?;
    let result = unless(Expr::compare(Comparison::Ne, first_length, second_length), "both vectors need the same length, and no nulls", result)?;
    without_nulls(result)
}
