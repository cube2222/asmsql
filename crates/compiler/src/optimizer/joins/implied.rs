//! What follows from the conditions of a query for single tables, so that fewer of their rows get to the joins.

use crate::{Comparison, Expr, ExprKind};

/// Takes what all sides of an `OR` have in common out of it. Without that, `a.x = b.x AND a.y > 5 OR a.x = b.x AND b.y > 7` would only
/// be known after the join.
pub fn without_common(condition: &Expr) -> Vec<Expr> {
    let sides: Vec<Vec<&Expr>> = condition.disjuncts().into_iter().map(|side| side.conjuncts()).collect();
    let is_common = |expr: &&&Expr| !expr.is_fallible() && sides[1..].iter().all(|side| side.contains(*expr));
    let common: Vec<&Expr> = sides[0].iter().filter(is_common).copied().collect();
    if sides.len() == 1 || common.is_empty() {
        return vec![condition.clone()];
    }
    // If nothing is left of one of them, it's true wherever the others are.
    let rest = |side: &Vec<&Expr>| side.iter().filter(|expr| !common.contains(expr)).map(|expr| (*expr).clone()).reduce(Expr::and);
    let rest = sides.iter().map(rest).collect::<Option<Vec<Expr>>>().and_then(|sides| sides.into_iter().reduce(Expr::or));
    common.into_iter().cloned().chain(rest).collect()
}

/// What has to be true for a part of the tables, if the whole condition is. `is_about` tells whether something only needs these. For
/// example, `a.x = 1 AND b.x = 2 OR a.x = 3 AND b.x = 4` means that `a.x` is 1 or 3.
pub fn for_some_tables(condition: &Expr, is_about: &dyn Fn(&Expr) -> bool) -> Option<Expr> {
    let implied = |part: &Expr| for_some_tables(part, is_about);
    match &condition.kind {
        _ if is_about(condition) => Some(condition.clone()),
        ExprKind::And(left, right) => [implied(left), implied(right)].into_iter().flatten().reduce(Expr::and),
        ExprKind::Or(left, right) => Some(implied(left)?.or(implied(right)?)),
        _ => None,
    }
}

/// The same condition about something else that always has the same value. Only if it's a range or a list, because these are fast, and
/// can rule out whole row groups.
pub fn for_the_same(condition: &Expr, value: &Expr, other: &Expr) -> Option<Expr> {
    let is_value = |expr: &Expr| number(expr) == number(value);
    let either = |left: &Expr, right: &Expr| Some((for_the_same(left, value, other)?, for_the_same(right, value, other)?));
    match &condition.kind {
        ExprKind::And(left, right) => either(left, right).map(|(left, right)| left.and(right)),
        ExprKind::Or(left, right) => either(left, right).map(|(left, right)| left.or(right)),
        ExprKind::Compare { op, left, right } if *op != Comparison::Ne && matches!(right.kind, ExprKind::Constant(_)) => {
            is_value(left).then(|| Expr::compare(*op, number(other).clone(), (**right).clone()))
        }
        ExprKind::In { value: left, list } => is_value(left).then(|| Expr::boolean(ExprKind::In { value: Box::new(number(other).clone()), list: list.clone() })),
        ExprKind::OfText { function, value: text } if function.range().is_some() => (**text == *value).then(|| Expr::of_text(function.clone(), other.clone())),
        _ => None,
    }
}

/// Whether two expressions are the same, apart from the types of their numbers.
pub fn is_same_number(a: &Expr, b: &Expr) -> bool {
    number(a) == number(b)
}

/// The same number, whatever type it has.
fn number(expr: &Expr) -> &Expr {
    if let ExprKind::Cast(value) = &expr.kind { number(value) } else { expr }
}
