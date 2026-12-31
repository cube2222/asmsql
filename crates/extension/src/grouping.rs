//! Groups of rows that are made where these are, such as on a server.

use crate::Hints;

/// What a query wants to know about the rows of a table. See [`Table::grouped`](crate::Table::grouped).
#[derive(Clone, Debug)]
pub struct Grouping {
    /// Together, these are all of its filter. So exactly the rows count for which all of them are true, because nobody looks at them again.
    pub conditions: Hints,
    /// The columns that it groups by, each of them once. Without any, all rows are a single group.
    pub keys: Vec<usize>,
    pub partial: Vec<Partial>,
}

/// An aggregate that can be put together out of the ones for several parts of a group. The number is that of a column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Partial {
    /// How many rows there are.
    Rows,
    /// How many of them have a value.
    Count(usize),
    /// These are null if no row has one.
    Sum(usize),
    /// Of booleans, these are whether all or any of them are true.
    Min(usize),
    Max(usize),
}
