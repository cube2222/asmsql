//! What the planner concludes from what's known about rows.

use crate::{Arithmetic, Bounds, ColumnType, Estimate, Exact, Expr, Facts};

impl Expr {
    /// What's known about its value in some rows.
    pub fn bounds_in(&self, facts: &Facts) -> Bounds {
        self.simplified_with_bounds(&|number| facts.of(number)).1
    }

    /// How its values are stored for each group.
    pub fn stored_in(&self, facts: &Facts) -> ColumnType {
        if self.bounds_in(facts).is_narrow() { ColumnType::Int32 } else { ColumnType::Int64 }
    }

    /// Everything that its sum can be, also of only some of the rows.
    pub fn sum_in(&self, facts: &Facts) -> Exact {
        Arithmetic::Multiply.range(self.bounds_in(facts), facts.count_bounds())
    }
}

/// How many rows several ones have together, or how many the largest one has: `both` says that for two of them.
pub fn rows_of_all<'a>(all: impl Iterator<Item = &'a Facts>, both: fn(usize, usize) -> usize) -> (usize, Estimate) {
    all.fold((0, Estimate(0)), |(most, about), facts| (both(most, facts.most_rows), Estimate(both(about.0, facts.estimated_rows.0))))
}

/// Takes over what's known about a stored result, which only has some of the columns.
pub fn become_exact(facts: &mut Facts, stored: &Facts, columns: &[usize]) {
    (facts.most_rows, facts.estimated_rows) = (stored.most_rows, stored.estimated_rows);
    columns.iter().for_each(|column| facts.columns[*column] = stored.columns[*column]);
}
