//! The first rows in some order, for a table that can find them itself.

use crate::Hints;

/// What a query wants to know. See [`Table::first_rows`](crate::Table::first_rows).
#[derive(Clone, Debug)]
pub struct FirstRows {
    /// Only rows count for which all of these are true. The table has said that it can check them [exactly](crate::Table::is_exact).
    pub conditions: Hints,
    /// If two rows are the same for all of these, any of them can be the first one.
    pub order: Vec<OrderedBy>,
    pub rows: usize,
}

/// Numbers, moments and bytes go by their value, and false comes before true. A `NaN` is larger than all other numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OrderedBy {
    pub column: usize,
    pub descending: bool,
    pub nulls_first: bool,
}
