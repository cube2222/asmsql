//! Finds out which two things a condition says are the same, and brings them into a form that can be looked up: numbers with 64 bits, or
//! text. If one of them can't be calculated for a row that the query gets to, the query fails.

use crate::{Arithmetic, Bounds, Comparison, Expr, ExprKind, TextFunction, Type};

/// All pairs of expressions that have to be the same for the condition to be true, and that also make it true. There can be several for
/// text from a `CASE`, because the condition is then about each of its values. Everything in the condition that can fail is a part of them.
pub fn equal_sides(condition: &Expr) -> Vec<[Expr; 2]> {
    match &condition.kind {
        ExprKind::Compare { op: Comparison::Eq, left, right } => vec![[(**left).clone(), (**right).clone()]],
        // The side with what can't be converted also has the error.
        ExprKind::Parsed { value, error } => {
            let is_about = |side: &Expr| error.column_numbers().is_subset(&side.column_numbers());
            let failing = |side: &Expr| Expr { ty: side.ty, kind: ExprKind::Parsed { value: Box::new(side.clone()), error: error.clone() } };
            let sides = equal_sides(value).into_iter();
            sides.filter_map(|[a, b]| if is_about(&a) { Some([failing(&a), b]) } else { is_about(&b).then(|| [a, failing(&b)]) }).collect()
        }
        ExprKind::OfText { function: TextFunction::Equals(text), value } => vec![[(**value).clone(), Expr::text(text)]],
        ExprKind::Case { condition, then, otherwise } => {
            let case = |then: &Expr, otherwise: &Expr| Expr::case((**condition).clone(), then.clone(), otherwise.clone());
            // Null is never the same as anything.
            let null = Expr::null(Type::Text);
            let (first, second) = (equal_sides(then), equal_sides(otherwise));
            if is_never_true(then) {
                return second.iter().flat_map(|[a, b]| [[a.clone(), case(&null, b)], [b.clone(), case(&null, a)]]).collect();
            }
            if is_never_true(otherwise) {
                return first.iter().flat_map(|[a, b]| [[a.clone(), case(b, &null)], [b.clone(), case(a, &null)]]).collect();
            }
            // If it's always true for some rows, that's because both sides are the same constant there, such as in `coalesce(a.x, '') = coalesce(b.x, '')`.
            let with_constant = |sides: &[[Expr; 2]], is_then: bool| {
                let constants = sides.iter().flat_map(|[a, b]| [[a, b], [b, a]]).filter(|[same, _]| matches!(same.kind, ExprKind::Text(_)));
                constants.map(|[same, other]| [same.clone(), if is_then { case(same, other) } else { case(other, same) }]).collect::<Vec<_>>()
            };
            if then.kind == ExprKind::Constant(1) {
                return with_constant(&second, true);
            }
            if otherwise.kind == ExprKind::Constant(1) {
                return with_constant(&first, false);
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

/// Whether that's certain without looking at any values.
fn is_never_true(condition: &Expr) -> bool {
    match &condition.kind {
        ExprKind::Null | ExprKind::Constant(0) => true,
        ExprKind::Case { then, otherwise, .. } => is_never_true(then) && is_never_true(otherwise),
        _ => false,
    }
}

/// An expression that never fails, instead of one that can.
struct Quiet {
    /// The same numbers. They can have another type.
    value: Expr,
    /// Where the other one fails, unless that's nowhere.
    fails: Option<Expr>,
    /// Whether the value is null there.
    is_null: bool,
}

impl Quiet {
    /// `None` if we can't tell which rows it fails for. Calculations have 64 bits.
    fn new(expr: &Expr) -> Option<Quiet> {
        if !expr.is_fallible() {
            return Some(Quiet { value: expr.clone(), fails: None, is_null: true });
        }
        let limits = Type::Int64.limits();
        let number = |value: i64| Expr::constant(value, Type::Int64);
        // Where a number is within some range. `None` if it always is.
        let within = |value: &Expr, (min, max): (i128, i128)| {
            let [min, max] = [min, max].map(|end| end.clamp(limits.min as i128, limits.max as i128) as i64);
            let is_always = !value.is_fallible() && crate::Exact::from(value.bounds(&|_| Bounds::UNKNOWN)).fits(Bounds::new(min, max));
            (!is_always).then(|| Expr::compare(Comparison::Ge, value.clone(), number(min)).and(Expr::compare(Comparison::Le, value.clone(), number(max))))
        };
        match &expr.kind {
            ExprKind::Cast(value) => {
                let Quiet { value, fails, is_null } = Quiet::new(value)?;
                let Bounds { min, max, .. } = expr.ty.limits();
                let outside = within(&value, (min as i128, max as i128)).map(Expr::negated);
                Some(Quiet { value, is_null: is_null && outside.is_none(), fails: either(fails, outside) })
            }
            // Text and JSON that doesn't stand for a value of this type.
            ExprKind::Parsed { value, error } if !error.is_fallible() => {
                let Quiet { value, fails, .. } = Quiet::new(value)?;
                let is = |op| Expr::compare(op, (**error).clone(), number(0));
                let value = Expr::case(is(Comparison::Eq), value, Expr::null(expr.ty));
                Some(Quiet { value, fails: either(fails, Some(is(Comparison::Ne))), is_null: true })
            }
            ExprKind::Case { condition, then, otherwise } => {
                let [condition, then, otherwise] = [Quiet::new(condition)?, Quiet::new(then)?, Quiet::new(otherwise)?];
                // Only what's picked can fail.
                let (is_true, is_null) = (condition.value, condition.fails.is_none() && then.is_null && otherwise.is_null);
                let is_not_true = is_true.clone().negated().or(is_true.clone().is_null());
                let of_values = either(then.fails.map(|fails| is_true.clone().and(fails)), otherwise.fails.map(|fails| is_not_true.and(fails)));
                Some(Quiet { value: Expr::case(is_true, then.value, otherwise.value), fails: either(condition.fails, of_values), is_null })
            }
            ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply), left, right } => {
                let [left, right] = [Quiet::new(left)?, Quiet::new(right)?];
                let (fails, is_null) = (either(left.fails, right.fails), left.is_null && right.is_null);
                let (left, right) = (left.value, right.value);
                let result = with_numbers(expr, *op, left.clone(), right.clone());
                if !result.is_fallible() {
                    return Some(Quiet { value: result, fails, is_null });
                }
                let (min, max) = (limits.min as i128, limits.max as i128);
                let fits = match (&left.kind, &right.kind, op) {
                    (_, &ExprKind::Constant(0), Arithmetic::Multiply) | (&ExprKind::Constant(0), _, Arithmetic::Multiply) => None,
                    (_, &ExprKind::Constant(by), Arithmetic::Multiply) => within(&left, factors(by as i128, min, max)),
                    (&ExprKind::Constant(by), _, Arithmetic::Multiply) => within(&right, factors(by as i128, min, max)),
                    (_, &ExprKind::Constant(by), Arithmetic::Add) => within(&left, (min - by as i128, max - by as i128)),
                    (&ExprKind::Constant(by), _, Arithmetic::Add) => within(&right, (min - by as i128, max - by as i128)),
                    (_, &ExprKind::Constant(by), _) => within(&left, (min + by as i128, max + by as i128)),
                    (&ExprKind::Constant(by), _, _) => within(&right, (by as i128 - max, by as i128 - min)),
                    _ => return None,
                };
                let value = match &fits {
                    Some(fits) => Expr::case(fits.clone(), result, Expr::null(Type::Int64)),
                    None => result,
                };
                Some(Quiet { value, fails: either(fails, fits.map(Expr::negated)), is_null })
            }
            _ => {
                let parts = expr.parts().into_iter().map(Quiet::new).collect::<Option<Vec<_>>>()?;
                // What some of these become depends on the type of their parts.
                if parts.iter().zip(expr.parts()).any(|(quiet, part)| quiet.value.ty != part.ty) {
                    return None;
                }
                let is_strict = !matches!(expr.kind, ExprKind::And(_) | ExprKind::Or(_) | ExprKind::IsNull(_)) && !expr.keeps_nulls();
                let is_null = is_strict && parts.iter().all(|part| part.is_null);
                let mut values = parts.iter().map(|part| part.value.clone());
                let value = expr.map_parts(|_| values.next().expect("it has as many parts"));
                let fails = parts.into_iter().filter_map(|part| part.fails).reduce(Expr::or);
                (!value.is_fallible()).then_some(Quiet { value, fails, is_null })
            }
        }
    }
}

fn either(a: Option<Expr>, b: Option<Expr>) -> Option<Expr> {
    a.into_iter().chain(b).reduce(Expr::or)
}

/// The same numbers, but null where the calculation fails. `None` if we can't tell for which rows it does.
pub fn without_failing(expr: &Expr) -> Option<Expr> {
    let Quiet { value, fails, is_null } = Quiet::new(expr)?;
    Some(match fails {
        Some(fails) if !is_null => {
            let null = Expr::null(value.ty);
            Expr::case(fails, null, value)
        }
        _ => value,
    })
}

/// Whether a condition is true, or can't be calculated. `None` if we can't tell for which rows that is.
pub fn true_or_failing(condition: &Expr) -> Option<Expr> {
    let Quiet { value, fails, .. } = Quiet::new(condition)?;
    Some(either(Some(value), fails).expect("there's a value"))
}

/// What one side of a condition becomes as a key. It has the same numbers, but they can have another type.
///
/// It calculates with 64 bits, because most pairs of rows aren't in the result. And if a number only has to be changed so that both sides have
/// the same unit, then one that's too large for that just isn't the same as any on the other side.
pub fn as_key(side: &Expr) -> Expr {
    match &side.kind {
        ExprKind::FloatOrder(value) => Expr { ty: side.ty, kind: ExprKind::FloatOrder(Box::new(as_key(value))) },
        ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } if matches!(right.kind, ExprKind::Constant(_)) && has_other_unit(left.ty, side.ty) => {
            let left = as_key(left);
            let changed = Expr::arithmetic(Arithmetic::Multiply, Expr::column(0, left.ty), (**right).clone(), side.ty);
            without_failing(&changed).expect("it's only multiplied").with_columns(&|_| left.clone())
        }
        _ => match Quiet::new(side) {
            Some(Quiet { value, fails: None, .. }) => value,
            _ => with_64_bits(side),
        },
    }
}

/// Whether the same value is another number in the other type.
fn has_other_unit(from: Type, to: Type) -> bool {
    let (from, to) = (from.without_zone(), to.without_zone());
    let is_day = |ty: Type| matches!(ty, Type::Date | Type::Timestamp | Type::TimestampNs);
    from.scale() < to.scale() || is_day(from) && is_day(to) && from != to
}

/// A calculation with 64 bits, given the numbers of both sides. If it's about a date or a timestamp that's [infinite](Type::infinity), so is the result.
fn with_numbers(expr: &Expr, op: Arithmetic, left: Expr, right: Expr) -> Expr {
    let moment = expr.parts().into_iter().zip([&left, &right]).find(|(part, _)| part.ty.infinity().is_some() && part.ty == expr.ty).map(|(part, number)| (part.ty, number.clone()));
    let result = Expr::arithmetic(op, left, right, Type::Int64);
    let Some((ty, number)) = moment else { return result };
    let infinity = ty.infinity().expect("it has one");
    let is = |op, infinity: i64| Expr::compare(op, number.clone(), Expr::constant(infinity, number.ty));
    let is_infinite = is(Comparison::Ge, infinity).or(is(Comparison::Le, -infinity));
    Expr::case(is_infinite, if number.ty == Type::Int64 { number } else { number.cast(Type::Int64) }, result)
}

fn with_64_bits(expr: &Expr) -> Expr {
    if !expr.is_fallible() {
        return expr.clone();
    }
    let kind = match &expr.kind {
        ExprKind::Cast(value) => ExprKind::Cast(Box::new(with_64_bits(value))),
        ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract | Arithmetic::Multiply), left, right } => {
            return with_numbers(expr, *op, with_64_bits(left), with_64_bits(right));
        }
        _ => return expr.clone(),
    };
    Expr { ty: expr.ty, kind }
}

/// A comparison that calculates with 64 bits instead of 32 if it can fail otherwise. It's about pairs of rows, and most of them aren't in the
/// result, so it's better if they can't fail. If that's not enough, it stays as it is.
pub fn with_more_bits(condition: &Expr) -> Expr {
    let ExprKind::Compare { op, left, right } = &condition.kind else { return condition.clone() };
    let wide = Expr::compare(*op, with_64_bits(left), with_64_bits(right));
    if wide.is_fallible() { condition.clone() } else { wide }
}

/// The smallest and largest number whose product with another one is between these two.
fn factors(by: i128, min: i128, max: i128) -> (i128, i128) {
    if by > 0 { (-(-min).div_euclid(by), max.div_euclid(by)) } else { (-(max.div_euclid(-by)), (-min).div_euclid(-by)) }
}

/// If a condition says that two things are the same, or both null: these two.
pub fn same_or_null_sides(condition: &Expr) -> Option<[Expr; 2]> {
    let [first, second] = condition.disjuncts()[..] else { return None };
    let sides = |equality: &Expr, nulls: &Expr| {
        let [a, b] = nulls.conjuncts()[..] else { return None };
        let (ExprKind::IsNull(a), ExprKind::IsNull(b)) = (&a.kind, &b.kind) else { return None };
        let are = |a: &Expr, b: &Expr, [left, right]: &[Expr; 2]| value_of(a) == value_of(left) && value_of(b) == value_of(right);
        equal_sides(equality).into_iter().find(|sides| are(a, b, sides) || are(b, a, sides))
    };
    sides(first, second).or_else(|| sides(second, first))
}

/// In that case, conditions that say it without any null.
pub fn null_safe(condition: &Expr, is_nullable: &dyn Fn(usize) -> bool) -> Option<Vec<Expr>> {
    let ([first, second], sides) = (&condition.disjuncts()[..], same_or_null_sides(condition)?) else { return None };
    let known = |column: usize| Bounds { nullable: is_nullable(column), ..Bounds::ANY };
    if !sides.iter().any(|side| side.bounds(&known).nullable) {
        return Some(vec![if first.kind == ExprKind::Null { (*second).clone() } else { equality(sides) }]);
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
        ExprKind::Cast(value) | ExprKind::FloatOrder(value) | ExprKind::Convert(value) | ExprKind::Parsed { value, .. } => value_of(value),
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
