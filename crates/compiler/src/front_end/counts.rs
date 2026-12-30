//! Aggregates about how often each value comes:
//!
//! ```text
//! histogram(x)          each value with its count, as a map in the order of the values
//! approx_top_k(x, 3)    the three values that come most often. It's exact
//! entropy(x)            how many bits a value has on average, if common ones get fewer of them
//! ```
//!
//! All of them group by the value first, like `count(DISTINCT x)`. Nulls don't count.

use super::{
    expression::{Scope, distinct_and_order, exact, only_if, passes},
    intervals, lists, maps, structs, types, unsupported,
};
use crate::{Aggregate, Arithmetic, Comparison, Expr, FloatFunction, OfCounts, Result, Type, lists::ListOrder};
use sqlparser::ast::{self, FunctionArg, FunctionArgExpr};

#[derive(Clone, Copy, PartialEq)]
pub enum Which {
    Histogram,
    Top,
    Entropy,
}

impl Which {
    /// For an aggregate with this name in lowercase.
    pub fn of(name: &str) -> Option<Which> {
        Some(match name {
            "histogram" => Which::Histogram,
            "approx_top_k" => Which::Top,
            "entropy" => Which::Entropy,
            _ => return None,
        })
    }
}

/// Its parts, the type of the values, and how many of them are needed.
pub fn aggregates(expr: &ast::Expr, function: &ast::Function, list: &ast::FunctionArgumentList, which: Which, scope: &mut dyn Scope) -> Result<(Vec<Aggregate>, (Type, Option<usize>))> {
    let (false, []) = distinct_and_order(expr, function, list)? else { return unsupported(expr) };
    let (value, count) = match (which, &list.args[..]) {
        (Which::Top, [FunctionArg::Unnamed(FunctionArgExpr::Expr(value)), FunctionArg::Unnamed(FunctionArgExpr::Expr(count))]) => {
            let count = types::constant(&exact(count, scope)?).and_then(|count| usize::try_from(count).ok()).filter(|count| (1..1_000_000).contains(count));
            let Some(count) = count else { return unsupported(format!("`{expr}`, because the number of values has to be a constant from 1 to 999,999")) };
            (value, Some(count))
        }
        (Which::Histogram | Which::Entropy, [FunctionArg::Unnamed(FunctionArgExpr::Expr(value))]) => (value, None),
        _ => return unsupported(expr),
    };
    let value = exact(value, scope)?;
    let ty = value.ty;
    let mut value = value.without_small();
    if value.is_composite() || lists::values_of(value.ty).is_some() {
        if which != Which::Entropy {
            return unsupported(format!("`{expr}`, because it's of {ty}"));
        }
        value = structs::packed(value)?;
    }
    if intervals::has_parts(value.ty) {
        return unsupported(format!("`{expr}`, because intervals of the same length can look different"));
    }
    let filter = function.filter.as_ref().map(|filter| passes(filter, scope)).transpose()?;
    let value = only_if(filter.as_ref(), value);
    let of_counts = |of: &Expr, kind: OfCounts| Aggregate::OfCounts { of: of.clone(), kind };
    let parts = if which == Which::Entropy { vec![of_counts(&value, OfCounts::Logarithms), Aggregate::Count(value)] } else {
        let item = lists::as_collected(value);
        vec![of_counts(&item, OfCounts::Values), of_counts(&item, OfCounts::Counts)]
    };
    Ok((parts, (ty.without_small(), count)))
}

/// A map with the count of each value, or the first values if they are sorted by that. Both lists have the same order, and null is one of the values.
pub fn value(values: Expr, counts: Expr, first: Option<usize>) -> Expr {
    // Each value is only there once, so this only leaves out null.
    let places = lists::places_in_order(values.clone(), ListOrder::DISTINCT);
    let is_empty = Expr::compare(Comparison::Eq, lists::length(places.clone()), Expr::constant(0, Type::Int64));
    let (values, counts) = (lists::at_places(values, places.clone()), lists::at_places(counts, places));
    let value = match first {
        // Of several with the same count, the smaller ones still come first.
        Some(first) => lists::at_places(values, lists::first(lists::places_in_order(counts, ListOrder { descending: true, is_distinct: false, ..ListOrder::DISTINCT }), first)),
        None => maps::put_together(values, counts),
    };
    Expr::case_if_needed(is_empty, Expr::null(value.ty), value)
}

/// `sum(share * -log2(share))` for all values, where `share` is `count / rows`. So that's `log2(rows) - sum(count * log2(count)) / rows`. This way, it's exactly 0 for a single value.
pub fn entropy(logarithms: Expr, rows: Expr) -> Expr {
    let is_empty = Expr::compare(Comparison::Eq, rows.clone(), Expr::constant(0, Type::Int64));
    let rows = rows.convert(Type::Float64);
    let most = Expr::float_arithmetic(Arithmetic::Multiply, rows.clone(), Expr::of_float(FloatFunction::Logarithm2, rows.clone()));
    let entropy = Expr::float_arithmetic(Arithmetic::Divide, Expr::float_arithmetic(Arithmetic::Subtract, most, logarithms), rows);
    Expr::case(is_empty, Expr::constant(0f64.to_bits() as i64, Type::Float64), entropy)
}
