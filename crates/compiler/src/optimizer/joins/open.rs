//! Periods without an end, such as the price that's valid now:
//!
//! ```text
//! SELECT ... FROM trades AS t JOIN prices AS p ON p.valid_from <= t.time AND (p.valid_to IS NULL OR t.time < p.valid_to)
//! ```
//!
//! The second condition isn't an inequality, so nothing could look up matches by it. But it is one if null counts as the largest number of all.

use super::Joins;
use crate::{Arithmetic, Bounds, Comparison, Expr, ExprKind, Type};

impl Joins {
    pub(super) fn with_open_ends(mut self) -> Joins {
        let known: Vec<Bounds> = self.facts(true).columns.iter().map(|column| column.bounds).collect();
        for conditions in self.links.iter_mut().map(|link| &mut link.rest).chain([&mut self.others]) {
            for number in 0..conditions.len() {
                if let Some(inequality) = inequality(&conditions[number], &known, &|column| {
                    // A row where this is null has no match, whatever the condition says.
                    let others = conditions.iter().enumerate().filter(|(other, _)| *other != number);
                    others.map(|(_, other)| other).any(|other| other.strict_columns().contains(&column))
                }) {
                    conditions[number] = inequality;
                }
            }
        }
        self
    }
}

/// `x IS NULL OR y < x` as a single inequality. `is_ruled_out` says whether another condition rules out rows where a column is null.
fn inequality(condition: &Expr, known: &[Bounds], is_ruled_out: &dyn Fn(usize) -> bool) -> Option<Expr> {
    let ExprKind::Or(parts) = &condition.kind else { return None };
    let (value, compared) = match &parts[..] {
        [Expr { kind: ExprKind::IsNull(value), .. }, compared] | [compared, Expr { kind: ExprKind::IsNull(value), .. }] => (value, compared),
        _ => return None,
    };
    let ExprKind::Compare { op, left, right } = &compared.kind else { return None };
    let is_own = |side: &Expr| *side == (**value).clone().ordered() && side.is_strict();
    let (other, op, own) = if is_own(right) { (left, *op, right) } else if is_own(left) { (right, op.swapped(), left) } else { return None };
    let is_nullable = |column: &usize| known[*column].nullable && !is_ruled_out(*column);
    if own.ty.is_text() || !other.is_strict() || condition.is_fallible() || other.column_numbers().iter().any(is_nullable) {
        return None;
    }
    let number = |value: &Expr| if value.ty == Type::Int64 { value.clone() } else { Expr { ty: Type::Int64, kind: ExprKind::Cast(Box::new(value.clone())) } };
    let [bounds, of_other] = [own, other].map(|side| side.bounds(&|column| known[column]));
    let next = |op| Expr::arithmetic(op, number(own), Expr::constant(1, Type::Int64), Type::Int64);
    let (op, null, end) = match op {
        Comparison::Le | Comparison::Lt if op == Comparison::Le || of_other.max < i64::MAX => (op, i64::MAX, number(own)),
        Comparison::Ge | Comparison::Gt if op == Comparison::Ge || of_other.min > i64::MIN => (op, i64::MIN, number(own)),
        // Every number is at most the largest one, but not always smaller. So these compare with the number before or after it.
        Comparison::Lt if bounds.min > i64::MIN => (Comparison::Le, i64::MAX, next(Arithmetic::Subtract)),
        Comparison::Gt if bounds.max < i64::MAX => (Comparison::Ge, i64::MIN, next(Arithmetic::Add)),
        _ => return None,
    };
    Some(Expr::compare(op, number(other), Expr::case((**value).clone().is_null(), Expr::constant(null, Type::Int64), end))).filter(|inequality| !inequality.is_fallible())
}
