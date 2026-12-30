//! What the engine and everything that gives it data have in common: types of values, what's known about columns, and conditions.
//!
//! File formats and other sources are written against this crate, our own ones as well. They don't have to know how a query is planned or run.

mod batch;
mod bounds;
pub mod calendar;
mod conditions;
mod facts;
mod types;
mod zones;

pub use batch::{BATCH, Bytes, ColumnBatch, ROWS_PER_STEP, SHORT_TEXT, TEXT_SLACK};
pub use bounds::{Bounds, Exact};
pub use conditions::{Comparison, Condition, KeyCondition, TextCondition, TextEnd, TextKeyCondition, TextRange};
pub use facts::{Column, Estimate, Facts, MomentPattern, ReadAs, Schema, UnsupportedColumn};
pub use types::{ColumnType, IntervalKind, LARGEST, SmallInt, StructFields, Type, float_order, from_float_order};
pub use zones::{CYCLE, Zone};
