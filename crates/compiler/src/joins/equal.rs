//! Finds out which two things a condition says are the same, and brings them into a form that can be looked up: numbers with 64 bits, or
//! text, whose calculation can't fail.

use crate::{Arithmetic, Bounds, Comparison, Expr, ExprKind, TextFunction, Type};

/// All pairs of expressions that have to be the same for the condition to be true, and that also make it true. There can be several for
/// text from a `CASE`, because the condition is then about each of its values.
pub fn equal_sides(condition: &Expr) -> Vec<[Expr; 2]> {
    match &condition.kind {
        ExprKind::Compare { op: Comparison::Eq, left, right } => vec![[(**left).clone(), (**right).clone()]],
        ExprKind::OfText { function: TextFunction::Equals(text), value } => vec![[(**value).clone(), Expr::text(text)]],
        ExprKind::Case { condition, then, otherwise } => {
            let case = |then: &Expr, otherwise: &Expr| Expr::case((**condition).clone(), then.clone(), otherwise.clone());
            // Null is never the same as anything.
            let null = Expr::null(Type::Text);
            let is_null = |expr: &Expr| expr.kind == ExprKind::Null;
            let (first, second) = (equal_sides(then), equal_sides(otherwise));
            if is_null(then) {
                return second.iter().flat_map(|[a, b]| [[a.clone(), case(&null, b)], [b.clone(), case(&null, a)]]).collect();
            }
            if is_null(otherwise) {
                return first.iter().flat_map(|[a, b]| [[a.clone(), case(b, &null)], [b.clone(), case(a, &null)]]).collect();
            }
            let mut found = vec![];
            for [a, b] in &first {
                for [c, d] in &second {
                    for [[same, one], [other, two]] in [[[a, b], [c, d]], [[a, b], [d, c]], [[b, a], [c, d]], [[b, a], [d, c]]] {
                        if same == other {
                            found.push([same.clone(), case(one, two)]);
                        }
                    }
                }
            }
            found
        }
        _ => vec![],
    }
}

/// Something with the same numbers, but null where its calculation fails. Rows for which it does aren't the same as anything, so they have
/// no match, and never cause an error. `None` if we can't tell which rows these are.
pub fn without_failing(expr: &Expr) -> Option<Expr> {
    if !expr.is_fallible() {
        return Some(expr.clone());
    }
    let limits = Type::Int64.limits();
    let number = |value: i64| Expr::constant(value, Type::Int64);
    // Only where another number is within some range, or everywhere if that's all of them.
    let within = |value: &Expr, (min, max): (i128, i128), result: Expr| {
        let [min, max] = [min, max].map(|end| end.clamp(limits.min as i128, limits.max as i128) as i64);
        if value.is_fallible() || !crate::Exact::from(value.bounds(&|_| Bounds::ANY)).fits(Bounds::new(min, max)) {
            let condition = Expr::compare(Comparison::Ge, value.clone(), number(min)).and(Expr::compare(Comparison::Le, value.clone(), number(max)));
            return Expr::case(condition, result, Expr::null(Type::Int64));
        }
        result
    };
    match &expr.kind {
        // Its limits don't matter, because a number outside of them isn't the same as any other one.
        ExprKind::Cast(value) => without_failing(value),
        ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply), left, right } => {
            let (left, right) = (without_failing(left)?, without_failing(right)?);
            let result = Expr::arithmetic(*op, left.clone(), right.clone(), Type::Int64);
            if !result.is_fallible() {
                return Some(result);
            }
            let (min, max) = (limits.min as i128, limits.max as i128);
            match (&left.kind, &right.kind, op) {
                (_, &ExprKind::Constant(0), Arithmetic::Multiply) | (&ExprKind::Constant(0), _, Arithmetic::Multiply) => Some(result),
                (_, &ExprKind::Constant(by), Arithmetic::Multiply) => Some(within(&left, factors(by as i128, min, max), result)),
                (&ExprKind::Constant(by), _, Arithmetic::Multiply) => Some(within(&right, factors(by as i128, min, max), result)),
                (_, &ExprKind::Constant(by), Arithmetic::Add) => Some(within(&left, (min - by as i128, max - by as i128), result)),
                (&ExprKind::Constant(by), _, Arithmetic::Add) => Some(within(&right, (min - by as i128, max - by as i128), result)),
                (_, &ExprKind::Constant(by), _) => Some(within(&left, (min + by as i128, max + by as i128), result)),
                (&ExprKind::Constant(by), _, _) => Some(within(&right, (by as i128 - max, by as i128 - min), result)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A comparison that calculates with 64 bits instead of 32 if it can fail otherwise. It's about pairs of rows, and most of them aren't in the
/// result, so it's better if they can't fail. If that's not enough, it stays as it is.
pub fn with_more_bits(condition: &Expr) -> Expr {
    fn wide(expr: &Expr) -> Option<Expr> {
        if !expr.is_fallible() {
            return Some(expr.clone());
        }
        let expr = match &expr.kind {
            ExprKind::Cast(value) => Expr { ty: expr.ty, kind: ExprKind::Cast(Box::new(wide(value)?)) },
            ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply), left, right } => Expr::arithmetic(*op, wide(left)?, wide(right)?, Type::Int64),
            _ => return None,
        };
        (!expr.is_fallible()).then_some(expr)
    }
    let ExprKind::Compare { op, left, right } = &condition.kind else { return condition.clone() };
    wide(left).zip(wide(right)).map_or_else(|| condition.clone(), |(left, right)| Expr::compare(*op, left, right))
}

/// The smallest and largest number whose product with another one is between these two.
fn factors(by: i128, min: i128, max: i128) -> (i128, i128) {
    if by > 0 { (-(-min).div_euclid(by), max.div_euclid(by)) } else { (-(max.div_euclid(-by)), (-min).div_euclid(-by)) }
}

/// If a condition says that two things are the same, or both null: conditions that say it without any null.
pub fn null_safe(condition: &Expr, is_nullable: &dyn Fn(usize) -> bool) -> Option<Vec<Expr>> {
    let ExprKind::Or(first, second) = &condition.kind else { return None };
    let sides = |equality: &Expr, nulls: &Expr| {
        let ExprKind::And(a, b) = &nulls.kind else { return None };
        let (ExprKind::IsNull(a), ExprKind::IsNull(b)) = (&a.kind, &b.kind) else { return None };
        let are = |a: &Expr, b: &Expr, [left, right]: &[Expr; 2]| value_of(a) == value_of(left) && value_of(b) == value_of(right);
        equal_sides(equality).into_iter().find(|sides| are(a, b, sides) || are(b, a, sides))
    };
    let sides = sides(first, second).or_else(|| sides(second, first))?;
    let known = |column: usize| Bounds { nullable: is_nullable(column), ..Bounds::ANY };
    if !sides.iter().any(|side| side.bounds(&known).nullable) {
        return Some(vec![if first.kind == ExprKind::Null { (**second).clone() } else { equality(sides) }]);
    }
    let same = |change: &dyn Fn(Expr) -> Expr| equality(sides.clone().map(change));
    let ty = sides[0].ty;
    let empty = if ty.is_text() { Expr::text(b"").as_text(ty) } else { Expr::constant(0, ty) };
    Some(vec![same(&Expr::is_null), same(&|side| Expr::case(side.clone().is_present(), side, empty.clone()))])
}

/// Also for text from a `CASE`, which is only possible as a key.
fn equality([left, right]: [Expr; 2]) -> Expr {
    Expr::compare(Comparison::Eq, left, right)
}

/// What it's calculated from, if that's null at the same time.
fn value_of(expr: &Expr) -> &Expr {
    match &expr.kind {
        ExprKind::Cast(value) | ExprKind::FloatOrder(value) | ExprKind::Convert(value) => value_of(value),
        // Such as for another number of digits after the point.
        ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } if matches!(right.kind, ExprKind::Constant(_)) => value_of(left),
        _ => expr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_that_cannot_fail() {
        let long = |number: usize| Expr::column(number, Type::Int64);
        let int = |number: usize| Expr::column(number, Type::Int32);
        let calculate = |op, left: Expr, right: Expr, ty| Expr::arithmetic(op, left, right, ty);
        let of = |value: i64| Expr::constant(value, Type::Int64);
        // With more bits, this always fits.
        let sum = calculate(Arithmetic::Add, int(0), int(1), Type::Int32);
        assert_eq!(without_failing(&sum), Some(calculate(Arithmetic::Add, int(0), int(1), Type::Int64)));
        assert_eq!(without_failing(&int(0)), Some(int(0)));
        assert_eq!(without_failing(&calculate(Arithmetic::Add, long(0), long(1), Type::Int64)), None);
        // Whatever fails is outside of the range, and everything else is in there.
        for by in [1, -1, 3, -3, 1000, i64::MAX, i64::MIN, i64::MIN + 1] {
            for op in [Arithmetic::Add, Arithmetic::Subtract, Arithmetic::Multiply] {
                for (left, right) in [(long(0), of(by)), (of(by), long(0))] {
                    let is_left = left.kind == ExprKind::Column(0);
                    if !calculate(op, left.clone(), right.clone(), Type::Int64).is_fallible() {
                        continue;
                    }
                    let Some(Expr { kind: ExprKind::Case { condition, .. }, .. }) = without_failing(&calculate(op, left, right, Type::Int64)) else { panic!("{op:?} {by}") };
                    let ends: Vec<i64> = condition.conjuncts().iter().map(|end| if let ExprKind::Compare { right, .. } = &end.kind { right.bounds(&|_| Bounds::ANY).min } else { panic!() }).collect();
                    let fits = |value: i64| i64::try_from(if is_left { op.apply(value, by) } else { op.apply(by, value) }).is_ok();
                    let (min, max) = (ends[0], ends[1]);
                    assert!(min <= max && fits(min) && fits(max), "{op:?} {by} {min} {max}");
                    assert!(min == i64::MIN || !fits(min - 1), "{op:?} {by} {min}");
                    assert!(max == i64::MAX || !fits(max + 1), "{op:?} {by} {max}");
                }
            }
        }
    }

    #[test]
    fn text_from_a_case() {
        let [a, b, c] = [0, 1, 2].map(|number| Expr::column(number, Type::Text));
        let compare = |left: Expr, right: Expr| Expr::compare_texts(Comparison::Eq, left, right);
        let first = |first: &Expr, second: Expr| Expr::case(first.clone().is_present(), first.clone(), second);
        let has = |condition: &Expr, sides: [Expr; 2]| equal_sides(condition).iter().any(|[a, b]| [a, b] == [&sides[0], &sides[1]] || [b, a] == [&sides[0], &sides[1]]);
        for other in [first(&b, Expr::text(b"x")), first(&b, c.clone()), first(&b, first(&c, Expr::text(b"y"))), Expr::case(c.clone().is_null(), Expr::null(Type::Text), b.clone())] {
            assert!(has(&compare(a.clone(), other.clone()), [a.clone(), other.clone()]), "{other:?}");
        }
        // Two constants aren't there anymore.
        let (own, other) = (first(&a, Expr::text(b"z")), first(&b, c.clone()));
        assert!(has(&compare(own.clone(), other.clone()), [own, other]));
    }
}
