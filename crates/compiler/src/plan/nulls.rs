//! What's left of an expression if some of its columns are null, because an outer join found no match for their table.

use crate::{Expr, ExprKind, Type};

/// What a value can be.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Possible {
    null: bool,
    /// Or any value that isn't null, if it's not a condition.
    yes: bool,
    no: bool,
}

const NULL: Possible = Possible { null: true, yes: false, no: false };
const YES: Possible = Possible { null: false, yes: true, no: false };
const NO: Possible = Possible { null: false, yes: false, no: true };
const ANY: Possible = Possible { null: true, yes: true, no: true };

impl Possible {
    fn or(self, other: Possible) -> Possible {
        Possible { null: self.null || other.null, yes: self.yes || other.yes, no: self.no || other.no }
    }

    fn each(self) -> impl Iterator<Item = Option<bool>> {
        [(self.null, None), (self.yes, Some(true)), (self.no, Some(false))].into_iter().filter(|(is_possible, _)| *is_possible).map(|(_, value)| value)
    }

    /// Everything that a function can make of the possible values.
    fn combine(self, other: Possible, both: impl Fn(Option<bool>, Option<bool>) -> Option<bool>) -> Possible {
        let results = self.each().flat_map(|a| other.each().map(move |b| (a, b))).map(|(a, b)| both(a, b));
        results.fold(Possible { null: false, yes: false, no: false }, |all, result| all.or(match result {
            None => NULL,
            Some(true) => YES,
            Some(false) => NO,
        }))
    }
}

impl Expr {
    /// Whether it's certainly null if these columns are.
    pub fn is_null_without(&self, is_missing: &dyn Fn(usize) -> bool) -> bool {
        self.with(&|column| if is_missing(column) { NULL } else { ANY }) == NULL
    }

    /// Whether a condition is never true if some columns are null, and others are false.
    pub fn needs(&self, is_missing: &dyn Fn(usize) -> bool, is_false: &dyn Fn(usize) -> bool) -> bool {
        !self.with(&|column| if is_missing(column) { NULL } else if is_false(column) { NO } else { ANY }).yes
    }

    /// What it can be, given the same for columns.
    fn with(&self, column: &dyn Fn(usize) -> Possible) -> Possible {
        let of = |part: &Expr| part.with(column);
        match &self.kind {
            ExprKind::Null => NULL,
            ExprKind::Column(number) => column(*number),
            ExprKind::Unknown => ANY,
            ExprKind::Constant(0) if self.ty == Type::Boolean => NO,
            ExprKind::Constant(_) | ExprKind::Text(_) => YES,
            ExprKind::IsNull(value) => {
                let value = of(value);
                Possible { null: false, yes: value.null, no: value.yes || value.no }
            }
            ExprKind::Not(value) => {
                let value = of(value);
                Possible { null: value.null, yes: value.no, no: value.yes }
            }
            ExprKind::And(parts) => parts.iter().map(of).reduce(|a, b| a.combine(b, |a, b| match (a, b) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            })).expect("there are at least two"),
            ExprKind::Or(parts) => parts.iter().map(of).reduce(|a, b| a.combine(b, |a, b| match (a, b) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            })).expect("there are at least two"),
            ExprKind::Case { condition, then, otherwise } => {
                let condition = of(condition);
                let none = Possible { null: false, yes: false, no: false };
                let then = if condition.yes { of(then) } else { none };
                then.or(if condition.no || condition.null { of(otherwise) } else { none })
            }
            // Only if all of its columns are.
            ExprKind::Composite(parts) => if parts.iter().all(|part| of(part) == NULL) { NULL } else { ANY },
            _ if self.keeps_nulls() => YES,
            _ if self.ignores_nulls() => {
                let parts: Vec<Possible> = self.parts().into_iter().map(of).collect();
                if parts.iter().all(|part| *part == NULL) { NULL } else { Possible { null: parts.iter().all(|part| part.null), ..ANY } }
            }
            // All others are null if one of their parts is.
            _ => {
                let parts: Vec<Possible> = self.parts().into_iter().map(of).collect();
                if parts.contains(&NULL) { NULL } else { Possible { null: parts.iter().any(|part| part.null), ..ANY } }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Comparison;

    #[test]
    fn conditions_that_need_a_match() {
        // Column 1 is missing, and 0 can be anything.
        let is_missing = |number: usize| number == 1;
        let [a, b] = [0, 1].map(|number| Expr::column(number, Type::Int32));
        let is = |column: &Expr, value: i64| Expr::compare(Comparison::Eq, column.clone(), Expr::constant(value, Type::Int32));
        for (condition, needs) in [
            (is(&b, 1), true),
            (is(&a, 1), false),
            (is(&a, 1).and(is(&b, 1)), true),
            (is(&a, 1).or(is(&b, 1)), false),
            (is(&a, 1).and(is(&b, 1)).or(is(&a, 2).and(is(&b, 2))), true),
            (is(&b, 1).negated(), true),
            (is(&a, 1).and(is(&b, 1)).negated(), false),
            (b.clone().is_null(), false),
            (b.clone().is_present(), true),
            (Expr::compare(Comparison::Lt, a.clone(), b.clone()), true),
            (Expr::case(b.clone().is_null(), is(&a, 1), is(&a, 2)), false),
            (Expr::case(b.clone().is_present(), is(&a, 1), Expr::null(Type::Boolean)), true),
        ] {
            assert_eq!(condition.needs(&is_missing, &|_| false), needs, "{condition:?}");
        }
        let first = |first: &Expr, second: Expr| Expr::case(first.clone().is_present(), first.clone(), second);
        assert!(first(&b, Expr::null(Type::Int32)).is_null_without(&is_missing));
        assert!(!first(&b, Expr::constant(0, Type::Int32)).is_null_without(&is_missing));
        assert!(!first(&b, a.clone()).is_null_without(&is_missing));
        assert!(!Expr::constant(1, Type::Int32).is_null_without(&is_missing));
        // The larger one of two is only null if both are.
        for (ty, constant) in [(Type::Int32, Expr::constant(5, Type::Int32)), (Type::Text, Expr::text(b"5"))] {
            let [a, b] = [0, 1].map(|number| Expr::column(number, ty));
            assert!(!Expr::extreme(true, b.clone(), constant).is_null_without(&is_missing));
            assert!(!Expr::extreme(true, a, b.clone()).is_null_without(&is_missing));
            assert!(Expr::extreme(true, b.clone(), Expr { kind: ExprKind::Column(1), ..b }).is_null_without(&is_missing));
        }
    }
}
