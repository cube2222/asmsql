//! Functions of numbers.

use super::{
    expression::{Scope, exact, expression, first_true, whole_number},
    types::{self, calculation, constant, either, long, unless},
};
use crate::{Arithmetic, Comparison, Error, Expr, FloatFunction, Result, RowFunction, Type, math::Trigonometric};
use sqlparser::ast;
use std::f64::consts::PI;

/// `None` if there's no function with this name here.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Option<Result<Expr>> {
    let trigonometric = Trigonometric::ALL.into_iter().find(|function| format!("{function:?}").eq_ignore_ascii_case(name));
    let mut values = |count: usize| arguments[..count].iter().map(|value| expression(value, scope)).collect::<Result<Vec<_>>>();
    let of_one = |values: Result<Vec<Expr>>, function| values.and_then(|mut values| types::of_real(function, values.remove(0)));
    let of_two = |values: Result<Vec<Expr>>, function: fn(Expr, Expr) -> Result<Expr>| {
        values.and_then(|values| {
            let [first, second] = values.try_into().expect("there are two");
            function(first, second)
        })
    };
    Some(match (name, arguments) {
        ("sign", [_]) => values(1).and_then(|mut values| types::sign(values.remove(0))),
        ("sqrt", [_]) => of_one(values(1), FloatFunction::SquareRoot),
        ("cbrt", [_]) => of_one(values(1), FloatFunction::CubeRoot),
        ("exp", [_]) => of_one(values(1), FloatFunction::Exponential),
        ("ln", [_]) => of_one(values(1), FloatFunction::Logarithm),
        ("log10" | "log", [_]) => of_one(values(1), FloatFunction::Logarithm10),
        (_, [_]) if let Some(function) = trigonometric => of_one(values(1), FloatFunction::Trigonometric(function)),
        ("log", [_, _]) => of_two(values(2), types::logarithm),
        ("log2", [_]) => of_one(values(1), FloatFunction::Logarithm2),
        ("power" | "pow", [_, _]) => of_two(values(2), types::power),
        ("atan2", [_, _]) => of_two(values(2), types::angle),
        ("degrees", [_]) => values(1).and_then(|mut values| types::times(values.remove(0), 180.0 / PI)),
        ("radians", [_]) => values(1).and_then(|mut values| types::times(values.remove(0), PI / 180.0)),
        ("pi", []) => Ok(types::float(PI, Type::Float64)),
        ("mod", [left, right]) => exact(left, scope).and_then(|left| types::arithmetic(Arithmetic::Remainder, left, exact(right, scope)?)),
        ("gcd" | "lcm", [left, right]) => {
            let numbers = whole_number(expr, left, scope).and_then(|left| Ok([left, whole_number(expr, right, scope)?]));
            numbers.and_then(if name == "gcd" { divisor } else { multiple })
        }
        ("width_bucket", [value, low, high, count]) => bucket(expr, [value, low, high], count, scope),
        ("factorial", [number]) => whole_number(expr, number, scope).and_then(factorial),
        _ => return None,
    })
}

/// `gcd`: the largest number that divides both, without a sign. 0 is divided by all.
fn divisor(numbers: [Expr; 2]) -> Result<Expr> {
    let divisor = Expr::of_row(RowFunction::Gcd, numbers.into());
    // It's only negative if it's 2^63.
    unless(Expr::compare(Comparison::Lt, divisor.clone(), long(0)), "the result of `gcd` doesn't fit in 64 bits", divisor)
}

/// `lcm`: the smallest number that both divide, without a sign. 0 if one of them is 0.
fn multiple([left, right]: [Expr; 2]) -> Result<Expr> {
    if types::is_null(&left) || types::is_null(&right) {
        return Ok(Expr::null(Type::Int64));
    }
    let is_zero = |number: &Expr| Expr::compare(Comparison::Eq, number.clone(), long(0));
    let any_is_zero = is_zero(&left).or(is_zero(&right));
    let divisor = Expr::of_row(RowFunction::Gcd, vec![left.clone(), right.clone()]);
    // Nothing is divided by 0 in the rows where that's needed.
    let part = calculation(Arithmetic::Divide, left.clone(), divisor, Type::Int64);
    let product = types::absolute(calculation(Arithmetic::Multiply, part, right.clone(), Type::Int64))?;
    // This is 0 as well, or null if one of them is.
    let zero = calculation(Arithmetic::Multiply, left, right, Type::Int64);
    Ok(either(any_is_zero, zero, product))
}

/// `width_bucket(value, low, high, count)`: which one of that many equal parts a value is in, counted from 1. Before them it's 0, and from the end on, it's one more than there are.
/// `low` can also be the larger end.
fn bucket(expr: &ast::Expr, ends: [&ast::Expr; 3], count: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let ends = ends.into_iter().map(|end| exact(end, scope).map(|end| Some(end.without_small()))).collect::<Result<_>>()?;
    let count = whole_number(expr, count, scope)?;
    let mut ends = types::alternatives(ends)?;
    let ty = ends[0].ty;
    // Without fractions, the end of a part is exact.
    let is_whole = types::digits(ty).is_some() && !ty.can_be_large();
    if !is_whole {
        ends = ends.into_iter().map(|end| types::cast(end, Type::Float64)).collect::<Result<_>>()?;
    }
    let [value, low, high] = ends.try_into().expect("there are three");
    let compare = |op, left: &Expr, right: &Expr| types::compare(op, left.clone(), right.clone());
    let from = |start: [&Expr; 2], end: [&Expr; 2]| {
        let [distance, size] = [start, end].map(|[left, right]| types::arithmetic(Arithmetic::Subtract, left.clone(), right.clone()));
        let part = if is_whole {
            // The digits after the point are the same in both.
            let [distance, size] = [distance?, size?].map(|number| types::converted(number, Type::Int64));
            calculation(Arithmetic::Floor, types::arithmetic(Arithmetic::Multiply, distance, count.clone())?, size, Type::Int64)
        } else {
            let share = types::quotient(distance?, size?)?;
            types::cast(types::whole(types::arithmetic(Arithmetic::Multiply, share, types::cast(count.clone(), Type::Float64)?)?, false)?, Type::Int64)?
        };
        types::arithmetic(Arithmetic::Add, part, long(1))
    };
    let (are_same, has_none) = (compare(Comparison::Eq, &low, &high)?, compare(Comparison::Lt, &count, &long(1))?);
    if constant(&low).is_some() && constant(&low) == constant(&high) || constant(&count).is_some_and(|count| count < 1) {
        return Err(Error::NoResult("`width_bucket` needs at least one bucket and two different bounds".into()));
    }
    let after = types::arithmetic(Arithmetic::Add, count.clone(), long(1))?;
    let up = either(compare(Comparison::Lt, &value, &low)?, long(0), either(compare(Comparison::Ge, &value, &high)?, after.clone(), from([&value, &low], [&high, &low])?));
    let down = either(compare(Comparison::Gt, &value, &low)?, long(0), either(compare(Comparison::Le, &value, &high)?, after, from([&low, &value], [&low, &high])?));
    let bucket = either(compare(Comparison::Lt, &low, &high)?, up, down);
    let is_null = [&value, &low, &high, &count].into_iter().map(|part| part.clone().is_null()).reduce(types::or).expect("there are four");
    let bucket = unless(types::or(are_same, has_none), "`width_bucket` needs at least one bucket and two different bounds", bucket)?;
    Ok(Expr::case(is_null, Expr::null(Type::Int64), bucket))
}

/// The largest ones that fit in 64 bits, and in a decimal.
const LARGEST_SMALL: i64 = 20;
const LARGEST: i64 = 33;

fn factorial(number: Expr) -> Result<Expr> {
    let ty = Type::Decimal { digits: types::MAX_DIGITS, scale: 0 };
    if types::is_null(&number) {
        return Ok(Expr::null(ty));
    }
    // Both the first 20 factors and all others fit in 64 bits together.
    let is = |op, limit: i64| Expr::compare(op, number.clone(), long(limit));
    let product_from = |first: i64, last: i64| -> Result<Expr> {
        let mut product = 1;
        let mut cases = vec![(number.clone().is_null(), Expr::null(Type::Int64)), (is(Comparison::Lt, first), long(1))];
        for factor in first..last {
            product *= factor;
            cases.push((is(Comparison::Eq, factor), long(product)));
        }
        first_true(cases, long(product * last))
    };
    let product = calculation(Arithmetic::Multiply, product_from(1, LARGEST_SMALL)?, product_from(LARGEST_SMALL + 1, LARGEST)?, ty);
    let product = unless(is(Comparison::Gt, LARGEST), "the result of `factorial` needs more than 38 digits", product)?;
    unless(is(Comparison::Lt, 0), "a negative number has no factorial", product)
}
