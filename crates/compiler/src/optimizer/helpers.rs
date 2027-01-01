//! Tables that can do a part of the work themselves, such as those on a server. What they make is one more table of the statement.

use crate::{Facts, Hints, Source};
use extension::{FirstRows, Grouping};
use std::fmt;

pub trait CanHelp: fmt::Debug + Send + Sync {
    /// See [`different`](extension::Table::different).
    fn different(&self, column: usize) -> Option<f64>;
    /// See [`is_exact`](extension::Table::is_exact).
    fn is_exact(&self, conditions: &Hints) -> bool;
    /// See [`grouped`](extension::Table::grouped).
    fn grouped(&self, wanted: &Grouping) -> Option<MadeTable>;
    /// See [`first_rows`](extension::Table::first_rows).
    fn first_rows(&self, wanted: &FirstRows) -> Option<MadeTable>;
}

/// A table that another one has made.
pub struct MadeTable {
    /// It has to be the next number after those that there are.
    pub number: usize,
    pub source: Source,
    pub facts: Facts,
}
