//! Aggregates that return something of a single row of each group:
//!
//! ```text
//! arg_max(a, b)     a in the row with the largest b, of those where neither is null
//! first(a)          a in the first row, also if it's null
//! last(a)           the same for the last one
//! any_value(a)      the first one that isn't null
//! ```
//!
//! If rows are equally good, it's the one that comes first in the table.

use super::{expression::{Scope, distinct_and_order, exact, expression, passes}, sort_keys, structs::{self, Parts}, unsupported};
use crate::{BestRow, Expr, Result, SortKey};
use sqlparser::ast::{self, FunctionArg, FunctionArgExpr};

/// Which row it is.
#[derive(Clone, Copy, PartialEq)]
pub enum Which {
    /// The one with the largest or smallest value of something else.
    Extreme { largest: bool },
    First,
    Last,
    FirstPresent,
}

impl Which {
    /// For an aggregate with this name in lowercase.
    pub fn of(name: &str) -> Option<Which> {
        Some(match name {
            "arg_max" | "argmax" | "max_by" => Which::Extreme { largest: true },
            "arg_min" | "argmin" | "min_by" => Which::Extreme { largest: false },
            "first" | "first_value" | "arbitrary" => Which::First,
            "last" | "last_value" => Which::Last,
            "any_value" => Which::FirstPresent,
            _ => return None,
        })
    }
}

/// For a struct, there's one for each of its columns, and all of these are about the same row.
pub fn value(expr: &ast::Expr, function: &ast::Function, list: &ast::FunctionArgumentList, which: Which, scope: &mut dyn Scope) -> Result<(Vec<BestRow>, Parts)> {
    // It makes no difference how often a value comes.
    let (_, keys) = distinct_and_order(expr, function, list)?;
    let arguments: Vec<&ast::Expr> = list.args.iter().filter_map(|argument| if let FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) = argument { Some(argument) } else { None }).collect();
    let (value, by) = match (which, &arguments[..]) {
        (Which::Extreme { .. }, [value, by]) if keys.is_empty() => (value, Some(by)),
        (Which::Extreme { .. }, _) => return unsupported(format!("`{expr}`, because it needs a value, and another one that says which row it's from")),
        (_, [value]) => (value, None),
        _ => return unsupported(format!("`{expr}`, because it needs a single value")),
    };
    let value = exact(value, scope)?;
    let mut conditions = vec![];
    if let Some(filter) = &function.filter {
        conditions.push(passes(filter, scope)?);
    }
    if matches!(which, Which::Extreme { .. } | Which::FirstPresent) {
        conditions.push(value.clone().is_present());
    }
    let mut order: Vec<SortKey> = vec![];
    if let (Some(by), Which::Extreme { largest }) = (by, which) {
        let by = expression(by, scope)?;
        conditions.push(by.clone().is_present());
        order.extend(structs::sort_keys(by, largest, false)?);
    }
    let is_last = which == Which::Last;
    for ast::OrderByExpr { expr: key, options, .. } in keys {
        let keys = sort_keys(expression(key, scope)?, options)?.into_iter();
        order.extend(keys.map(|key| if is_last { SortKey { descending: !key.descending, nulls_first: !key.nulls_first, ..key } } else { key }));
    }
    order.push(SortKey { expr: Expr::place(), descending: is_last, nulls_first: false });
    let when = conditions.into_iter().reduce(Expr::and);
    let (values, parts) = Parts::of(value, false)?;
    Ok((values.into_iter().map(|value| BestRow { value, order: order.clone(), when: when.clone() }).collect(), parts))
}

/// `min` and `max` of structs, which have an order, but aren't a single value.
pub fn extreme(value: Expr, is_largest: bool, filter: Option<&Expr>) -> Result<(Vec<BestRow>, Parts)> {
    let mut order = structs::sort_keys(value.clone(), is_largest, false)?;
    order.push(SortKey { expr: Expr::place(), descending: false, nulls_first: false });
    let when = filter.cloned().into_iter().chain([value.clone().is_present()]).reduce(Expr::and);
    let (values, parts) = Parts::of(value, false)?;
    Ok((values.into_iter().map(|value| BestRow { value, order: order.clone(), when: when.clone() }).collect(), parts))
}
