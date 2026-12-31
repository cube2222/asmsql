//! `try(x::DATE)`, which is null if its value can't be calculated, as in DuckDB.
//!
//! So far, that's possible for casts, `strptime` and `decode`, also as a part of a calculation or comparison, and for sums of whole numbers. Each of them becomes null instead, and so does
//! everything around it.

use super::{blobs::TRY_DECODE, expression::{Scope, exact}, unsupported, walk::{walk, walk_mut}};
use crate::{Arithmetic, Comparison, Expr, ExprKind, Result, Type};
use sqlparser::ast::{self, BinaryOperator, CastKind, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, Visitor, VisitorMut};
use std::ops::ControlFlow;

pub fn value(expr: &ast::Expr, inner: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    // Something like `coalesce(x::INTEGER, 0)` would return a value otherwise, although the cast has failed.
    if !passes_nulls_on(inner) {
        // It may be that nothing in there can fail anyway.
        let value = exact(inner, scope)?;
        return if value.is_fallible() { no_way(expr) } else { Ok(value) };
    }
    struct OrNull;
    impl VisitorMut for OrNull {
        type Break = ();

        fn post_visit_expr(&mut self, expr: &mut ast::Expr) -> ControlFlow<()> {
            match expr {
                ast::Expr::Cast { kind, .. } => *kind = CastKind::TryCast,
                ast::Expr::Function(function) if is_strptime(function) => function.name = vec![Ident::new("try_strptime")].into(),
                ast::Expr::Function(function) if is_decode(function) => function.name = vec![Ident::new(TRY_DECODE)].into(),
                _ => {}
            }
            ControlFlow::Continue(())
        }
    }
    let mut tried = inner.clone();
    _ = walk_mut(&mut tried, &mut OrNull);
    or_null(&exact(&tried, scope)?).map_or_else(|| no_way(expr), Ok)
}

/// The same, but null for sums that don't fit, and for products of numbers with 32 bits. `None` if something else can fail.
fn or_null(expr: &Expr) -> Option<Expr> {
    if !expr.is_fallible() {
        return Some(expr.clone());
    }
    if !matches!(expr.kind, ExprKind::Arithmetic { .. } | ExprKind::Compare { .. } | ExprKind::Convert(_) | ExprKind::Cast(_)) {
        return None;
    }
    let mut is_possible = true;
    let tried = expr.map_parts(|part| or_null(part).unwrap_or_else(|| {
        is_possible = false;
        part.clone()
    }));
    if !is_possible || !expr.can_fail_for_any() {
        return Some(tried).filter(|_| is_possible);
    }
    let ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply), left, right } = &tried.kind else { return None };
    let number = |number: i64| Expr::constant(number, Type::Int64);
    let calculated = |op: Arithmetic, left: Expr, right: Expr| Expr::arithmetic(op, left, right, Type::Int64);
    let fits = |value: &Expr, [min, max]: &[Expr; 2]| Expr::compare(Comparison::Ge, value.clone(), min.clone()).and(Expr::compare(Comparison::Le, value.clone(), max.clone()));
    // The value is calculated in any case, so it's moved to where it fits.
    let within = |value: Expr, [min, max]: [Expr; 2]| Expr::extreme(false, Expr::extreme(true, value, min), max);
    let [left, right] = [left, right].map(|side| (**side).clone().cast(Type::Int64));
    let (fits, value) = match (expr.ty, op) {
        (Type::Int32, _) => {
            let (result, ends) = (calculated(*op, left, right), [i32::MIN, i32::MAX].map(|end| number(end as i64)));
            (fits(&result, &ends), within(result, ends).cast(Type::Int32))
        }
        (Type::Int64, Arithmetic::Add | Arithmetic::Subtract) => {
            let [negative, positive] = [false, true].map(|largest| Expr::extreme(largest, right.clone(), number(0)));
            // Which numbers on the left still fit.
            let ends = if *op == Arithmetic::Add {
                [calculated(Arithmetic::Subtract, number(i64::MIN), negative), calculated(Arithmetic::Subtract, number(i64::MAX), positive)]
            } else {
                [calculated(Arithmetic::Add, number(i64::MIN), positive), calculated(Arithmetic::Add, number(i64::MAX), negative)]
            };
            (fits(&left, &ends), calculated(*op, within(left, ends), right))
        }
        _ => return None,
    };
    // Also null if one of the sides is.
    Some(Expr::case(fits, value, Expr::null(expr.ty)))
}

fn no_way(expr: &ast::Expr) -> Result<Expr> {
    unsupported(format!("`{expr}`, because `try` is only possible for casts, `strptime`, `decode` and sums of whole numbers"))
}

fn is_strptime(function: &ast::Function) -> bool {
    function.name.to_string().eq_ignore_ascii_case("strptime")
}

/// `decode(b)`, which fails for bytes that aren't valid UTF-8.
fn is_decode(function: &ast::Function) -> bool {
    function.name.to_string().eq_ignore_ascii_case("decode") && matches!(&function.args, FunctionArguments::List(list) if list.args.len() == 1)
}

/// Whether the whole expression is null as soon as something in it that can be tried is.
fn passes_nulls_on(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Identifier(_) | ast::Expr::CompoundIdentifier(_) | ast::Expr::Value(_) | ast::Expr::TypedString(_) => true,
        ast::Expr::Nested(inner) | ast::Expr::Cast { expr: inner, .. } | ast::Expr::UnaryOp { expr: inner, .. } | ast::Expr::Extract { expr: inner, .. } => passes_nulls_on(inner),
        ast::Expr::BinaryOp { left, op, right } => !matches!(op, BinaryOperator::And | BinaryOperator::Or) && passes_nulls_on(left) && passes_nulls_on(right),
        ast::Expr::Function(function) if is_strptime(function) || is_decode(function) => {
            let FunctionArguments::List(list) = &function.args else { return false };
            list.args.iter().all(|argument| matches!(argument, FunctionArg::Unnamed(FunctionArgExpr::Expr(argument)) if passes_nulls_on(argument)))
        }
        other => !has_tried(other),
    }
}

/// Whether there's something in it that becomes null.
fn has_tried(expr: &ast::Expr) -> bool {
    struct Find;
    impl Visitor for Find {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &ast::Expr) -> ControlFlow<()> {
            let is_tried = matches!(expr, ast::Expr::Cast { .. }) || matches!(expr, ast::Expr::Function(function) if is_strptime(function) || is_decode(function));
            if is_tried { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
        }
    }
    walk(expr, &mut Find).is_break()
}
