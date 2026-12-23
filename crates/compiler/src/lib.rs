//! Turns SQL into code for the backend:
//!
//! ```text
//! SQL → front end → Plan → pipeline builder → Pipeline (loops, as plain data) → code generator → Function
//! ```

mod decode;
mod front_end;
mod generate;
mod interpret;
mod pipeline;
mod plan;
mod snappy;

pub use decode::{DECODE_SLACK, DecodeFn, Decoder, DeltaState, MAX_CODE_WIDTH};
pub use front_end::parse;
pub use generate::{ColumnBatch, PipelineFn, ROWS_PER_STEP};
pub use pipeline::{Output, Pipeline, PipelineColumn, Step, Value};
pub use plan::{Aggregate, Column, ColumnType, Comparison, Condition, Expr, Plan, Schema};
pub use snappy::{FIRST_CHUNK, SNAPPY_SLACK, SNAPPY_TAIL, Snappy, SnappyFn, SnappyState, SnappyTables};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Syntax(#[from] sqlparser::parser::ParserError),
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error("there is no column `{0}`")]
    UnknownColumn(String),
    #[error("the result of a sum doesn't fit in 64 bits")]
    SumOverflow,
}

pub type Result<T> = std::result::Result<T, Error>;
