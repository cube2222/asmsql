//! What follows from conditions with `OR`, so that more of it is known before the join.

use crate::Expr;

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
