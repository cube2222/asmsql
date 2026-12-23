//! Pipelines as lists of loops, as plain data. `build.rs` makes them from a plan.
//!
//! A query without groups is one pipeline that adds everything up. With groups, it's several. The
//! arrows are pipelines, and each partition has all groups with the same first bits of their hash:
//!
//! ```text
//!                aggregate                           merge                         result
//! table batches ───────────→ a thread's table ──────────────→ table of a partition ───────→ result rows
//!       │                           │ partition_groups ↑
//!       │ partition_rows            ↓                  │
//!       └─────────────────────→ partitions ────────────┘
//! ```

use crate::{ColumnType, Comparison, Condition, Error, Result};
use std::fmt;

/// All that a query needs to run.
#[derive(Debug)]
pub struct Pipelines {
    /// The columns of the table to read.
    pub columns: Vec<PipelineColumn>,
    /// Rows only matter if all of these are true. The loops check that as well, but the scan can use
    /// them to skip parts of the table.
    pub conditions: Vec<Condition>,
    pub kind: Kind,
}

#[derive(Debug)]
pub enum Kind {
    Totals(Totals),
    Groups(Box<Grouping>),
}

/// A query without groups.
#[derive(Debug)]
pub struct Totals {
    pub pipeline: Pipeline,
    /// The size of a worker's state. Every slot is a signed 64-bit integer that starts at 0. Two
    /// states are merged by adding up their slots.
    pub slots: usize,
    /// How to get the query's only row from the state.
    pub outputs: Vec<Output>,
}

/// A query with groups.
#[derive(Debug)]
pub struct Grouping {
    /// From batches of the table to a hash table.
    pub aggregate: Pipeline,
    /// The same, but faster if many rows start a new group.
    pub aggregate_new: Pipeline,
    /// From batches of the table straight to partitions, as one group per row.
    pub partition_rows: Pipeline,
    /// From a hash table or a partition to other partitions.
    pub partition_groups: Pipeline,
    /// From hash tables and partitions to another hash table. Only takes the groups of a single
    /// partition, and adds up those with the same key.
    pub merge: Pipeline,
    /// From a hash table to rows of the result.
    pub result: Pipeline,
    /// Where the values are in a row of the result.
    pub outputs: Vec<Cell>,
    /// The size of such a row, in 64-bit integers.
    pub cells: usize,
}

/// A value of the result. For the ones that can be null, another cell says whether it's there (1)
/// or null (0).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Cell {
    pub value: usize,
    pub present: Option<usize>,
}

/// What happens to each piece of the input.
#[derive(Debug)]
pub struct Pipeline {
    /// The columns of a batch, which steps refer to by position.
    pub columns: Vec<PipelineColumn>,
    /// How groups are stored. Empty if there are none.
    pub layout: Layout,
    pub loops: Vec<Loop>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PipelineColumn {
    /// Its number in the table.
    pub number: usize,
    pub ty: ColumnType,
    pub nullable: bool,
}

/// How a group is laid out in memory, in hash tables as well as in partitions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Layout {
    /// First the ones that make up the key, then those that are added up when merging two groups.
    pub fields: Vec<Field>,
    pub keys: usize,
    /// A field that is never 0. So a slot of only zeros is empty.
    pub marker: usize,
    /// In bytes, a multiple of the largest field.
    pub size: usize,
}

/// A number that's never null.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Field {
    pub offset: usize,
    pub ty: FieldType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Int32,
    Int64,
    Unsigned32,
}

impl FieldType {
    pub fn width(self) -> usize {
        if self == FieldType::Int64 { 8 } else { 4 }
    }
}

impl From<ColumnType> for FieldType {
    fn from(ty: ColumnType) -> Self {
        match ty {
            ColumnType::Int32 => FieldType::Int32,
            ColumnType::Int64 => FieldType::Int64,
        }
    }
}

/// Runs its steps, in order, for all rows of its input.
#[derive(Debug)]
pub struct Loop {
    pub input: Input,
    pub steps: Vec<Step>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    /// The rows of a batch, several at once.
    Batch,
    /// The rows that an earlier loop put into the buffer, one at a time. If it was `filtered`, they
    /// have a row number, and otherwise they are all rows of the batch.
    Buffer { filtered: bool },
    /// Groups, one at a time: slots of a hash table, where empty ones are skipped, or groups in a
    /// partition, where there are none.
    Groups,
}

/// A value that exists during one iteration of a loop, for each of its rows. It may be null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Value(pub usize);

#[derive(Clone, Debug)]
pub enum Step {
    /// Reads a column at the current rows.
    Column { out: Value, column: usize },
    Constant { out: Value, value: i64, ty: ColumnType },
    /// Null if either side is.
    Compare { out: Value, op: Comparison, left: Value, right: Value },
    /// From here on, only the rows are active for which this is true. Not if it's null.
    Keep(Value),
    /// The [`hash`](crate::hash::hash) of several values. Null counts as 0.
    Hash { out: Value, of: Vec<(Value, ColumnType)>, mask: u32 },

    // ---- Only in loops over a batch ----

    /// Counts the active rows.
    CountRows { slot: usize },
    /// Counts the active rows where the value isn't null.
    CountValues { value: Value, slot: usize },
    /// Adds up the active values that aren't null. For 64-bit ones, `high` is the sum of their high
    /// halves, and `low` that of their low halves without a sign, so neither can overflow.
    Sum { value: Value, low: usize, high: Option<usize> },
    /// Puts the active rows into the buffer, together with their hash.
    Buffer { hash: Value },

    // ---- Only in loops over single rows ----

    /// The hash in the buffer.
    BufferedHash(Value),
    /// A field of the current group in the input.
    Field { out: Value, field: usize },
    /// 1, or 0 if the value is null.
    Present { out: Value, value: Value },
    /// The value, or 0 if it's null.
    OrZero { out: Value, value: Value },
    /// The low 32 bits without a sign.
    Low { out: Value, value: Value },
    /// The high 32 bits with their sign.
    High { out: Value, value: Value },
    /// Says which values are null, in a number that's never 0. The bit of the first one is 1, not 0.
    Tag { out: Value, of: Vec<Value> },
    /// The value, or null if the tag has this bit.
    Untag { out: Value, value: Value, tag: Value, bit: usize },
    /// The value, or null if `count` is 0.
    NullIfNone { out: Value, value: Value, count: Value },
    /// `(high << 32) + low`. Fails if that doesn't fit in 64 bits.
    Whole { out: Value, low: Value, high: Value },
    /// Skips groups that belong to another partition than the one that is being merged.
    KeepPartition { hash: Value },
    /// Looks up the group with these key fields in the hash table, or adds it. `often_new` avoids a
    /// branch between the two, which is slower if the CPU could predict it.
    FindGroup { hash: Value, keys: Vec<Value>, often_new: bool },
    /// Adds to a field of the group that was found.
    Add { field: usize, value: Value },
    /// Appends a group with these fields to a partition.
    Push { hash: Value, fields: Vec<Value> },
    /// Appends a row to the result.
    Output { cells: Vec<Value> },
}

impl Step {
    /// The values that it reads.
    pub fn uses(&self) -> Vec<Value> {
        match self {
            Step::Column { .. } | Step::Constant { .. } | Step::CountRows { .. } | Step::BufferedHash(_) | Step::Field { .. } => vec![],
            Step::Compare { left, right, .. } => vec![*left, *right],
            Step::Hash { of, .. } => of.iter().map(|(value, _)| *value).collect(),
            Step::Keep(value) | Step::CountValues { value, .. } | Step::Sum { value, .. } => vec![*value],
            Step::Present { value, .. } | Step::OrZero { value, .. } => vec![*value],
            Step::Low { value, .. } | Step::High { value, .. } | Step::Add { value, .. } => vec![*value],
            Step::Buffer { hash } | Step::KeepPartition { hash } => vec![*hash],
            Step::Tag { of, .. } => of.clone(),
            Step::Untag { value, tag, .. } => vec![*value, *tag],
            Step::NullIfNone { value, count, .. } => vec![*value, *count],
            Step::Whole { low, high, .. } => vec![*low, *high],
            Step::FindGroup { hash, keys: values, .. } | Step::Push { hash, fields: values } => [&[*hash], &values[..]].concat(),
            Step::Output { cells } => cells.clone(),
        }
    }
}

/// How to get a value of the result from the state of a query without groups.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Output {
    Count { slot: usize },
    /// Null if no values were counted.
    Sum { low: usize, high: Option<usize>, count: usize },
}

impl Output {
    /// The final value, from a state that was added up without overflowing.
    pub fn value(&self, totals: &[i128]) -> Result<Option<i64>> {
        match *self {
            Output::Count { slot } => Ok(Some(totals[slot] as i64)),
            Output::Sum { count, .. } if totals[count] == 0 => Ok(None),
            Output::Sum { low, high, .. } => {
                let sum = totals[low] + high.map_or(0, |high| totals[high] << 32);
                sum.try_into().map(Some).map_err(|_| Error::SumOverflow)
            }
        }
    }
}

// ---- Printing ----

impl fmt::Display for Pipelines {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match &self.kind {
            Kind::Totals(totals) => totals.pipeline.fmt(f),
            Kind::Groups(g) => {
                let all = [("aggregate", &g.aggregate), ("aggregate, new", &g.aggregate_new), ("partition rows", &g.partition_rows),
                    ("partition groups", &g.partition_groups), ("merge", &g.merge), ("result", &g.result)];
                all.iter().try_for_each(|(name, pipeline)| write!(f, "{name}:\n{pipeline}"))
            }
        }
    }
}

impl fmt::Display for Pipeline {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for l in &self.loops {
            match l.input {
                Input::Batch => writeln!(f, "loop over batch")?,
                Input::Buffer { filtered: true } => writeln!(f, "loop over buffered rows")?,
                Input::Buffer { filtered: false } => writeln!(f, "loop over rows")?,
                Input::Groups => writeln!(f, "loop over groups")?,
            }
            l.steps.iter().try_for_each(|step| writeln!(f, "  {step}"))?;
        }
        Ok(())
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let list = |values: &[Value]| values.iter().map(|v| v.to_string()).collect::<Vec<_>>().join(", ");
        match self {
            Step::Column { out, column } => write!(f, "{out} = column {column}"),
            Step::Constant { out, value, ty } => write!(f, "{out} = {value} as {ty:?}"),
            Step::Compare { out, op, left, right } => write!(f, "{out} = {left} {op:?} {right}"),
            Step::Keep(value) => write!(f, "keep {value}"),
            Step::Hash { out, .. } => write!(f, "{out} = hash of {}", list(&self.uses())),
            Step::CountRows { slot } => write!(f, "slot {slot} += 1"),
            Step::CountValues { value, slot } => write!(f, "slot {slot} += 1 if {value} is not null"),
            Step::Sum { value, low, high: None } => write!(f, "slot {low} += {value}"),
            Step::Sum { value, low, high: Some(high) } => write!(f, "slots {low} and {high} += halves of {value}"),
            Step::Buffer { hash } => write!(f, "append row and {hash} to buffer"),
            Step::BufferedHash(out) => write!(f, "{out} = buffered hash"),
            Step::Field { out, field } => write!(f, "{out} = field {field}"),
            Step::Present { out, value } => write!(f, "{out} = 1 if {value} is not null, else 0"),
            Step::OrZero { out, value } => write!(f, "{out} = {value}, or 0 if null"),
            Step::Low { out, value } => write!(f, "{out} = low half of {value}"),
            Step::High { out, value } => write!(f, "{out} = high half of {value}"),
            Step::Tag { out, of } => write!(f, "{out} = which are null of {}", list(of)),
            Step::Untag { out, value, tag, bit } => write!(f, "{out} = {value}, or null if {tag} has bit {bit}"),
            Step::NullIfNone { out, value, count } => write!(f, "{out} = {value}, or null if {count} is 0"),
            Step::Whole { out, low, high } => write!(f, "{out} = whole sum of {low} and {high}"),
            Step::KeepPartition { hash } => write!(f, "keep if {hash} is in partition"),
            Step::FindGroup { hash, keys, often_new } => {
                write!(f, "find group {} at {hash}{}", list(keys), if *often_new { ", often new" } else { "" })
            }
            Step::Add { field, value } => write!(f, "group.{field} += {value}"),
            Step::Push { hash, fields } => write!(f, "append {} to partition of {hash}", list(fields)),
            Step::Output { cells } => write!(f, "output {}", list(cells)),
        }
    }
}
