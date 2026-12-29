//! Aggregates about pairs of numbers. As in PostgreSQL, `y` comes first, and only rows count where neither is null:
//!
//! ```text
//! corr(y, x), covar_pop(y, x), covar_samp(y, x)                 how they change together
//! regr_slope(y, x), regr_intercept(y, x), regr_r2(y, x)         the line that's closest to all pairs
//! regr_count(y, x), regr_avgx(y, x), regr_avgy(y, x)            count, and the averages
//! regr_sxx(y, x), regr_sxy(y, x), regr_syy(y, x)                sums of products of the distances from the averages
//! ```

use super::{expression::{Scope, distinct_and_order, expression, only_if, passes}, types, unsupported};
use crate::{Aggregate, Comparison, Expr, OfPairs, Result, Type};
use sqlparser::ast::{self, FunctionArg, FunctionArgExpr};

#[derive(Clone, Copy)]
pub enum Which {
    Of(OfPairs),
    Count,
    AverageOfX,
    AverageOfY,
}

impl Which {
    /// For an aggregate with this name in lowercase.
    pub fn of(name: &str) -> Option<Which> {
        Some(match name {
            "corr" => Which::Of(OfPairs::Correlation),
            "covar_pop" => Which::Of(OfPairs::Covariance { of_sample: false }),
            "covar_samp" => Which::Of(OfPairs::Covariance { of_sample: true }),
            "regr_slope" => Which::Of(OfPairs::Slope),
            "regr_intercept" => Which::Of(OfPairs::Intercept),
            "regr_r2" => Which::Of(OfPairs::Determination),
            "regr_sxx" => Which::Of(OfPairs::Products(0)),
            "regr_sxy" => Which::Of(OfPairs::Products(1)),
            "regr_syy" => Which::Of(OfPairs::Products(2)),
            "regr_count" => Which::Count,
            "regr_avgx" => Which::AverageOfX,
            "regr_avgy" => Which::AverageOfY,
            _ => return None,
        })
    }

    /// Whether rounding can make the result a tiny bit larger than 1.
    pub fn is_correlation(self) -> bool {
        matches!(self, Which::Of(OfPairs::Correlation))
    }
}

pub fn aggregate(expr: &ast::Expr, function: &ast::Function, list: &ast::FunctionArgumentList, which: Which, scope: &mut dyn Scope) -> Result<Aggregate> {
    let ((false, []), [FunctionArg::Unnamed(FunctionArgExpr::Expr(y)), FunctionArg::Unnamed(FunctionArgExpr::Expr(x))]) = (distinct_and_order(expr, function, list)?, &list.args[..]) else {
        return unsupported(expr);
    };
    let filter = function.filter.as_ref().map(|filter| passes(filter, scope)).transpose()?;
    let mut number = |of: &ast::Expr| {
        let value = expression(of, scope)?;
        if !types::is_exact_number(value.ty) && !value.ty.is_float() && !types::is_null(&value) {
            return unsupported(format!("`{expr}`, because `{of}` is of {}", value.ty));
        }
        types::cast(value, Type::Float64)
    };
    let (y, x) = (number(y)?, number(x)?);
    let of = |value: &Expr, other: &Expr| only_if(filter.as_ref(), Expr::case_if_needed(other.clone().is_present(), value.clone(), Expr::null(Type::Float64)));
    Ok(match which {
        Which::Of(kind) => Aggregate::Pairs { of: Box::new([of(&x, &y), of(&y, &x)]), kind },
        Which::Count => Aggregate::Count(of(&x, &y)),
        Which::AverageOfX => Aggregate::Average(of(&x, &y)),
        Which::AverageOfY => Aggregate::Average(of(&y, &x)),
    })
}

/// A correlation is between -1 and 1. It can be a tiny bit outside because of rounding, but it can also be NaN.
pub fn limited(correlation: Expr) -> Expr {
    let number = |number: f64| Expr::constant(number.to_bits() as i64, Type::Float64);
    let is_beyond = |limit: f64| {
        let [from, to] = if limit > 0.0 { [limit, limit + 0.5] } else { [limit - 0.5, limit] };
        let compared = |op: Comparison, other: f64| Expr::compare(op, correlation.clone().ordered(), number(other).ordered());
        compared(Comparison::Ge, from).and(compared(Comparison::Le, to))
    };
    let not_below = Expr::case(is_beyond(-1.0), number(-1.0), correlation.clone());
    Expr::case(is_beyond(1.0), number(1.0), not_below)
}
