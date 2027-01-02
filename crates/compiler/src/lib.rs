//! Turns SQL into code for the backend:
//!
//! ```text
//! SQL → front end → Program → optimizer → Plan → pipeline builder → Pipelines (loops, as plain data) → code generator → Function
//! ```

mod best;
mod build;
mod calendar;
mod chance;
mod finder;
mod floats;
mod frames;
mod front_end;
mod generate;
mod hash;
mod interpret;
pub mod large;
mod math;
mod optimizer;
pub mod pieces;
mod pipeline;
mod plan;
pub mod planes;
mod print;
mod program;
mod sketch;
mod sort;
mod text;
pub mod unnest;
mod windows;
mod zones;

pub use extension::{Bounds, Bytes, Column, ColumnBatch, ColumnType, Comparison, Condition, Estimate, Exact, Facts, float_order, from_float_order, Hints, IntervalKind, KeyCondition, MomentPattern, NullCondition, ReadAs, ROWS_PER_STEP, Schema, SHORT_TEXT, SmallInt, StructFields, TEXT_SLACK, TextCondition, TextEnd, TextKeyCondition, TextRange, Type, UnsupportedColumn, UUID_LEN, Zone};
pub use build::{EarlyStage, CopiedLink, Fetching, JsonRows, JsonWay, LARGEST_KNOWN, LastStage, MOST_WORDS_TO_MOVE, MarkingStage, RunningStage, SampledTable, Series, SideColumn, SideScan, StoredEnd, StoredOrder, StoredStage, UnnestColumn, UnnestScan, facts_of_sides, size_for};
pub use calendar::{DAY, DateFunction, civil, days};
pub use optimizer::extremes::{ExtremeColumn, OverExtremes};
pub use hash::{GroupHashing, Hashing, seed_for_file};
pub use chance::random_bits;
pub use finder::{BUCKET, CopyFn, CopyState, KEYS_IN_BUCKET, KeyBucket, KeyFindFn, KeyFinder, KeyShape, KeyState, copy_matches, filter_bits, hash_key};
pub use floats::FloatFunction;
pub use math::Trigonometric;
pub use front_end::{typing, Attach, Command, Entry, Init, Names, ScriptOptions, View, ViewCheck, Compression, CopyFormat, CopyTo, CsvOptions, ParquetOptions, PartitionBy, Statement, FileOptions, FileSource, Formats, as_written, commands, commands_of_init, different_names, moment_format, InSource, one_by_one, type_named, value_read_as, without_query, with_levels};
pub use generate::{
    CONCAT_SLACK, DIVISION_BY_ZERO, DONE, GroupState, NOT_FULL, NewText, NumberSet, NumberTable, OUT_OF_RANGE, OffsetTable, PartitionRoom, PipelineFn, SUM_OVERFLOW, TextRoom, constants,
};
pub use interpret::{NumberedRows, Results, Rows};
pub use optimizer::joins::{AtOnce, ByRow, ByRows, Choosing, Estimates, Finished, JoinKey, JoinRule, JoinStep, JoinTable, Joins, KeyValues, Left, Link, LinkKind, Progress, Running, Stage, find as find_finished};
pub use pipeline::{
    Best, BestFirst, BestText, ByCode, Check, Code, ColumnSource, EachValue, ExtremeOfColumn, Field, FieldType, FirstGroups, FirstKey, FirstOfGroups, FirstText, GroupTable, Grouped, Grouping, Input, JoinedColumn, JoinedValue, Keeps,
    KeyRows, KeyText, KeyWithCodes, Kind, MOST_CODES, Layout, Lookup, Loop, LeftOfGroup, ListItem, Distances, Made, MadeOf, Merge, Next, Order, Output, OutputColumn, OverTable, Packed, PairFilter, Pipeline, PipelineColumn,
    Pipelines, RangeEnd, ReduceList, RangeFilter, RowFilter, RowValue, RowsToSort, RunningGroups, Sample, Scan, SecondEnd, Select, SortedGroups, Step, TextPart, Totals, Value, Ways, Searched, OfFrame, Slid, Windows, has_only_digits, merge_spreads, multiplied,
};
pub use plan::{
    Aggregate, Arithmetic, BestMatch, BestRow, Each, Excluded, Expr, ExprKind, FirstOfKeys, Frame, FrameEnd, FrameLimit, FrameUnits, Fraction, JoinInput, JoinKind, JoinTree, KeySet, OfCounts, OfPairs, Plan, PLACES_IN_MORSEL, Precision, Rank, Reduce, SortKey, Spread, TextOfRows, WindowFunction, WindowPlace, WindowValue, conversion_can_fail, converted,
};
pub use print::{NumberForm, parts_of_interval, printed, unsigned, write_interval, write_value};
pub use zones::{Stretches, ZoneFunction, ZoneKind, printed_offset};
pub use optimizer::{AddedFilter, ComparingPairs, Decision, Description, FrontEnd, GaveUp, GroupingTables, MadeTable, KeyCount, LargePlan, Later, Linking, CanHelp, ManyPairs, Optimization, OptimizerOptions, Outcome, Part, Planner, Source, Stored, SubqueryFilters, Then, explain, filters_of_files, short_names};
pub use program::{Added, Chosen, Compared, Constants, First, FirstOfEach, Known, Line, Named, Origin, Program, Progression, Query, Recursion, Rounds, Side, SubqueryId, Unnested, Wanted};
pub use sketch::{EXACT, Sketch};
pub use sort::{GroupBounds, KNOWN_TEXTS, KnownText, Place, SortFn, SortState, Sorter, SplitNode, SplitTree, logarithm, string_word};
pub use text::{blobs, intervals, json as json_values, list as lists, moments, uuid};
pub use text::{
    TextForms, TextNumbers,
    start_of, CalculatedLike, CalculatedRegex, Case, CompareFn, ConstantText, Contents, CsvField, DigestKind, Encoding, Interpreter, JsonFunction, JsonRecord, ListFunction, MISSING, MomentFormat, NO_MATCH, NumberFormat, Pad, Pattern, Nulls, Regex, RegexBuffers, Replace, RowFn, RowFunction, SEPARATOR, Substring, TextFn, TextGroupState, TextGroups, TextGroupsFn, TextFunction, TextList, TextVars, TextWork,
    Translate, Trim, Wildcards, WorkSize, compare_columns, compare_texts, compare_with, error_at, error_bytes, parse_text, run_rows, run_text, text_of,
};
pub use frames::{SEARCHED, SearchFn, SearchState, SlideFn, SlideState, search, slide};
pub use best::{BestFn, BestOfGroups, BestState, Ties};
pub use windows::{AddedUp, KeyEnd, MOST_LEVELS, WindowFn, WindowKernel, WindowState, add_records, group_size};

#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Syntax(#[from] sqlparser::parser::ParserError),
    #[error("`{0}` needs quotes: `FROM '{0}'`")]
    NeedsQuotes(String),
    #[error("`/*` starts a comment. Put the path in quotes: `'folder/*.csv'`")]
    StartsComment,
    #[error("not supported: {0}")]
    Unsupported(String),
    #[error("there is no type `JSONB`. Use `JSON`, which compares values as text")]
    NoJsonb,
    #[error("there is no function `{name}`. Use `{other}`, where values are compared as text")]
    NoJsonbFunction { name: String, other: String },
    #[error("in {name}: {error}")]
    InFile { name: String, error: Box<Error> },
    #[error("there is no view `{0}`")]
    UnknownView(String),
    #[error("there is no temporary table `{0}`")]
    UnknownTemporary(String),
    #[error("{0} column names for a query with {1} columns")]
    TooManyNames(usize, usize),
    #[error("there is no column `{0}`")]
    UnknownColumn(String),
    #[error("`{0}` is ambiguous")]
    AmbiguousName(String),
    #[error("`{name}` is ambiguous: {of} has several columns with that name. Rename them with `AS`")]
    SameNames { name: String, of: String },
    #[error("column `{0}` must be in `GROUP BY` or in an aggregate")]
    NotGrouped(String),
    #[error("there is no window `{0}`")]
    UnknownWindow(String),
    #[error("the sides of `UNION`, `INTERSECT` or `EXCEPT` have {0} and {1} columns")]
    DifferentColumns(usize, usize),
    #[error("{0}")]
    DifferentRounds(String),
    #[error("infinite recursion: the recursive part always returns rows. Add a condition to it, or a `LIMIT` to the outer query")]
    Endless,
    #[error("too many nested `CASE`, `coalesce`, `AND` or `OR` around texts or lists that can fail")]
    TooLarge,
    #[error("expressions or subqueries are nested more than {most} levels deep", most = front_end::DEEPEST)]
    TooDeep,
    #[error("scalar subquery returned more than one row")]
    SeveralRows,
    #[error("sum doesn't fit in 64 bits")]
    SumOverflow,
    #[error("result is out of range for its type")]
    OutOfRange,
    #[error("division by zero")]
    DivisionByZero,
    #[error("cannot convert {0}. Use `TRY_CAST` to get NULL instead")]
    NotConverted(String),
    #[error("{0}")]
    NoResult(String),
    #[error("{0} isn't valid JSON. Use `->>` to compare JSON with text")]
    NotJson(String),
}

impl Error {
    /// Whether something couldn't be calculated for a single row or group, so that it doesn't matter if that isn't needed.
    pub fn is_about_row(&self) -> bool {
        matches!(self, Error::OutOfRange | Error::DivisionByZero | Error::NotConverted(_) | Error::NoResult(_))
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// For a statement that is a single query, also after merging its subqueries. `schema_of` looks up a table by name. It's called once
/// for each of them.
pub fn parse<E: From<Error>>(sql: &str, schema_of: impl FnMut(&str) -> std::result::Result<Schema, E>) -> std::result::Result<Query, E> {
    let statement = Statement::new(sql, Zone::utc(), &[])?;
    let schemas = statement.tables().iter().map(|name| &name[..]).map(schema_of).collect::<std::result::Result<Vec<Schema>, E>>()?;
    let options = OptimizerOptions::default();
    let front_end = |known: &Known| statement.program(&schemas, known);
    let mut planner = Planner::new(&front_end, vec![Source::default(); schemas.len()], &options)?;
    match planner.next()? {
        Some(Part { plan, then: Then::Return(columns), .. }) => Ok(Query::new(plan, columns.iter().flat_map(|(name, ty)| ty.stored_names(name)).collect())),
        _ => Err(Error::Unsupported("subqueries that have to run on their own".into()).into()),
    }
}
