//! Aggregates that return one of the sorted values of a group, or something between two of them:
//!
//! ```text
//! percentile_disc(0.3) WITHIN GROUP (ORDER BY a)     the first value for which 30% of all aren't larger
//! percentile_cont(0.3) WITHIN GROUP (ORDER BY a)     what's 30% of the way from the first to the last one, if they all have the same distance
//! quantile_disc(a, 0.3), quantile_cont(a, 0.3)       the same
//! median(a)                                          quantile_cont(a, 0.5), or quantile_disc if nothing can be between two values
//! approx_quantile(a, 0.3)                            quantile_cont(a, 0.3), rounded to the type of a
//! mode(a)                                            the value that comes most often
//! ```
//!
//! With a list of fractions, the result is a list as well.

use super::{expression::{Scope, distinct_and_order, exact, expression, only_if, passes}, intervals, lists, sort_key, structs::Parts, summary, types, unsupported};
use crate::{Aggregate, Bounds, Expr, ExprKind, Fraction, OfCounts, Precision, Rank, Result, SortKey, Type};
use sqlparser::ast::{self, FunctionArg, FunctionArgExpr};

/// Which value it is.
#[derive(Clone, Copy, PartialEq)]
pub enum Which {
    /// One of them.
    Discrete,
    /// Between two of them.
    Continuous,
    /// The same, but of the same type as the values.
    Approximate,
    /// The same, but a sample of the values is enough, see [`summary`].
    Rough,
    /// Its fraction is a half.
    Median { is_approximate: bool },
    MostOften,
}

impl Which {
    /// For an aggregate with this name in lowercase.
    pub fn of(name: &str) -> Option<Which> {
        Some(match name {
            "percentile_disc" | "quantile_disc" | "quantile" => Which::Discrete,
            "percentile_cont" | "quantile_cont" => Which::Continuous,
            "approx_quantile" | "approx_percentile" | "approx_percentile_cont" => Which::Approximate,
            summary::ROUGH_QUANTILE => Which::Rough,
            "median" => Which::Median { is_approximate: false },
            "approx_median" => Which::Median { is_approximate: true },
            "mode" => Which::MostOften,
            _ => return None,
        })
    }
}

/// How to get the result from the values with some ranks.
#[derive(Clone, Copy)]
enum From {
    /// It's the only one.
    Itself,
    /// It's halfway between two of them.
    Middle,
    /// The third number says how far it is from the first to the second one.
    Between,
    /// The same with the type of the values.
    Rounded,
}

/// What the result is made of.
pub struct Quantiles {
    from: Vec<From>,
    is_list: bool,
    /// If it can also be a struct.
    parts: Parts,
}

impl Quantiles {
    /// The result, given the columns with those of its parts.
    pub fn value(&self, mut columns: impl Iterator<Item = Expr>) -> Expr {
        let mut first = None;
        let mut next = || {
            let column = columns.next().expect("all of its parts are there");
            first.get_or_insert_with(|| column.clone());
            column
        };
        let values = self.from.iter().map(|from| match from {
            From::Itself => next(),
            From::Middle => types::median(next(), next()),
            From::Between => types::between(next(), next(), next()),
            From::Rounded => types::between_rounded(next(), next(), next()),
        });
        let values: Vec<Expr> = values.collect();
        let mut values: Vec<Expr> = values.into_iter().map(|value| self.parts.value(&mut std::iter::once(value))).collect();
        if !self.is_list {
            return values.swap_remove(0);
        }
        // Without any values, there's no list either.
        let list = lists::make(values).expect("there aren't too many");
        let ty = list.ty;
        first.map_or(list.clone(), |first| Expr::case_if_needed(first.is_present(), list, Expr::null(ty)))
    }
}

pub fn aggregates(expr: &ast::Expr, function: &ast::Function, list: &ast::FunctionArgumentList, which: Which, scope: &mut dyn Scope) -> Result<(Vec<Aggregate>, Quantiles)> {
    // Everything else has to be known.
    let plain = ast::Function { within_group: vec![], ..function.clone() };
    let (is_distinct, []) = distinct_and_order(&ast::Expr::Function(plain.clone()), &plain, list)? else {
        return unsupported(format!("`{expr}`, because its order comes after `WITHIN GROUP`"));
    };
    let mut arguments = vec![];
    for argument in &list.args {
        let FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) = argument else { return unsupported(expr) };
        arguments.push(argument);
    }
    let (value, options) = match &function.within_group[..] {
        [] if arguments.is_empty() => return unsupported(format!("`{expr}`, because it needs a value")),
        [] => (arguments.remove(0), ast::OrderByOptions::default()),
        [ast::OrderByExpr { expr: value, options, .. }] => (value, options.clone()),
        _ => return unsupported(format!("`{expr}`, because it can only have one order")),
    };
    let value = exact(value, scope)?;
    let is_simple = !value.clone().without_small().is_composite();
    // What these return is one of the values, so it has the same type.
    let (value, parts_of_value) = if which == Which::MostOften || which == Which::Discrete && is_simple {
        let (mut value, parts) = Parts::of(value, true)?;
        (value.remove(0), parts)
    } else {
        (value.without_small(), Parts::Itself)
    };
    let is_rounded = matches!(which, Which::Approximate | Which::Rough | Which::Median { is_approximate: true });
    // Something between two values is a float, and that doesn't fail for numbers from 2^63 on. If it's approximate, it's one of the values.
    let is_unsigned = value.ty == Type::UInt64;
    let value = if is_unsigned && !is_rounded && !matches!(which, Which::Discrete | Which::MostOften) { types::converted_float(value, Type::Float64) } else { value };
    if lists::values_of(value.ty).is_some() {
        return unsupported(format!("`{expr}`, because it's of {}", value.ty));
    }
    if intervals::has_parts(value.ty) && matches!(which, Which::MostOften) {
        return unsupported(format!("`{expr}`, because intervals of the same length can look different"));
    }
    // The order of its bytes is the one of its length, so an interval is a key itself.
    let key = SortKey { expr: value.clone(), ..sort_key(value, &options)? };
    let descending = key.descending;
    let filter = function.filter.as_ref().map(|filter| passes(filter, scope)).transpose()?;
    let value = only_if(filter.as_ref(), key.expr);
    let ty = value.ty;

    let (fractions, is_list) = match (which, &arguments[..]) {
        (Which::Median { .. }, []) => (vec![Fraction::HALF], false),
        (Which::MostOften, []) if !is_distinct => {
            return Ok((vec![Aggregate::OfCounts { of: value, kind: OfCounts::MostOften { largest: descending } }], Quantiles { from: vec![From::Itself], is_list: false, parts: parts_of_value }));
        }
        (Which::Discrete | Which::Continuous | Which::Approximate | Which::Rough, [of]) => match without_parentheses(of) {
            ast::Expr::Array(ast::Array { elem, .. }) => (elem.iter().map(|of| fraction(expr, of, scope)).collect::<Result<_>>()?, true),
            of => (vec![fraction(expr, of, scope)?], false),
        },
        _ => return unsupported(expr),
    };
    let has_middle = types::has_middle(ty);
    let is_discrete = which == Which::Discrete || is_unsigned && is_rounded || which == Which::Median { is_approximate: false } && !has_middle;
    if !is_discrete && !has_middle {
        return unsupported(format!("`{expr}`, because there's nothing between two values of {ty}"));
    }
    let (mut parts, mut from) = (vec![], vec![]);
    for fraction in fractions {
        let ascending = if descending { fraction.rest() } else { fraction };
        let (ranks, how) = if is_discrete {
            (vec![if descending { Rank::Last(fraction) } else { Rank::First(fraction) }], From::Itself)
        } else if fraction == Fraction::HALF && !is_rounded {
            (vec![Rank::Below(fraction), Rank::Above(fraction)], From::Middle)
        } else {
            (vec![Rank::Below(ascending), Rank::Above(ascending), Rank::Between(ascending)], if is_rounded { From::Rounded } else { From::Between })
        };
        let precision = if which == Which::Rough { Precision::Rough } else if is_rounded && !is_distinct { Precision::Approximate } else { Precision::Exact };
        let aggregate = |rank| Aggregate::Ranked { of: value.clone(), rank, precision };
        parts.extend(ranks.into_iter().map(|rank| if is_distinct { Aggregate::Distinct(Box::new(aggregate(rank))) } else { aggregate(rank) }));
        from.push(how);
    }
    if parts.is_empty() {
        return unsupported(format!("`{expr}` without any fractions"));
    }
    if from.len() > MOST_FRACTIONS {
        return unsupported(format!("`{expr}` with more than {MOST_FRACTIONS} fractions"));
    }
    Ok((parts, Quantiles { from, is_list, parts: parts_of_value }))
}

/// A list can't have more values than that, unless they are constants.
const MOST_FRACTIONS: usize = crate::lists::MOST_MADE;

fn without_parentheses(expr: &ast::Expr) -> &ast::Expr {
    if let ast::Expr::Nested(inner) = expr { without_parentheses(inner) } else { expr }
}

/// A constant from 0 to 1.
fn fraction(expr: &ast::Expr, of: &ast::Expr, scope: &mut dyn Scope) -> Result<Fraction> {
    let value = expression(of, scope)?.simplified(&|_| Bounds::UNKNOWN);
    let fraction = match (&value.kind, value.ty) {
        (ExprKind::Constant(number), Type::Float64) => Fraction::of_float(f64::from_bits(*number as u64)),
        (ExprKind::Constant(number), Type::Float32) => Fraction::of_float(f32::from_bits(*number as u32)),
        (ExprKind::Constant(number), Type::Decimal { scale, .. }) => 10u64.checked_pow(scale as u32).and_then(|of| Fraction::new(u64::try_from(*number).ok()?, of)),
        (ExprKind::Constant(number), Type::Int32 | Type::Int64) => u64::try_from(*number).ok().and_then(|number| Fraction::new(number, 1)),
        _ => return unsupported(format!("`{expr}`, because `{of}` isn't a constant number")),
    };
    fraction.map_or_else(|| unsupported(format!("`{expr}`, because `{of}` isn't between 0 and 1")), Ok)
}
