//! What's known about the rows that are grouped.

use crate::{Arithmetic, Bounds, ColumnType, Exact, Expr};

/// What's known about some rows: those of the table that pass the filter, or complete groups.
#[derive(Clone)]
pub struct Facts {
    /// About each column. If it has floats, that's about their order.
    pub bounds: Vec<Bounds>,
    /// See [`Schema`](crate::Schema) for the difference between the two.
    pub most_rows: usize,
    pub estimated_rows: usize,
}

impl Facts {
    /// Of the value that is calculated for an expression.
    pub fn bounds(&self, expr: &Expr) -> Bounds {
        let known = |number: usize| self.bounds[number];
        expr.simplified(&known).bounds(&known)
    }

    pub fn can_fail(&self, expr: &Expr) -> bool {
        expr.can_fail(&|number| self.bounds[number])
    }

    /// How values are stored for each group.
    pub fn stored(&self, expr: &Expr) -> ColumnType {
        if self.bounds(expr).is_narrow() { ColumnType::Int32 } else { ColumnType::Int64 }
    }

    pub fn count_bounds(&self) -> Bounds {
        Bounds::new(0, self.most_rows as i64)
    }

    /// All values that the sum of an expression can have, also of only some of the rows.
    pub fn sum_bounds(&self, expr: &Expr) -> Exact {
        Arithmetic::Multiply.range(self.bounds(expr), self.count_bounds())
    }
}
