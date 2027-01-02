//! What the engine and everything that gives it data have in common: types of values, what's known about columns, conditions, files, batches of rows, and generating code.
//!
//! File formats and other sources are written against this crate, our own ones as well. They don't have to know how a query is planned or run.

mod batch;
mod best;
mod bounds;
mod broken;
pub mod calendar;
mod columns;
mod conditions;
mod error;
mod facts;
mod fetch;
mod first_rows;
mod fitting;
pub mod flat;
mod format;
mod grouping;
mod kernels;
mod memory;
mod reader;
mod record;
pub mod sample;
mod source;
mod statistics;
mod storage;
mod table;
mod types;
mod wanted;
mod zones;

pub use batch::{BATCH, Bytes, ColumnBatch, Dictionary, ListValues, NumberDictionary, ROWS_PER_STEP, ReadBatch, SHORT_TEXT, TEXT_SLACK, TextValues, Texts, Unread, Values};
pub use best::{BestKey, BestRows, Bound, KeyOrder, Start, TextBound};
pub use bounds::{Bounds, Exact};
pub use broken::{broken, catch, fail, reading, require};
pub use columns::{ADVICE, DIFFERENT, FileColumn, InFile, SeveralFiles, StoredColumn, TableColumns};
pub use conditions::{Comparison, Condition, KeyCondition, NullCondition, TextCondition, TextEnd, TextKeyCondition, TextRange};
pub use error::{Detailed, Error, Result};
pub use facts::{Column, Estimate, Facts, MomentPattern, ReadAs, Schema, UnsupportedColumn};
pub use fetch::{Budget, BufferPool, Fetch, Fetched, Reservation};
pub use fitting::{can_convert, common_in_files, common_type, digits};
pub use first_rows::{FirstRows, OrderedBy};
pub use format::{Content, FileFormat, GivenOption, MomentTexts, Names, NewTable, OpenFile, Opener, Setting, SqlTypes, WrongOption, without_query};
pub use grouping::{Grouping, Key, Partial, Rounding, TimeUnit};
pub use kernels::{Compiled, SharedKernels, compile, time_of_thread, working_time};
pub use memory::{Buffer, Counted, Memory, ReadMemory, Taken, Unlimited};
pub use reader::{BestPieces, Chosen, Helping, NeededFiles, Own, Part, PassOn, Progress, ReadWith, Reader, Reading, START_MEMORY, Thread};
pub use record::{Detail, Share, Skipped, counted, grouped, in_ms, megabytes, width_of, wrapped};
pub use source::{Asked, Listed, Source, SourceKind, SourceNames};
pub use statistics::{InPieces, Piece, Statistics};
pub use storage::{BoxFuture, End, FileBytes, InMemory, Storage, USUAL_END};
pub use table::{FEW_KEYS, MOST_PLACES, Other, Pieces, Preparing, Sample, Table};
pub use types::{ColumnType, IntervalKind, LARGEST, LONGEST_ARRAY, SmallInt, StructFields, Type, UUID_LEN, float_order, from_float_order};
pub use wanted::{Hints, ListPart, ListQuestion, ListValue, Needs, TextPattern, Wanted, WantedColumn};
pub use zones::{CYCLE, Zone};
