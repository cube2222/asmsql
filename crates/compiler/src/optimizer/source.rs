//! What tables can do, and what that costs.

use crate::Expr;

/// A table of the statement. What's known about its rows are [`Facts`](crate::Facts).
#[derive(Clone, Debug, Default)]
pub struct Source {
    /// Whether it's faster to store some of its rows than to read them again.
    pub is_slow: bool,
    /// If it has a single row, its values. Only if these can be used as constants.
    pub row: Option<Vec<Expr>>,
}
