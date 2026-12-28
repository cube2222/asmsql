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

/// What becomes of a value where it isn't needed, which is null. It has to ask for the same as what's around it: in `CASE WHEN a AND b`, nobody needs `b` if `a`
/// is null, but whether all of it is null depends on both.
type Needed<'a> = &'a dyn Fn(Expr) -> Expr;

/// The most parts that an expression can have. With that many, planning takes about a second.
const MOST_PARTS: usize = 100_000;

fn if_true(condition: &Expr, value: Expr) -> Expr {
    let null = Expr::null(value.ty);
    Expr::case(condition.clone(), value, null)
}

fn if_not_true(condition: &Expr, value: Expr) -> Expr {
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

    /// Usually, there's nothing to do.
    fn only_if_needed(self, needed: Needed) -> Expr {
        if self.has_made() && self.is_fallible() { self.only_needed(needed) } else { self }
    }

    /// Text that's made, or something with such text in it, where nothing in the text fails that isn't needed.
    fn only_needed(&self, needed: Needed) -> Expr {
        if !self.has_made() || !self.is_fallible() {
            return self.clone();
        }
        match self.kind {
            ExprKind::Concat(_) | ExprKind::OfRow { .. } => self.map_parts(|part| part.null_elsewhere(needed)),
            ExprKind::EachValue { .. } => self.null_elsewhere(needed),
            _ => self.map_parts(|part| part.only_needed(needed)),
        }
    }

    /// The same for something that text is made from, which can have other text in it.
    fn null_elsewhere(&self, needed: Needed) -> Expr {
        if !self.is_fallible() {
            return self.clone();
        }
        // Without a list, there's nothing to calculate.
        if let ExprKind::EachValue { list, value } = &self.kind
            && value.is_fallible()
        {
            return Expr::each_value(needed(list.null_elsewhere(needed)), (**value).clone());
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
            ExprKind::Or(left, right) => {
                let left = part(left);
                let right = right.with_columns_if_needed(columns, Some(&|value| around(if_not_true(&left, value))));
                left.or(right)
            }
            ExprKind::And(left, right) => {
                let left = part(left);
                let right = right.with_columns_if_needed(columns, Some(&|value| around(if_not_true(&left.clone().negated(), value))));
                left.and(right)
            }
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
        fn count(expr: &Expr, left: usize) -> Option<usize> {
            expr.parts().into_iter().try_fold(left.checked_sub(1)?, |left, part| count(part, left))
        }
        count(self, MOST_PARTS).is_none()
    }
}
