//! Functions of whole lists, as in DuckDB: `list_sum(a)`, `list_sort(a, 'DESC')`, `list_has_any(a, b)`. Nearly all of them have two names, which start with `list_` and `array_`.
//! What looks into a list, or makes one, is in [`lists`].

use super::{
    expression::{Scope, constant_text, expression, is_null, whole_number},
    intervals,
    lists::{self, values_of},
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
        "cosine_distance" | "inner_product" => name,
        _ => name.strip_prefix("list_").or_else(|| name.strip_prefix("array_"))?,
    };
    let mut list = |number: usize| list(expr, &arguments[number], scope);
    let of_one = |function: &dyn Fn(Expr) -> Result<Expr>, list: Result<Expr>| list.and_then(function);
    Some(match (short, arguments.len()) {
        ("reverse", 1) => of_one(&|list| Ok(of_list(ListKind::Turned, list)), list(0)),
        ("distinct", 1) => of_one(&distinct, list(0)),
        ("unique", 1) => of_one(&|list| Ok(lists::length(distinct(list)?)), list(0)),
        ("sort" | "reverse_sort" | "grade_up", 1..=3) => {
            let order = order(expr, short, &arguments[1..]);
            list(0).and_then(|list| sorted(expr, list, order?))
        }
        ("flatten", 1) => of_one(&|list| flat(expr, list), list(0)),
        ("has_any" | "has_all" | "intersect", 2) => list(0).and_then(|first| common(expr, short, first, list(1)?)),
        ("resize", 2 | 3) => list(0).and_then(|list| resized(expr, list, &arguments[1], arguments.get(2), scope)),
        ("slice", 3) => list(0).and_then(|list| {
            let [from, to] = [&arguments[1], &arguments[2]].map(|place| whole_number(expr, place, scope));
            Ok(of_row(ListRow::Slice, list, vec![from?, to?]))
        }),
        ("extract" | "element", 2) => list(0).and_then(|list| Ok(lists::item(list, whole_number(expr, &arguments[1], scope)?))),
        ("pop_back" | "pop_front", 1) => of_one(&|list| {
            let [from, to] = if short == "pop_back" { [1, -2] } else { [2, i64::MAX] };
            Ok(of_list(ListKind::Slice(from, to), list))
        }, list(0)),
        ("aggregate" | "aggr", 2..) => {
            let Some(name) = constant_text(&arguments[1]) else { return Some(unsupported(format!("`{expr}`, because the name of the aggregate isn't a constant"))) };
            list(0).and_then(|list| aggregate(expr, &name.to_lowercase(), list, &arguments[2..])).and_then(|result| result.map_or_else(|| unsupported(expr), Ok))
        }
        (_, 2) if let Some((function, is_rest)) = of_vectors(short) => list(0).and_then(|first| vectors(expr, function, is_rest, [first, list(1)?])),
        (_, 1..) => return list(0).and_then(|list| aggregate(expr, short, list, &arguments[1..])).transpose(),
        _ => return None,
    })
}

/// An argument that has to be a list. A null that has no type is one as well.
pub fn list(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = expression(value, scope)?;
    match values_of(value.ty) {
        Some(_) => Ok(value),
        None if types::is_null(&value) => Ok(Expr::null(Type::list(Type::Int32))),
        None => unsupported(format!("`{expr}` with {} instead of a list", value.ty)),
    }
}

fn of_list(kind: ListKind, list: Expr) -> Expr {
    let of = values_of(list.ty).expect("it's a list");
    Expr::of_text(TextFunction::List(ListFunction { of, kind }), list)
}

fn of_row(kind: ListRow, list: Expr, others: Vec<Expr>) -> Expr {
    let of = values_of(list.ty).expect("it's a list");
    Expr::of_row(RowFunction::List { of, kind }, [vec![list], others].concat())
}

fn number(value: f64) -> Expr {
    Expr::constant(value.to_bits() as i64, Type::Float64)
}

// ---- Order ----

/// Each value once, in any order, and no nulls.
fn distinct(list: Expr) -> Result<Expr> {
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
    if of == intervals::PARTS {
        return unsupported(format!("`{expr}`, because intervals of the same length can look different"));
    }
    let kind = ListKind::Sorted(order);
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
fn flat(expr: &ast::Expr, list: Expr) -> Result<Expr> {
    if types::is_null(&list) {
        return Ok(list);
    }
    let of = values_of(list.ty).expect("it's a list");
    if values_of(of).is_none() {
        return unsupported(format!("`{expr}` of {}", list.ty));
    }
    Ok(of_list(ListKind::Flat, list))
}

fn common(expr: &ast::Expr, name: &str, first: Expr, second: Expr) -> Result<Expr> {
    let mut lists = types::alternatives(vec![Some(first), Some(second)])?.into_iter().map(distinct);
    let (Some(first), Some(second)) = (lists.next(), lists.next()) else { return unsupported(expr) };
    let (first, second) = (first?, second?);
    if name == "intersect" {
        return Ok(of_row(ListRow::Common, first, vec![second]));
    }
    let count = of_row(ListRow::CountCommon, first, vec![second.clone()]);
    Ok(if name == "has_any" { Expr::compare(Comparison::Gt, count, long(0)) } else { Expr::compare(Comparison::Eq, count, lists::length(second)) })
}

/// With this many values. Those that are missing are nulls, or another value.
fn resized(expr: &ast::Expr, list: Expr, count: &ast::Expr, fill: Option<&ast::Expr>, scope: &mut dyn Scope) -> Result<Expr> {
    let count = whole_number(expr, count, scope)?;
    let list = match fill.filter(|fill| !is_null(fill)) {
        Some(fill) => lists::with_value(list, expression(fill, scope)?, false)?,
        None => list,
    };
    Ok(of_row(ListRow::Resize { fills: fill.is_some_and(|fill| !is_null(fill)) }, list, vec![count]))
}

// ---- Aggregates ----

/// What an aggregate with this name returns for the values of a list. `None` if there's none.
fn aggregate(expr: &ast::Expr, name: &str, list: Expr, others: &[ast::Expr]) -> Result<Option<Expr>> {
    let of = values_of(list.ty).expect("it's a list");
    let is_number = types::is_number(of) || of.is_float();
    let not_possible = || unsupported(format!("`{expr}` of {}", list.ty));
    let count = || of_list(ListKind::Fold(Fold::Count), list.clone());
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
            let place = of_list(ListKind::FirstPresent, list.clone());
            lists::item(list, place)
        }
        ("median", []) => median(expr, list.clone(), count())?,
        ("mode", []) => {
            intervals::check_key(list.ty)?;
            // Only its number is known to be the same, so it doesn't matter in which order the values are.
            let sorted = of_list(ListKind::Sorted(ListOrder { is_distinct: false, ..ListOrder::DISTINCT }), list.clone());
            let place = of_list(ListKind::LongestRun, sorted.clone());
            lists::item(sorted, place)
        }
        ("string_agg" | "group_concat" | "listagg", separator) if separator.len() <= 1 => {
            let Some(separator) = separator.first().map_or(Some(",".into()), constant_text) else { return unsupported(format!("`{expr}`, because the separator isn't a constant")) };
            if_there_are(1, lists::to_string(list.clone(), &separator, None)?)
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
    let kind = ListKind::Fold(Fold::Extreme { largest });
    if values_of(of).is_none() {
        return if of == intervals::PARTS { unsupported(format!("`{expr}`, because intervals of the same length can look different")) } else { Ok(if_there_are(1, of_list(kind, list))) };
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
        "distance" => (OfVectors::SquaredDistance, false),
        "cosine_similarity" => (OfVectors::Cosine, false),
        "cosine_distance" => (OfVectors::Cosine, true),
        _ => return None,
    })
}

fn vectors(expr: &ast::Expr, function: OfVectors, is_opposite: bool, lists: [Expr; 2]) -> Result<Expr> {
    let types = [&lists[0], &lists[1]].map(|list| values_of(list.ty).expect("it's a list"));
    if types.iter().any(|of| !types::is_number(*of) && !of.is_float()) {
        return unsupported(format!("`{expr}` of {} and {}", lists[0].ty, lists[1].ty));
    }
    // Next to a `REAL`, constants don't need more digits either.
    let to = if types.contains(&Type::Float32) && !types.contains(&Type::Float64) { Type::Float32 } else { Type::Float64 };
    let [first, second] = lists.map(|list| if values_of(list.ty) == Some(to) { Ok(list) } else { lists::cast(list, to, false) });
    let (first, second) = (first?, second?);
    let [first_length, second_length] = [&first, &second].map(|list| lists::length(list.clone()));
    let has_nulls = [&first, &second].map(|list| of_list(ListKind::HasNulls, list.clone()));
    let result = of_row(ListRow::OfVectors(function), first, vec![second]);
    let float = |value: f64| types::float(value, to);
    let result = match (function, is_opposite) {
        (OfVectors::SquaredDistance, _) => Expr::of_float(FloatFunction::SquareRoot, result),
        (OfVectors::Dot, true) => Expr::float_arithmetic(Arithmetic::Subtract, float(0.0), result),
        (OfVectors::Cosine, true) => Expr::float_arithmetic(Arithmetic::Subtract, float(1.0), result),
        _ => result,
    };
    let result = if function == OfVectors::Cosine { either(Expr::compare(Comparison::Eq, first_length.clone(), long(0)), Expr::null(to), result) } else { result };
    let [first_nulls, second_nulls] = has_nulls;
    let result = unless(first_nulls.or(second_nulls), "a vector can't have nulls in it", result)?;
    unless(Expr::compare(Comparison::Ne, first_length, second_length), "both vectors need the same length", result)
}
