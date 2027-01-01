//! Groups of rows that are made where these are, such as on a server.

use crate::{Hints, calendar::{DAY, HOUR, MINUTE, SECOND}};

/// What a query wants to know about the rows of a table. See [`Table::grouped`](crate::Table::grouped).
#[derive(Clone, Debug)]
pub struct Grouping {
    /// Only rows count for which all of these are true. The table has said that it can check them [exactly](crate::Table::is_exact), because nobody looks at the rows again.
    pub conditions: Hints,
    /// No other rows matter, but the engine still checks that. So all columns that it needs for that are keys.
    pub hints: Hints,
    /// What it groups by. Each column only comes once. Without any, all rows are a single group.
    pub keys: Vec<Key>,
    pub partial: Vec<Partial>,
}

/// A column that rows are grouped by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub column: usize,
    /// If a timestamp is only needed like this.
    pub rounding: Option<Rounding>,
}

impl From<usize> for Key {
    fn from(column: usize) -> Key {
        Key { column, rounding: None }
    }
}

/// Timestamps are rounded down to multiples of a unit, counted in UTC. Infinite ones stay as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rounding {
    pub unit: TimeUnit,
    /// Only from this moment on, in microseconds since 1970. Earlier ones also stay as they are.
    pub from: i64,
}

impl Rounding {
    /// For something that only needs to know whether it's null.
    pub const ANY: Rounding = Rounding { unit: TimeUnit::Day, from: i64::MIN };

    /// For two things that need different parts.
    pub fn and(self, other: Rounding) -> Rounding {
        Rounding { unit: self.unit.min(other.unit), from: self.from.max(other.from) }
    }
}

/// Each of them is a multiple of all smaller ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TimeUnit {
    Second,
    Minute,
    /// For time zones such as the one of India.
    QuarterHour,
    Hour,
    Day,
}

impl TimeUnit {
    pub const ALL: [TimeUnit; 5] = [TimeUnit::Second, TimeUnit::Minute, TimeUnit::QuarterHour, TimeUnit::Hour, TimeUnit::Day];

    pub fn micros(self) -> i64 {
        match self {
            TimeUnit::Second => SECOND,
            TimeUnit::Minute => MINUTE,
            TimeUnit::QuarterHour => HOUR / 4,
            TimeUnit::Hour => HOUR,
            TimeUnit::Day => DAY,
        }
    }

    /// The largest one that this number of microseconds is a multiple of. `None` if it has parts of a second.
    pub fn largest_in(micros: i64) -> Option<TimeUnit> {
        TimeUnit::ALL.into_iter().rev().find(|unit| micros % unit.micros() == 0)
    }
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
