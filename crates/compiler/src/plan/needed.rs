//! A value that isn't needed never causes an error. Most calculations know for which rows that is, but text that's put together is [made](Expr::is_made)
//! for all rows at once, before anything knows which of them need it. So the conditions around it become a part of it:
//!
//! ```text
//! CASE WHEN n < 5 THEN 'n' || (n * 2) END
//! CASE WHEN n < 5 THEN 'n' || (CASE WHEN n < 5 THEN n * 2 END) END
//! ```
//!
//! That copies conditions, and each level around it that has such text in its condition doubles them. See [`Expr::is_too_large`].

use crate::{Expr, ExprKind};
use std::cell::Cell;

/// What becomes of a value where it isn't needed, which is null. It has to ask for the same as what's around it: in `CASE WHEN a AND b`, nobody needs `b` if `a`
/// is null, but whether all of it is null depends on both.
type Needed<'a> = &'a dyn Fn(Expr) -> Expr;

/// The most parts that an expression can have. With that many, planning takes about a second.
pub(crate) const MOST_PARTS: usize = 100_000;

pub(crate) fn if_true(condition: &Expr, value: Expr) -> Expr {
    let null = Expr::null(value.ty);
    Expr::case(condition.clone(), value, null)
}

pub(crate) fn if_not_true(condition: &Expr, value: Expr) -> Expr {
    let null = Expr::null(value.ty);
    Expr::case(condition.clone(), null, value)
}

impl Expr {
    /// [`Expr::case`], where nothing fails that isn't picked. Both values have the same type.
    pub fn case_if_needed(condition: Expr, then: Expr, otherwise: Expr) -> Expr {
        let then = then.only_if_needed(&|value| if_true(&condition, value));
        let otherwise = otherwise.only_if_needed(&|value| if_not_true(&condition, value));
        Expr::case(condition, then, otherwise)
    }

    /// [`Expr::or`], where the other one can't fail if this one is true.
    pub fn or_if_needed(self, other: Expr) -> Expr {
        let other = other.only_if_needed(&|value| if_not_true(&self, value));
        self.or(other)
    }

    /// [`Expr::and`], where the other one can't fail if this one is false.
    pub fn and_if_needed(self, other: Expr) -> Expr {
        let other = other.only_if_needed(&|value| if_not_true(&self.clone().negated(), value));
        self.and(other)
    }

    /// The same if null is as good as false. Then the other one can't fail either if this one is null.
    pub fn and_if_true(self, other: Expr) -> Expr {
        let other = other.only_if_needed(&|value| if_true(&self, value));
        self.and(other)
    }

    /// [`Expr::or`] if null is as good as true, so that the other one can only fail if this one is false.
    pub fn or_if_false(self, other: Expr) -> Expr {
        let other = other.only_if_needed(&|value| if_true(&self.clone().negated(), value));
        self.or(other)
    }

    /// `coalesce` for two values, where nothing fails in the second one if there's a first one.
    pub fn or_else(self, other: Expr) -> Expr {
        let is_present = self.clone().is_present();
        let other = other.only_if_needed(&|value| if_not_true(&is_present, value));
        Expr::case(is_present, self, other)
    }

    /// Whether it's text that gets copies of the conditions around it.
    pub fn repeats_conditions(&self) -> bool {
        self.has_made() && self.is_fallible()
    }

    /// Usually, there's nothing to do.
    fn only_if_needed(self, needed: Needed) -> Expr {
        if !self.repeats_conditions() {
            return self;
        }
        // If the copies alone are too large, so is the result, and nobody will use it. So there's no need to fill the memory with them.
        let (size, copied) = (needed(Expr::null(self.ty)).count_parts(MOST_PARTS), Cell::new(0));
        self.only_needed(&|value| {
            if copied.get() > MOST_PARTS {
                return value;
            }
            copied.set(copied.get() + size);
            needed(value)
        })
    }

    /// Text that's made, or something with such text in it, where nothing in the text fails that isn't needed.
    fn only_needed(&self, needed: Needed) -> Expr {
        if !self.repeats_conditions() {
            return self.clone();
        }
        match self.kind {
            ExprKind::OfRow { function, .. } if function.can_fail() => self.null_elsewhere(needed),
            ExprKind::Concat(_) | ExprKind::OfRow { .. } => self.map_parts(|part| part.null_elsewhere(needed)),
            ExprKind::EachValue { .. } | ExprKind::Reduced { .. } => self.null_elsewhere(needed),
            _ => self.map_parts(|part| part.only_needed(needed)),
        }
    }

    /// The same for something that text is made from, which can have other text in it.
    fn null_elsewhere(&self, needed: Needed) -> Expr {
        if !self.is_fallible() {
            return self.clone();
        }
        // Only a part of a text can have such a form, so it's the number that becomes null.
        if let ExprKind::InForm { .. } = &self.kind {
            return self.map_parts(|part| part.null_elsewhere(needed));
        }
        // Without a list, there's nothing to calculate.
        if let ExprKind::Reduced { list, others, reduce } = &self.kind
            && self.can_fail_for_any()
        {
            return Expr::reduced(needed(list.null_elsewhere(needed)), others.iter().map(|other| other.null_elsewhere(needed)).collect(), (**reduce).clone());
        }
        if let ExprKind::EachValue { list, others, each } = &self.kind
            && self.can_fail_for_any()
        {
            return Expr::each_value(needed(list.null_elsewhere(needed)), others.iter().map(|other| other.null_elsewhere(needed)).collect(), (**each).clone());
        }
        // The same goes for a regular expression without a pattern.
        if let ExprKind::OfRow { function, values } = &self.kind
            && function.can_fail()
        {
            let values = values.iter().map(|value| value.null_elsewhere(needed)).enumerate();
            return Expr::of_row(*function, values.map(|(number, value)| if number == 1 { needed(value) } else { value }).collect());
        }
        if !self.has_made() {
            return needed(self.clone());
        }
        let value = self.map_parts(|part| part.null_elsewhere(needed));
        if self.can_fail_for_any() { needed(value) } else { value }
    }

    /// The same expression where columns are replaced by others, which may be about something else. If that's text that's made, it only has to be there where
    /// this expression needs the column.
    pub fn with_columns(&self, columns: &dyn Fn(usize) -> Expr) -> Expr {
        self.with_columns_if_needed(columns, None)
    }

    fn with_columns_if_needed(&self, columns: &dyn Fn(usize) -> Expr, needed: Option<Needed>) -> Expr {
        let part = |part: &Expr| part.with_columns_if_needed(columns, needed);
        // The closest condition comes first, so that it can't fail either where the others already say that it isn't needed.
        let around = |value: Expr| if let Some(needed) = needed { needed(value) } else { value };
        match &self.kind {
            ExprKind::Column(number) => match needed {
                Some(needed) => columns(*number).only_if_needed(needed),
                None => columns(*number),
            },
            ExprKind::Case { condition, then, otherwise } if self.as_json().is_none() => {
                let condition = part(condition);
                let then = then.with_columns_if_needed(columns, Some(&|value| around(if_true(&condition, value))));
                let otherwise = otherwise.with_columns_if_needed(columns, Some(&|value| around(if_not_true(&condition, value))));
                Expr { ty: self.ty, ..Expr::case(condition, then, otherwise) }
            }
            ExprKind::Or(parts) => parts[1..].iter().fold(part(&parts[0]), |left, right| {
                let right = right.with_columns_if_needed(columns, Some(&|value| around(if_not_true(&left, value))));
                left.or(right)
            }),
            ExprKind::And(parts) => parts[1..].iter().fold(part(&parts[0]), |left, right| {
                let right = right.with_columns_if_needed(columns, Some(&|value| around(if_not_true(&left.clone().negated(), value))));
                left.and(right)
            }),
            _ if let Some((function, value)) = self.as_json() => Expr::json(function.clone(), part(value)),
            // These have a simpler form for constants and for what a `CASE` picks.
            _ if let Some((function, text)) = self.as_second_of_text() => Expr::second_of_text(function.clone(), part(text)),
            ExprKind::Rest(value) => part(value).rest(),
            ExprKind::OfText { function, value } => Expr::of_text(function.clone(), part(value)),
            ExprKind::Compare { op, left, right } if left.ty.is_text() => Expr::compare_texts(*op, part(left), part(right)),
            ExprKind::FloatOrder(value) => part(value).float_order(),
            ExprKind::IsNull(value) => part(value).is_null(),
            _ => self.map_parts(part),
        }
    }

    /// Whether it has too many parts for a query to be planned in a reasonable time.
    pub fn is_too_large(&self) -> bool {
        self.count_parts(MOST_PARTS + 1) > MOST_PARTS
    }

    /// How many parts it has at any depth, but not more than `most`.
    pub(crate) fn count_parts(&self, most: usize) -> usize {
        fn left_after(expr: &Expr, left: usize) -> Option<usize> {
            expr.parts().into_iter().try_fold(left.checked_sub(1)?, |left, part| left_after(part, left))
        }
        left_after(self, most).map_or(most, |left| most - left)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Arithmetic, Comparison, Type};

    /// Each of many numbers would get a copy of a large condition, which is millions of parts. It's an error in any case, so they must not take all memory before that.
    #[test]
    fn copies_have_a_limit() {
        let x = || Expr::column(0, Type::Int32);
        let number = |number: i64| Expr::constant(number, Type::Int32);
        let plus = |i: i64| Expr::arithmetic(Arithmetic::Add, x(), number(i), Type::Int32);
        let is_one_of = |count: i64| (0..count).map(|i| Expr::compare(Comparison::Eq, x(), number(i))).reduce(Expr::or).unwrap();
        let text = |count: i64| Expr::concat((1..=count).flat_map(|i| [plus(i), Expr::text(b", ")]).collect());
        let small = Expr::case_if_needed(is_one_of(10), text(10), Expr::text(b""));
        assert!(!small.is_too_large() && small.count_parts(usize::MAX) > 10 * 10);
        let large = Expr::case_if_needed(is_one_of(1000), text(3000), Expr::text(b""));
        assert!(large.is_too_large());
        let parts = large.count_parts(usize::MAX);
        assert!(parts < 2 * MOST_PARTS, "{parts}");
    }
}
