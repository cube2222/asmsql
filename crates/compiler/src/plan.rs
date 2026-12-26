//! What a query computes, with resolved columns and known types.

use crate::{
    ConstantText, End, FloatFunction, JsonFunction, Origin, RowFunction, TextFunction, TextRange,
    calendar::{self, DateFunction},
    json_values::{self, Found}, math, parse_text,
    print::printed,
    text::unreadable,
};
use backend::floats::{narrowed, or_nan32, or_nan64, remainder, widened};
use std::{collections::BTreeSet, fmt, sync::Arc};

/// How the values of a column are stored. That's all that generated code knows about them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnType {
    Int32,
    Int64,
    /// Two numbers with 64 bits, see [`Text`](crate::Text).
    Text,
}

impl ColumnType {
    /// The size of a value in bytes.
    pub fn width(self) -> usize {
        match self {
            ColumnType::Int32 => 4,
            ColumnType::Int64 => 8,
            ColumnType::Text => 16,
        }
    }

    /// The smallest number, for each of the two if it's text.
    pub fn min(self) -> i64 {
        match self {
            ColumnType::Int32 => i32::MIN as i64,
            ColumnType::Int64 | ColumnType::Text => i64::MIN,
        }
    }

    pub fn max(self) -> i64 {
        match self {
            ColumnType::Int32 => i32::MAX as i64,
            ColumnType::Int64 | ColumnType::Text => i64::MAX,
        }
    }

    /// The bits of a float that is infinite, if it's stored like this.
    pub fn infinity(self) -> i64 {
        match self {
            ColumnType::Int32 => f32::INFINITY.to_bits() as i64,
            ColumnType::Int64 => f64::INFINITY.to_bits() as i64,
            ColumnType::Text => unreachable!("floats aren't text"),
        }
    }
}

/// What a value means. Each one is an integer to generated code, or two of them if it's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    /// 1 for true, and 0 for false.
    Boolean,
    Int32,
    Int64,
    /// The number of days since 1970-01-01.
    Date,
    /// The number of microseconds since then, without a time zone.
    Timestamp,
    /// The number of nanoseconds, which is only possible from 1677 to 2262.
    TimestampNs,
    /// The number without its point, which has `scale` digits after it. Columns have at most 18 digits
    /// in total. Results can have up to 38, but we only support those that fit in 64 bits.
    Decimal { digits: u8, scale: u8 },
    /// The bits of a float.
    Float32,
    Float64,
    Text,
    /// Any value in JSON, as text. It's compared, sorted and grouped as that, so `1` and `1.0` are different.
    Json,
}

impl Type {
    pub fn stored(self) -> ColumnType {
        match self {
            Type::Boolean | Type::Int32 | Type::Date | Type::Float32 => ColumnType::Int32,
            Type::Decimal { digits, .. } if digits <= 9 => ColumnType::Int32,
            Type::Int64 | Type::Timestamp | Type::TimestampNs | Type::Decimal { .. } | Type::Float64 => ColumnType::Int64,
            Type::Text | Type::Json => ColumnType::Text,
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, Type::Float32 | Type::Float64)
    }

    /// Whether it's stored as text.
    pub fn is_text(self) -> bool {
        self.stored() == ColumnType::Text
    }

    /// How many digits come after the point.
    pub fn scale(self) -> u8 {
        if let Type::Decimal { scale, .. } = self { scale } else { 0 }
    }

    /// Whether the numbers of its values are also in the order of the values.
    fn has_order(self) -> bool {
        !self.is_float() && !self.is_text()
    }

    /// The numbers that it can have.
    pub fn limits(self) -> Bounds {
        let symmetric = |max: i64| Bounds::new(-max, max);
        match self {
            Type::Boolean => Bounds::new(0, 1),
            // The two around it stand for infinity in DuckDB.
            Type::Date => symmetric(i32::MAX as i64 - 1),
            // The same goes for these. The smallest one is at midnight, so cutting off the time of day is always possible.
            Type::Timestamp => Bounds::new(-(i64::MAX / calendar::DAY) * calendar::DAY, i64::MAX - 1),
            Type::TimestampNs => symmetric(i64::MAX - 1),
            Type::Decimal { digits: digits @ ..=18, .. } => symmetric(10i64.pow(digits as u32) - 1),
            _ => Bounds::new(self.stored().min(), self.stored().max()),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: Type,
    pub nullable: bool,
    /// All values are between these two. For floats, that's about their [order](float_order).
    pub min: i64,
    pub max: i64,
}

impl Column {
    /// A column that can have any value that fits.
    pub fn new(name: impl Into<String>, ty: Type, nullable: bool) -> Self {
        let (min, max) = Column::widest(ty);
        Column { name: name.into(), ty, nullable, min, max }
    }

    /// What `min` and `max` are if nothing is known about the values.
    pub fn widest(ty: Type) -> (i64, i64) {
        let stored = ty.stored();
        if ty.is_float() { (-stored.infinity(), stored.infinity() + 1) } else { (stored.min(), stored.max()) }
    }

    /// Also about the order of floats, unlike the bounds of an expression.
    pub fn bounds(&self) -> Bounds {
        let known = Exact::from(Bounds::new(self.min, self.max));
        // Dates and timestamps can also be infinite.
        let range = if matches!(self.ty, Type::Date | Type::Timestamp | Type::TimestampNs) { known.within(Bounds::ANY) } else { known.within(self.ty.limits()) };
        Bounds { nullable: self.nullable, ..range }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    /// The table never has more rows than this. For everything that would give wrong results if it had: whether counts fit in
    /// 32 bits and sums in 64, and the bounds of both.
    pub most_rows: usize,
    /// About how many there are, which can be far off. Only for choosing what's probably faster.
    pub estimated_rows: usize,
    pub columns: Vec<Column>,
    pub unsupported: Vec<UnsupportedColumn>,
}

impl Schema {
    /// Columns with these names and types, about which nothing else is known yet.
    pub fn unknown(columns: impl Iterator<Item = (String, Type)>) -> Schema {
        // A larger number could rule out plans that are possible.
        let rows = u32::MAX as usize;
        Schema { most_rows: rows, estimated_rows: rows, columns: columns.map(|(name, ty)| Column::new(name, ty, true)).collect(), unsupported: vec![] }
    }
}

/// A column that exists, but can't be used.
#[derive(Clone, Debug, PartialEq)]
pub struct UnsupportedColumn {
    pub name: String,
    /// Continues a sentence after the name.
    pub reason: String,
}

/// A chain of operators, from the table to the result: scan, filter, aggregate, filter, window, filter, sort, limit,
/// project. Most of them are optional. Expressions refer to the columns of the operator's input.
#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    Scan { origin: Origin, schema: Schema },
    /// Combines the rows of several tables. Its columns are those of the first input, then those of the second one, and so on,
    /// wherever these are in the tree. Conditions on its rows are part of the tree, and never in a filter after it.
    Join { inputs: Vec<JoinInput>, tree: JoinTree },
    /// Keeps the rows for which the predicate is true, so neither false nor null.
    Filter { input: Box<Plan>, predicate: Expr },
    /// Makes a row for each distinct combination of the keys, or a single one if there are no keys.
    /// Its columns are the keys, and then the aggregates.
    ///
    /// If there are some `sets`, it does that once for each of them, only with the keys whose numbers are in there. The others are null then,
    /// and after the keys comes one more column that says which ones these are, see [`missing_keys`].
    Aggregate { input: Box<Plan>, keys: Vec<Expr>, sets: Vec<KeySet>, aggregates: Vec<Aggregate> },
    /// Adds the values of window functions to its rows, which are sorted by some keys for that. Its columns are the ones that are kept of the
    /// input, and then the functions.
    Window { input: Box<Plan>, kept: Vec<Expr>, keys: Vec<SortKey>, functions: Vec<WindowFunction> },
    /// With `first_of_each`, some rows can already be left out, but don't have to be.
    Sort { input: Box<Plan>, keys: Vec<SortKey>, first_of_each: Option<FirstOfKeys> },
    /// Skips `offset` rows, and keeps at most `rows` of the others. If the input is sorted, the first ones.
    Limit { input: Box<Plan>, offset: usize, rows: Option<usize> },
    Project { input: Box<Plan>, columns: Vec<Expr> },
}

/// The numbers of the keys that rows are grouped by.
pub type KeySet = BTreeSet<usize>;

/// What the column after the keys has in the groups of a set, given how many keys there are: a number with a bit for each of them, which is 1 if
/// the set doesn't have it. The last key has the lowest bit.
pub fn missing_keys(keys: usize, set: &KeySet) -> Expr {
    let bits = (0..keys).fold(0, |bits, key| bits << 1 | !set.contains(&key) as i64);
    Expr::constant(bits, type_of_missing_keys(keys))
}

pub fn type_of_missing_keys(keys: usize) -> Type {
    if keys < 32 { Type::Int32 } else { Type::Int64 }
}

/// How many columns come before the aggregates of a [`Plan::Aggregate`].
pub fn columns_of_keys(keys: &[Expr], sets: &[KeySet]) -> usize {
    keys.len() + !sets.is_empty() as usize
}

/// For each combination of values that this many of the first sort keys have, only this many of the first rows are needed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirstOfKeys {
    pub keys: usize,
    pub rows: usize,
}

/// A value for each row that also depends on others: those of its partition, which have the same values in this many of the first keys.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowFunction {
    pub partition: usize,
    /// Rows have the same place in the order if that many of the first keys are the same.
    pub order: usize,
    pub value: WindowValue,
}

#[derive(Clone, Debug, PartialEq)]
pub enum WindowValue {
    RowNumber,
    /// The number of rows before the first one with the same place, plus 1.
    Rank,
    /// The number of different places up to this one.
    DenseRank,
    /// Which part of the others comes before a row, as a float from 0 to 1.
    PercentRank,
    /// Which part of the rows comes before a row or has the same place.
    CumeDist,
    /// The number of its part, if the rows are split into this many parts of about the same size.
    Ntile(i64),
    /// The value of the row that comes this many rows before, or the other one if there's no such row. Null if the number is.
    Before { value: Expr, rows: Expr, otherwise: Expr, ignores_nulls: bool },
    /// The value of one of the rows of the frame.
    Of { place: WindowPlace, value: Expr, frame: Frame, ignores_nulls: bool },
    /// Of all rows of the frame.
    Aggregate(Aggregate, Frame),
}

#[derive(Clone, Debug, PartialEq)]
pub enum WindowPlace {
    First,
    Last,
    /// Counted from 1. Null if there are fewer rows.
    Nth(Expr),
}

/// The rows of a partition that a window function is about, which can be other ones for each row.
#[derive(Clone, Debug, PartialEq)]
pub struct Frame {
    pub units: FrameUnits,
    pub start: FrameEnd,
    pub end: FrameEnd,
    pub excluded: Excluded,
}

/// Which rows don't count, although they are between both ends of a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Excluded {
    Nothing,
    CurrentRow,
    /// All rows with the same place in the order.
    Group,
    /// The same without the current row.
    Ties,
}

impl Excluded {
    /// How many parts are left of a frame at most.
    pub fn parts(self) -> usize {
        match self {
            Excluded::Nothing => 1,
            Excluded::CurrentRow | Excluded::Group => 2,
            Excluded::Ties => 3,
        }
    }
}

/// What a frame goes by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameUnits {
    Rows,
    /// All rows with the same place belong together.
    Range,
    /// The same, and offsets count these groups.
    Groups,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FrameEnd {
    /// The start or the end of the partition.
    Unbounded,
    /// This many rows or groups after the current one, or before it if it's negative.
    Offset(i64),
    /// Where the values of the key reach a limit.
    Limit(Box<FrameLimit>),
}

/// An end of a frame that depends on the value of the key, and not on how many rows there are.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameLimit {
    /// A number that grows along these rows: those with the same values in this many of the first keys.
    pub key: Expr,
    pub among: usize,
    /// The end is before the first row whose number is at least this, or if it's `is_after`, before the first one whose number is larger.
    pub limit: Expr,
    pub is_after: bool,
    /// Whether the current row can't be on the other side of it.
    pub has_current_row: bool,
}

impl Frame {
    /// All rows of the partition.
    pub const WHOLE: Frame = Frame { units: FrameUnits::Range, start: FrameEnd::Unbounded, end: FrameEnd::Unbounded, excluded: Excluded::Nothing };

    /// Whether the current row is always one of them.
    pub fn has_current_row(&self) -> bool {
        let is_beyond = |end: &FrameEnd| matches!(end, FrameEnd::Limit(limit) if !limit.has_current_row);
        !matches!(self.start, FrameEnd::Offset(1..)) && !matches!(self.end, FrameEnd::Offset(..=-1)) && !is_beyond(&self.start) && !is_beyond(&self.end) && matches!(self.excluded, Excluded::Nothing | Excluded::Ties)
    }

    /// What its limits are about.
    pub fn exprs(&self) -> impl Iterator<Item = &Expr> {
        [&self.start, &self.end].into_iter().flat_map(|end| if let FrameEnd::Limit(limit) = end { vec![&limit.key, &limit.limit] } else { vec![] })
    }

    fn map(&self, change: &dyn Fn(&Expr) -> Expr) -> Frame {
        let [start, end] = [&self.start, &self.end].map(|end| match end {
            FrameEnd::Limit(limit) => FrameEnd::Limit(Box::new(FrameLimit { key: change(&limit.key), limit: change(&limit.limit), ..**limit })),
            end => end.clone(),
        });
        Frame { start, end, ..*self }
    }
}

impl WindowFunction {
    pub fn ty(&self) -> Type {
        match &self.value {
            WindowValue::PercentRank | WindowValue::CumeDist => Type::Float64,
            WindowValue::Before { value, .. } | WindowValue::Of { value, .. } => value.ty,
            WindowValue::Aggregate(aggregate, _) => aggregate.ty(),
            _ => Type::Int64,
        }
    }

    /// What it's calculated from.
    pub fn exprs(&self) -> Vec<&Expr> {
        match &self.value {
            WindowValue::Before { value, rows, otherwise, .. } => vec![value, rows, otherwise],
            WindowValue::Of { value, place, frame, .. } => {
                let number = if let WindowPlace::Nth(number) = place { Some(number) } else { None };
                [value].into_iter().chain(number).chain(frame.exprs()).collect()
            }
            WindowValue::Aggregate(aggregate, frame) => aggregate.exprs().into_iter().chain(frame.exprs()).collect(),
            _ => vec![],
        }
    }

    /// The same about something else.
    pub fn map(&self, change: &dyn Fn(&Expr) -> Expr) -> WindowFunction {
        let value = match &self.value {
            WindowValue::Before { value, rows, otherwise, ignores_nulls } => {
                WindowValue::Before { value: change(value), rows: change(rows), otherwise: change(otherwise), ignores_nulls: *ignores_nulls }
            }
            WindowValue::Of { place, value, frame, ignores_nulls } => {
                let place = if let WindowPlace::Nth(number) = place { WindowPlace::Nth(change(number)) } else { place.clone() };
                WindowValue::Of { place, value: change(value), frame: frame.map(change), ignores_nulls: *ignores_nulls }
            }
            WindowValue::Aggregate(aggregate, frame) => WindowValue::Aggregate(aggregate.map(change), frame.map(change)),
            value => value.clone(),
        };
        WindowFunction { value, ..self.clone() }
    }
}

/// Something that has columns in a join.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinInput {
    /// Each of these is in the tree once. With `keeps_order`, the result has to have the rows in the order of this table, because something after the
    /// join goes by it. Then all others have at most one match for each of its rows.
    Table { origin: Origin, schema: Schema, keeps_order: bool },
    /// A column that's true if there's a row of a table, given the number of its input, and false if an outer join found no match for
    /// it. For values of a table that wouldn't be null otherwise, such as constants of a subquery. It isn't in the tree.
    Present(usize),
    /// The column of a [`JoinKind::Mark`] or [`JoinKind::In`], which has the number of this input.
    Match,
}

impl JoinInput {
    /// How many columns it has.
    pub fn width(&self) -> usize {
        if let JoinInput::Table { schema, .. } = self { schema.columns.len() } else { 1 }
    }
}

/// How the tables of a query are joined. Conditions are about the columns of all inputs, but can only use those of the tables below.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinTree {
    /// The number of the input.
    Table(usize),
    /// Every combination of rows for which the condition is true, or all of them if there's none. With a single part, it's a filter.
    Inner { parts: Vec<JoinTree>, on: Option<Expr> },
    /// The rows of the left side, and what's known from the right one. Two rows match if the condition is true, so neither false nor
    /// null. Without one, all of them do.
    Other { kind: JoinKind, left: Box<JoinTree>, right: Box<JoinTree>, on: Option<Expr> },
}

/// A single row without columns.
impl Default for JoinTree {
    fn default() -> Self {
        JoinTree::Inner { parts: vec![], on: None }
    }
}

/// Which rows a join returns. If it's `Semi`, `Anti`, `Mark` or `In`, the columns of the right side can only be used in its condition.
#[derive(Clone, Debug, PartialEq)]
pub enum JoinKind {
    /// Each row with all of its matches, or with nulls in place of the right side if there's none.
    Left,
    /// The same, and also the rows of the right side without a match, with nulls in place of the left side.
    Full,
    /// Like `Left`, but a row with several matches is an error.
    Single,
    /// The rows with a match, each of them once.
    Semi,
    /// The rows without a match.
    Anti,
    /// All rows, each of them once. The column of this input says whether there's a match, and is never null.
    Mark(usize),
    /// The same for `x IN (SELECT y ...)`, with `x = y` as the value. The column is true if that's true for a match, and otherwise null
    /// if it's null for one. If there's no match, it's false.
    In(usize, Expr),
}

impl JoinTree {
    /// The inputs that are tables, in the order in which they come.
    pub fn tables(&self) -> Vec<usize> {
        match self {
            JoinTree::Table(input) => vec![*input],
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| part.tables()).collect(),
            JoinTree::Other { left, right, .. } => [left.tables(), right.tables()].concat(),
        }
    }

    /// The inputs that say whether there's a match.
    pub fn marks(&self) -> Vec<usize> {
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| part.marks()).collect(),
            JoinTree::Other { kind, left, right, .. } => {
                let own = if let JoinKind::Mark(input) | JoinKind::In(input, _) = kind { vec![*input] } else { vec![] };
                [left.marks(), right.marks(), own].concat()
            }
        }
    }

    /// The same tree where inputs and columns have other numbers.
    pub fn renumbered(self, input: &dyn Fn(usize) -> usize, column: &dyn Fn(usize) -> usize) -> JoinTree {
        let of = |expr: Expr| expr.map_columns(column);
        match self {
            JoinTree::Table(number) => JoinTree::Table(input(number)),
            JoinTree::Inner { parts, on } => JoinTree::Inner { parts: parts.into_iter().map(|part| part.renumbered(input, column)).collect(), on: on.map(of) },
            JoinTree::Other { kind, left, right, on } => {
                let kind = match kind {
                    JoinKind::Mark(number) => JoinKind::Mark(input(number)),
                    JoinKind::In(number, value) => JoinKind::In(input(number), of(value)),
                    kind => kind,
                };
                let [left, right] = [left, right].map(|side| Box::new(side.renumbered(input, column)));
                JoinTree::Other { kind, left, right, on: on.map(of) }
            }
        }
    }

    /// The conditions of all joins, and the values of `IN`.
    pub fn exprs(&self) -> Vec<&Expr> {
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, on } => parts.iter().flat_map(|part| part.exprs()).chain(on).collect(),
            JoinTree::Other { kind, left, right, on } => {
                let value = if let JoinKind::In(_, value) = kind { Some(value) } else { None };
                [left.exprs(), right.exprs(), on.iter().chain(value).collect()].concat()
            }
        }
    }

    /// Only the rows for which this is true as well.
    pub fn filtered(self, condition: Expr) -> JoinTree {
        let (parts, on) = if let JoinTree::Inner { parts, on } = self { (parts, on) } else { (vec![self], None) };
        JoinTree::Inner { parts, on: on.into_iter().chain([condition]).reduce(Expr::and) }
    }
}

impl Plan {
    /// Where the chain starts.
    pub fn source(&self) -> &Plan {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => self,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.source(),
        }
    }

    pub fn source_mut(&mut self) -> &mut Plan {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => self,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.source_mut(),
        }
    }

    /// Whether what comes after it is about other columns than those of its input.
    pub fn has_own_columns(&self) -> bool {
        matches!(self, Plan::Aggregate { .. } | Plan::Window { .. } | Plan::Project { .. })
    }

    /// Whether it only filters a table and calculates something for each row.
    pub fn is_about_table(&self) -> bool {
        match self {
            Plan::Scan { .. } => true,
            Plan::Filter { input, .. } | Plan::Project { input, .. } => input.is_about_table(),
            _ => false,
        }
    }

    /// What the rows of the table have to pass, if that's not up to a join.
    pub fn table_filter(&self) -> Option<&Expr> {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => None,
            Plan::Filter { input, predicate } if matches!(**input, Plan::Scan { .. }) => Some(predicate),
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.table_filter(),
        }
    }

    /// The same with a filter.
    pub fn filtered(self, predicate: Option<Expr>) -> Plan {
        match (self, predicate) {
            (Plan::Join { inputs, tree }, Some(predicate)) => Plan::Join { inputs, tree: tree.filtered(predicate) },
            (input, Some(predicate)) => Plan::Filter { input: Box::new(input), predicate },
            (input, None) => input,
        }
    }

    /// Where the rows of its tables come from, and what these are like.
    pub fn tables(&self) -> Vec<(&Origin, &Schema)> {
        match self.source() {
            Plan::Scan { origin, schema } => vec![(origin, schema)],
            Plan::Join { inputs, .. } => inputs.iter().filter_map(|input| if let JoinInput::Table { origin, schema, .. } = input { Some((origin, schema)) } else { None }).collect(),
            _ => unreachable!("it starts with tables"),
        }
    }

    /// The numbers of these among the inputs of the join, if there is one.
    pub fn numbers_of_tables(&self) -> Vec<usize> {
        match self.source() {
            Plan::Join { inputs, .. } => inputs.iter().enumerate().filter(|(_, input)| matches!(input, JoinInput::Table { .. })).map(|(number, _)| number).collect(),
            _ => vec![0],
        }
    }

    pub fn tables_mut(&mut self) -> Vec<(&mut Origin, &mut Schema)> {
        match self.source_mut() {
            Plan::Scan { origin, schema } => vec![(origin, schema)],
            Plan::Join { inputs, .. } => {
                inputs.iter_mut().filter_map(|input| if let JoinInput::Table { origin, schema, .. } = input { Some((origin, schema)) } else { None }).collect()
            }
            _ => unreachable!("it starts with tables"),
        }
    }

    /// The expressions of all operators, including the conditions of joins.
    pub fn exprs(&self) -> Vec<&Expr> {
        let below = match self {
            Plan::Scan { .. } | Plan::Join { .. } => vec![],
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.exprs(),
        };
        [self.own_exprs(), below].concat()
    }

    /// The same without those of the operators below.
    pub fn own_exprs(&self) -> Vec<&Expr> {
        match self {
            Plan::Scan { .. } | Plan::Limit { .. } => vec![],
            Plan::Join { tree, .. } => tree.exprs(),
            Plan::Filter { predicate, .. } => vec![predicate],
            Plan::Aggregate { keys, aggregates, .. } => keys.iter().chain(aggregates.iter().flat_map(Aggregate::exprs)).collect(),
            Plan::Window { kept, keys, functions, .. } => kept.iter().chain(keys.iter().map(|key| &key.expr)).chain(functions.iter().flat_map(WindowFunction::exprs)).collect(),
            Plan::Sort { keys, .. } => keys.iter().map(|key| &key.expr).collect(),
            Plan::Project { columns, .. } => columns.iter().collect(),
        }
    }

    /// The strings in the query that can be part of its result.
    pub fn constant_texts(&self) -> Vec<ConstantText> {
        let (input, exprs) = match self {
            Plan::Project { input, columns } => (input, columns.iter().collect()),
            // Keys that are the same in all groups aren't copied.
            Plan::Aggregate { input, keys, .. } => (input, keys.iter().collect()),
            Plan::Window { input, .. } => (input, self.own_exprs()),
            Plan::Filter { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => (input, vec![]),
            Plan::Scan { .. } | Plan::Join { .. } => return vec![],
        };
        let texts = exprs.into_iter().flat_map(|expr| expr.find(|part| matches!(part.kind, ExprKind::Text(_))));
        let texts = texts.filter_map(|text| if let ExprKind::Text(text) = &text.kind { Some(text.clone()) } else { None });
        texts.chain(input.constant_texts()).collect()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
    pub nulls_first: bool,
}

impl SortKey {
    /// The same order by something else.
    pub fn map(&self, change: impl Fn(&Expr) -> Expr) -> SortKey {
        SortKey { expr: change(&self.expr), ..self.clone() }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Expr {
    pub ty: Type,
    pub kind: ExprKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprKind {
    /// By its number in the input. If it's text, this stands for the first of its two numbers wherever it's not
    /// just part of a [`TextFunction`].
    Column(usize),
    /// The second number of a column with text, or of another function of one that is text again.
    Rest(Box<Expr>),
    /// Of the same. For everything else that is text, see [`Expr::of_text`].
    OfText { function: TextFunction, value: Box<Expr> },
    /// The value that a text stands for. Fails if `error` is neither 0 nor null, and then it's the address of what's wrong, even if the value
    /// is null. See [`Expr::parsed`].
    Parsed { value: Box<Expr>, error: Box<Expr> },
    Constant(i64),
    /// A constant that is text. As for a column, this also stands for the first of its two numbers.
    Text(ConstantText),
    /// The text of all of these, one right after the other. What isn't text looks as it does in a result. Null if one of them is.
    Concat(Vec<Expr>),
    /// Of several values, of which the first ones are text and all others whole numbers. If some of them are constants, it can be an `OfText` instead,
    /// see [`Expr::of_row`].
    OfRow { function: RowFunction, values: Vec<Expr> },
    /// A number for the row of the table, which is larger for each row that comes later. The build of a query adds this where the order of the table matters.
    /// See [`GroupState::place`](crate::GroupState::place).
    Place,
    /// The constant that isn't there, of any type.
    Null,
    /// A value that isn't known yet: the one of a subquery that has to run first. While a subquery is looked at, it's also one from
    /// the query around it. Nothing with this in it can run.
    Unknown,
    /// The first value where the condition is true, and otherwise the second one, also where it's null. Only what's picked
    /// can fail. If it's text, both of its numbers are picked on their own.
    Case { condition: Box<Expr>, then: Box<Expr>, otherwise: Box<Expr> },
    /// The larger or the smaller one of two values that aren't text. If one of them is null, it's the other one.
    Extreme { largest: bool, left: Box<Expr>, right: Box<Expr> },
    /// Calculates with the numbers that stand for the values, so both sides of a sum have the same
    /// scale. Null if either side is. Fails if the type can't have the result.
    Arithmetic { op: Arithmetic, left: Box<Expr>, right: Box<Expr> },
    /// The same number as a value of another type. Fails if that type can't have it.
    Cast(Box<Expr>),
    /// Of a date. Fails if the result is one that doesn't exist.
    OfDate { function: DateFunction, value: Box<Expr> },
    /// A number without its sign. Fails if the type can't have it, which is only possible for the smallest integer.
    Abs(Box<Expr>),
    /// Of two floats that have its type.
    FloatArithmetic { op: Arithmetic, left: Box<Expr>, right: Box<Expr> },
    /// Of one of them.
    OfFloat { function: FloatFunction, value: Box<Expr> },
    /// The closest value of another type, where at least one of the two is a float. See [`converted`].
    Convert(Box<Expr>),
    /// An integer that compares to others of its kind like the float does. Both kinds of zero are the same, and
    /// so are all NaNs, which are larger than everything else.
    FloatOrder(Box<Expr>),
    /// The float with this order, without a sign if it's zero or NaN.
    FromFloatOrder(Box<Expr>),
    /// Of numbers with the same scale, or of two columns with text. Null if either side is.
    Compare { op: Comparison, left: Box<Expr>, right: Box<Expr> },
    /// Whether the value is one of these, which are sorted. Null if it's null.
    In { value: Box<Expr>, list: Vec<i64> },
    /// False if either side is, even if the other one is null.
    And(Box<Expr>, Box<Expr>),
    /// True if either side is, even if the other one is null.
    Or(Box<Expr>, Box<Expr>),
    /// Null if the value is.
    Not(Box<Expr>),
    IsNull(Box<Expr>),
}

impl Expr {
    pub fn column(number: usize, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Column(number) }
    }

    pub fn constant(value: i64, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Constant(value) }
    }

    pub fn text(text: &[u8]) -> Expr {
        Expr { ty: Type::Text, kind: ExprKind::Text(ConstantText::new(text)) }
    }

    /// See [`ExprKind::Place`].
    pub fn place() -> Expr {
        Expr { ty: Type::Int64, kind: ExprKind::Place }
    }

    pub fn null(ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Null }
    }

    pub fn unknown(ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Unknown }
    }

    /// Both values have the same type.
    pub fn case(condition: Expr, then: Expr, otherwise: Expr) -> Expr {
        Expr { ty: then.ty, kind: ExprKind::Case { condition: Box::new(condition), then: Box::new(then), otherwise: Box::new(otherwise) } }
    }

    /// If it's a `CASE`, this does something with each of its values instead. The same goes for text that may turn out to be wrong.
    fn for_each_case(self, change: &dyn Fn(Expr) -> Expr) -> Expr {
        match self.kind {
            ExprKind::Parsed { value, error } if value.ty.is_text() => {
                let value = value.for_each_case(change);
                Expr { ty: value.ty, kind: ExprKind::Parsed { value: Box::new(value), error } }
            }
            ExprKind::Case { condition, then, otherwise } => Expr::case(*condition, then.for_each_case(change), otherwise.for_each_case(change)),
            _ => change(self),
        }
    }

    /// One that is true or false.
    pub fn boolean(kind: ExprKind) -> Expr {
        Expr { ty: Type::Boolean, kind }
    }

    pub fn float_order(self) -> Expr {
        let ty = if self.ty == Type::Float32 { Type::Int32 } else { Type::Int64 };
        match self.kind {
            ExprKind::Constant(bits) => Expr::constant(float_order(bits, ty.stored()), ty),
            _ => Expr { ty, kind: ExprKind::FloatOrder(Box::new(self)) },
        }
    }

    /// `ty` is the one of the float.
    pub fn from_float_order(self, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::FromFloatOrder(Box::new(self)) }
    }

    /// A number with the same order: the order of a float, or anything else as it is.
    pub fn ordered(self) -> Expr {
        if self.ty.is_float() { self.float_order() } else { self }
    }

    pub fn rest(self) -> Expr {
        self.for_each_case(&|text| match text.kind {
            ExprKind::Null => Expr::null(Type::Int64),
            _ => Expr { ty: Type::Int64, kind: ExprKind::Rest(Box::new(text)) },
        })
    }

    /// A function of anything that is text. In the result, all functions are about a column, or about another function of one,
    /// because these are calculated while reading it.
    pub fn of_text(function: TextFunction, value: Expr) -> Expr {
        let ty = function.ty();
        value.for_each_case(&|text| match text.kind {
            ExprKind::Null => Expr::null(ty),
            ExprKind::Text(text) if let TextFunction::Json(function) = &function => match function.apply(text.bytes()) {
                Found::Nothing => Expr::null(ty),
                Found::Text(found) => Expr { ty, ..Expr::text(&found) },
                Found::Number(number) => Expr::constant(number, ty),
                Found::Wrong(_) => Expr::constant(0, ty),
            },
            // Both paths together only take one kernel.
            ExprKind::OfText { function: TextFunction::Json(first), value } if first.ty() == Type::Json && let TextFunction::Json(function) = &function => {
                Expr { ty, kind: ExprKind::OfText { function: TextFunction::Json(first.then(function)), value } }
            }
            ExprKind::Text(text) if ty == Type::Text => Expr::text(&function.apply_text(text.bytes())),
            ExprKind::Text(text) => Expr::constant(function.apply(text.bytes()), ty),
            _ => Expr { ty, kind: ExprKind::OfText { function: function.clone(), value: Box::new(text) } },
        })
    }

    /// The second number of what a function makes of a text, if it isn't text itself. It says whether something is wrong, see [`TextFunction::Parse`]
    /// and [`TextFunction::Json`].
    fn second_of_text(function: TextFunction, text: Expr) -> Expr {
        let number = |number: u64| Expr::constant(number as i64, Type::Int64);
        text.for_each_case(&|text| match (&text.kind, &function) {
            (ExprKind::Null, _) => Expr::null(Type::Int64),
            (ExprKind::Text(text), TextFunction::Json(function)) => match function.apply(text.bytes()) {
                Found::Nothing => number(json_values::MISSING),
                Found::Text(found) => Expr::text(&found).rest(),
                Found::Number(_) => number(0),
                Found::Wrong(error) => Expr::text(&error).rest(),
            },
            (ExprKind::Text(text), TextFunction::Parse { ty, explains }) => match parse_text(text.bytes(), *ty) {
                Some(_) => number(0),
                None if !explains => number(1),
                // This is always long enough to have an address.
                None => Expr::text(&unreadable(text.bytes(), *ty)).rest(),
            },
            _ => Expr::of_text(function.clone(), text).rest(),
        })
    }

    /// What a function finds in JSON. Null if there's nothing. If it's a cast, it fails for values that can't be converted.
    pub fn json(function: JsonFunction, value: Expr) -> Expr {
        Expr::of_json(function, value, false)
    }

    /// The same, but also null for what can't be converted.
    pub fn json_or_null(function: JsonFunction, value: Expr) -> Expr {
        Expr::of_json(function, value, true)
    }

    fn of_json(function: JsonFunction, value: Expr, or_null: bool) -> Expr {
        let (value, function) = match value.as_json() {
            Some((first, value)) if first.ty() == Type::Json => (value.clone(), first.then(&function)),
            _ => (value, function),
        };
        let ty = function.ty();
        let of_text = TextFunction::Json(function);
        value.for_each_case(&|json| {
            if let (ExprKind::Text(text), TextFunction::Json(function)) = (&json.kind, &of_text) {
                return match function.apply(text.bytes()) {
                    Found::Wrong(error) if !or_null => {
                        let error = Expr::text(&error).rest();
                        Expr { ty, kind: ExprKind::Parsed { value: Box::new(Expr::constant(0, ty)), error: Box::new(error) } }
                    }
                    Found::Wrong(_) => Expr::null(ty),
                    _ => Expr::of_text(of_text.clone(), json),
                };
            }
            let found = Expr::of_text(of_text.clone(), json);
            if found.kind == ExprKind::Null {
                return found;
            }
            // It says what's wrong, if anything is.
            let second = found.clone().rest();
            let is = |op, number: u64| Expr::compare(op, second.clone(), Expr::constant(number as i64, Type::Int64));
            if or_null && of_text.has_errors() {
                return Expr::case(is(Comparison::Eq, 0), found, Expr::null(ty));
            }
            let there = is(Comparison::Ne, json_values::MISSING);
            let found = if of_text.has_errors() { Expr { ty, kind: ExprKind::Parsed { value: Box::new(found), error: Box::new(second) } } } else { found };
            Expr::case(there, found, Expr::null(ty))
        })
    }

    /// If that made it: the function, and what it's about.
    fn as_json(&self) -> Option<(&JsonFunction, &Expr)> {
        let ExprKind::Case { condition, then, otherwise } = &self.kind else { return None };
        let ExprKind::OfText { function: TextFunction::Json(function), value } = &then.kind else { return None };
        let is_there = matches!(&condition.kind, ExprKind::Compare { op: Comparison::Ne, left, .. } if matches!(&left.kind, ExprKind::Rest(found) if found == then));
        (is_there && otherwise.kind == ExprKind::Null).then_some((function, value))
    }

    /// If that made it: the function, and what it's about.
    fn as_second_of_text(&self) -> Option<(&TextFunction, &Expr)> {
        let ExprKind::Rest(of) = &self.kind else { return None };
        match &of.kind {
            ExprKind::OfText { function: function @ (TextFunction::Parse { .. } | TextFunction::Json(_)), value } => Some((function, value)),
            _ => None,
        }
    }

    /// The same text as another type that is stored like this.
    pub fn as_text(self, ty: Type) -> Expr {
        self.for_each_case(&|text| Expr { ty, ..text })
    }

    /// The value that a text stands for, as another type. Fails if it doesn't stand for one.
    pub fn parsed(text: Expr, ty: Type) -> Expr {
        let error = Expr::parse_error(text.clone(), ty, true);
        Expr { ty, kind: ExprKind::Parsed { value: Box::new(Expr::parsed_value(text, ty, true)), error: Box::new(error) } }
    }

    /// Any value if it doesn't.
    fn parsed_value(text: Expr, ty: Type, explains: bool) -> Expr {
        // JSON stays as it is, so it's only checked.
        if ty == Type::Json { text.as_text(ty) } else { Expr::of_text(TextFunction::Parse { ty, explains }, text) }
    }

    /// The same, but null instead of a failure.
    pub fn parsed_or_null(text: Expr, ty: Type) -> Expr {
        Expr::case(Expr::can_be_parsed(text.clone(), ty), Expr::parsed_value(text, ty, false), Expr::null(ty))
    }

    /// Whether a text stands for a value of this type.
    pub fn can_be_parsed(text: Expr, ty: Type) -> Expr {
        Expr::compare(Comparison::Eq, Expr::parse_error(text, ty, false), Expr::constant(0, Type::Int64))
    }

    /// 0 if a text stands for a value of this type, and otherwise the address of an error, or any other number if nobody reads that.
    fn parse_error(text: Expr, ty: Type, explains: bool) -> Expr {
        Expr::second_of_text(TextFunction::Parse { ty, explains }, text)
    }

    /// Puts constants next to each other together, and leaves out what makes no difference.
    pub fn concat(parts: Vec<Expr>) -> Expr {
        let mut all: Vec<Expr> = vec![];
        for part in parts {
            let part = match part.kind {
                ExprKind::Null => return Expr::null(Type::Text),
                ExprKind::Constant(number) if !part.ty.is_text() => Expr::text(printed(number, part.ty).as_bytes()),
                _ => part,
            };
            match (part.kind, all.last_mut().map(|last| &mut last.kind)) {
                (ExprKind::Concat(parts), _) => all.extend(parts),
                (ExprKind::Text(text), _) if text.bytes().is_empty() => {}
                (ExprKind::Text(text), Some(ExprKind::Text(last))) => *last = ConstantText::new(&[last.bytes(), text.bytes()].concat()),
                (kind, _) => all.push(Expr { ty: part.ty, kind }),
            }
        }
        match &all[..] {
            [] => Expr::text(b""),
            [only] if only.ty.is_text() => only.clone().as_text(Type::Text),
            _ => Expr { ty: Type::Text, kind: ExprKind::Concat(all) },
        }
    }

    /// A function of several values, or a simpler one if only a single text isn't a constant.
    pub fn of_row(function: RowFunction, mut values: Vec<Expr>) -> Expr {
        let ty = function.ty();
        if function.ignores_nulls() {
            values.retain(|value| value.kind != ExprKind::Null);
            match &values[..] {
                [] => return Expr::null(ty),
                [only] => return only.clone(),
                _ => {}
            }
        } else if values.iter().any(|value| value.kind == ExprKind::Null) {
            return Expr::null(ty);
        }
        let (texts, numbers) = values.split_at(function.texts());
        let texts: Vec<Option<&[u8]>> = texts.iter().map(|value| if let ExprKind::Text(text) = &value.kind { Some(text.bytes()) } else { None }).collect();
        let numbers: Option<Vec<i64>> = numbers.iter().map(|value| if let ExprKind::Constant(number) = value.kind { Some(number) } else { None }).collect();
        if let (Some(texts), Some(numbers)) = (texts.iter().copied().collect::<Option<Vec<&[u8]>>>(), &numbers) {
            return if ty == Type::Text { Expr::text(&function.apply_text(&texts, numbers)) } else { Expr::constant(function.apply(&texts), ty) };
        }
        match numbers.and_then(|numbers| function.with_constants(&texts[1..], &numbers)) {
            Some(function) => Expr::of_text(function, values.swap_remove(0)),
            None => Expr { ty, kind: ExprKind::OfRow { function, values } },
        }
    }

    /// The larger or the smaller one of two values with the same type. Null doesn't count.
    pub fn extreme(largest: bool, left: Expr, right: Expr) -> Expr {
        let ty = left.ty;
        match (&left.kind, &right.kind) {
            (ExprKind::Null, _) => right,
            (_, ExprKind::Null) => left,
            _ if ty.is_text() => Expr { ty, ..Expr::of_row(RowFunction::Extreme { largest }, vec![left, right]) },
            _ => Expr { ty, kind: ExprKind::Extreme { largest, left: Box::new(left), right: Box::new(right) } },
        }
    }

    pub fn compare(op: Comparison, left: Expr, right: Expr) -> Expr {
        Expr::boolean(ExprKind::Compare { op, left: Box::new(left), right: Box::new(right) })
    }

    /// The same for text. Comparing it with a constant is a function of it.
    pub fn compare_texts(op: Comparison, left: Expr, right: Expr) -> Expr {
        // Whether one of them can't be converted has nothing to do with the other one.
        let (left, right) = match (left.kind, right.kind) {
            (ExprKind::Parsed { value, error }, right_kind) => {
                let compared = Expr::compare_texts(op, *value, Expr { ty: right.ty, kind: right_kind });
                return Expr::boolean(ExprKind::Parsed { value: Box::new(compared), error });
            }
            (left_kind, ExprKind::Parsed { value, error }) => {
                let compared = Expr::compare_texts(op, Expr { ty: left.ty, kind: left_kind }, *value);
                return Expr::boolean(ExprKind::Parsed { value: Box::new(compared), error });
            }
            (left_kind, right_kind) => (Expr { ty: left.ty, kind: left_kind }, Expr { ty: right.ty, kind: right_kind }),
        };
        left.for_each_case(&|left| {
            right.clone().for_each_case(&|right| match (&left.kind, &right.kind) {
                (ExprKind::Null, _) | (_, ExprKind::Null) => Expr::null(Type::Boolean),
                (_, ExprKind::Text(text)) => against_text(op, left.clone(), text.bytes()),
                (ExprKind::Text(text), _) => against_text(op.swapped(), right, text.bytes()),
                _ => Expr::compare(op, left.clone(), right),
            })
        })
    }

    pub fn arithmetic(op: Arithmetic, left: Expr, right: Expr, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Arithmetic { op, left: Box::new(left), right: Box::new(right) } }
    }

    pub fn cast(self, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Cast(Box::new(self)) }
    }

    pub fn of_date(function: DateFunction, value: Expr) -> Expr {
        let ty = if function.is_date() { Type::Date } else { Type::Int64 };
        Expr { ty, kind: ExprKind::OfDate { function, value: Box::new(value) } }
    }

    pub fn float_arithmetic(op: Arithmetic, left: Expr, right: Expr) -> Expr {
        Expr { ty: left.ty, kind: ExprKind::FloatArithmetic { op, left: Box::new(left), right: Box::new(right) } }
    }

    pub fn abs(self) -> Expr {
        Expr { ty: self.ty, kind: ExprKind::Abs(Box::new(self)) }
    }

    pub fn of_float(function: FloatFunction, value: Expr) -> Expr {
        Expr { ty: value.ty, kind: ExprKind::OfFloat { function, value: Box::new(value) } }
    }

    pub fn convert(self, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Convert(Box::new(self)) }
    }

    pub fn and(self, other: Expr) -> Expr {
        Expr::boolean(ExprKind::And(Box::new(self), Box::new(other)))
    }

    pub fn or(self, other: Expr) -> Expr {
        Expr::boolean(ExprKind::Or(Box::new(self), Box::new(other)))
    }

    pub fn negated(self) -> Expr {
        Expr::boolean(ExprKind::Not(Box::new(self)))
    }

    pub fn is_null(self) -> Expr {
        match self.kind {
            ExprKind::Null => return Expr::constant(1, Type::Boolean),
            ExprKind::Constant(_) | ExprKind::Text(_) => return Expr::constant(0, Type::Boolean),
            _ => {}
        }
        Expr::boolean(ExprKind::IsNull(Box::new(self)))
    }

    /// The expressions that it's made of, one level down.
    pub fn parts(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::Column(_) | ExprKind::Constant(_) | ExprKind::Text(_) | ExprKind::Null | ExprKind::Unknown | ExprKind::Place => vec![],
            ExprKind::Concat(parts) | ExprKind::OfRow { values: parts, .. } => parts.iter().collect(),
            ExprKind::Case { condition, then, otherwise } => vec![condition, then, otherwise],
            ExprKind::Arithmetic { left, right, .. } | ExprKind::Compare { left, right, .. } | ExprKind::Extreme { left, right, .. } => vec![left, right],
            ExprKind::Parsed { value, error } => vec![value, error],
            ExprKind::And(left, right) | ExprKind::Or(left, right) => vec![left, right],
            ExprKind::FloatArithmetic { left, right, .. } => vec![left, right],
            ExprKind::Convert(value) | ExprKind::OfDate { value, .. } | ExprKind::Abs(value) | ExprKind::OfFloat { value, .. } => vec![value],
            ExprKind::Cast(value) | ExprKind::FloatOrder(value) | ExprKind::Not(value) | ExprKind::IsNull(value) => vec![value],
            ExprKind::In { value, .. } | ExprKind::FromFloatOrder(value) | ExprKind::Rest(value) | ExprKind::OfText { value, .. } => vec![value],
        }
    }

    /// The same expression with other parts.
    pub fn map_parts(&self, mut change: impl FnMut(&Expr) -> Expr) -> Expr {
        match &self.kind {
            ExprKind::Concat(parts) => return Expr::concat(parts.iter().map(change).collect()),
            ExprKind::OfRow { function, values } => return Expr { ty: self.ty, ..Expr::of_row(*function, values.iter().map(change).collect()) },
            ExprKind::Extreme { largest, left, right } => return Expr::extreme(*largest, change(left), change(right)),
            _ => {}
        }
        let mut change = |part: &Expr| Box::new(change(part));
        let kind = match &self.kind {
            ExprKind::Column(_) | ExprKind::Constant(_) | ExprKind::Text(_) | ExprKind::Null | ExprKind::Unknown | ExprKind::Place => self.kind.clone(),
            ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::Extreme { .. } => unreachable!("they are handled above"),
            ExprKind::Case { condition, then, otherwise } => {
                ExprKind::Case { condition: change(condition), then: change(then), otherwise: change(otherwise) }
            }
            ExprKind::Arithmetic { op, left, right } => ExprKind::Arithmetic { op: *op, left: change(left), right: change(right) },
            ExprKind::Compare { op, left, right } => ExprKind::Compare { op: *op, left: change(left), right: change(right) },
            ExprKind::And(left, right) => ExprKind::And(change(left), change(right)),
            ExprKind::Or(left, right) => ExprKind::Or(change(left), change(right)),
            ExprKind::Cast(value) => ExprKind::Cast(change(value)),
            ExprKind::FloatArithmetic { op, left, right } => ExprKind::FloatArithmetic { op: *op, left: change(left), right: change(right) },
            ExprKind::OfFloat { function, value } => ExprKind::OfFloat { function: *function, value: change(value) },
            ExprKind::Convert(value) => ExprKind::Convert(change(value)),
            ExprKind::Abs(value) => ExprKind::Abs(change(value)),
            ExprKind::OfDate { function, value } => ExprKind::OfDate { function: *function, value: change(value) },
            ExprKind::FloatOrder(value) => ExprKind::FloatOrder(change(value)),
            ExprKind::FromFloatOrder(value) => ExprKind::FromFloatOrder(change(value)),
            ExprKind::Rest(value) => ExprKind::Rest(change(value)),
            ExprKind::Parsed { value, error } => ExprKind::Parsed { value: change(value), error: change(error) },
            ExprKind::OfText { function, value } => ExprKind::OfText { function: function.clone(), value: change(value) },
            ExprKind::In { value, list } => ExprKind::In { value: change(value), list: list.clone() },
            ExprKind::Not(value) => ExprKind::Not(change(value)),
            ExprKind::IsNull(value) => ExprKind::IsNull(change(value)),
        };
        Expr { ty: self.ty, kind }
    }

    /// The same expression where columns have other numbers.
    pub fn map_columns(&self, number: &dyn Fn(usize) -> usize) -> Expr {
        match self.kind {
            ExprKind::Column(column) => Expr::column(number(column), self.ty),
            _ => self.map_parts(|part| part.map_columns(number)),
        }
    }

    /// The same expression where columns are replaced by others, which may be about something else.
    pub fn with_columns(&self, columns: &dyn Fn(usize) -> Expr) -> Expr {
        let part = |part: &Expr| part.with_columns(columns);
        match &self.kind {
            ExprKind::Column(number) => columns(*number),
            _ if let Some((function, value)) = self.as_json() => Expr::json(function.clone(), part(value)),
            // These have a simpler form for constants and for what a `CASE` picks.
            _ if let Some((function, text)) = self.as_second_of_text() => Expr::second_of_text(function.clone(), part(text)),
            ExprKind::Rest(value) => part(value).rest(),
            ExprKind::OfText { function, value } => Expr::of_text(function.clone(), part(value)),
            ExprKind::Compare { op, left, right } if left.ty.is_text() => Expr::compare_texts(*op, part(left), part(right)),
            ExprKind::FloatOrder(value) => part(value).float_order(),
            ExprKind::IsNull(value) => part(value).is_null(),
            _ => self.map_parts(part),
        }
    }

    /// What's known about the numbers that stand for its values, given the columns of its input. For columns with
    /// floats, `input` is about their order, so it only says something about [`ExprKind::FloatOrder`].
    pub fn bounds(&self, input: &dyn Fn(usize) -> Bounds) -> Bounds {
        let bounds: Vec<Bounds> = self.parts().iter().map(|part| part.bounds(input)).collect();
        let nullable = bounds.iter().any(|b| b.nullable);
        match &self.kind {
            ExprKind::Column(number) if self.ty.has_order() => input(*number),
            ExprKind::Column(number) => Bounds { nullable: input(*number).nullable, ..self.ty.limits() },
            ExprKind::Rest(_) | ExprKind::Concat(_) | ExprKind::FromFloatOrder(_) | ExprKind::Parsed { .. } => Bounds { nullable, ..self.ty.limits() },
            ExprKind::FloatArithmetic { .. } | ExprKind::OfFloat { .. } | ExprKind::Convert(_) => Bounds { nullable, ..self.ty.limits() },
            ExprKind::OfText { function, .. } => Bounds { nullable, ..function.bounds() },
            ExprKind::OfRow { function, .. } => {
                let nullable = if function.ignores_nulls() { bounds.iter().all(|b| b.nullable) } else { nullable };
                let limits = if *function == RowFunction::Position { Bounds::new(0, i32::MAX as i64) } else { self.ty.limits() };
                Bounds { nullable, ..limits }
            }
            ExprKind::Extreme { largest, .. } => extreme_bounds(*largest, self.ty, [bounds[0], bounds[1]]),
            ExprKind::Constant(value) => Bounds::constant(*value),
            ExprKind::Text(_) => self.ty.limits(),
            ExprKind::Null => Bounds::NULL,
            ExprKind::Place => Bounds::new(0, LAST_PLACE),
            ExprKind::Unknown => Bounds { nullable: true, ..self.ty.limits() },
            ExprKind::Case { then, otherwise, .. } => either_bounds([then, otherwise], [bounds[1], bounds[2]]),
            ExprKind::Arithmetic { op, .. } => Bounds { nullable, ..op.results(bounds[0], bounds[1]).within(self.ty.limits()) },
            ExprKind::Abs(_) => Bounds { nullable, ..Exact::from(bounds[0]).abs().within(self.ty.limits()) },
            ExprKind::Cast(_) => Bounds { nullable, ..Exact::from(bounds[0]).within(self.ty.limits()) },
            ExprKind::OfDate { function, .. } => Bounds { nullable, ..Exact::from(function.bounds(bounds[0])).within(self.ty.limits()) },
            ExprKind::FloatOrder(value) => {
                let (min, max) = Column::widest(value.ty);
                let known = if let ExprKind::Column(number) = value.kind { input(number) } else { Bounds::ANY };
                Bounds { nullable, ..Exact::from(known).within(Bounds::new(min, max)) }
            }
            ExprKind::Compare { op, .. } => Bounds { nullable, ..op.bounds(bounds[0], bounds[1]) },
            ExprKind::In { list, .. } => {
                let possible = list.iter().any(|value| bounds[0].contains(*value as i128));
                Bounds { nullable, ..Bounds::boolean(false, possible) }
            }
            ExprKind::And(..) => {
                Bounds { nullable, ..Bounds::boolean(bounds.iter().all(|b| b.min == 1), bounds.iter().all(|b| b.max == 1)) }
            }
            ExprKind::Or(..) => {
                Bounds { nullable, ..Bounds::boolean(bounds.iter().any(|b| b.min == 1), bounds.iter().any(|b| b.max == 1)) }
            }
            ExprKind::Not(_) => Bounds { nullable, ..Bounds::boolean(bounds[0].max == 0, bounds[0].min == 0) },
            ExprKind::IsNull(_) => Bounds::boolean(false, nullable),
        }
    }

    /// Whether calculating it can fail for some row, given the columns of its input.
    pub fn can_fail(&self, input: &dyn Fn(usize) -> Bounds) -> bool {
        // This can be said without calculating the value. See `simplified`.
        let is_known = matches!(&self.kind, ExprKind::IsNull(value) if value.is_strict());
        !is_known && (self.can_fail_itself(input) || self.parts().iter().any(|part| part.can_fail(input)))
    }

    /// The same without what it's made of.
    fn can_fail_itself(&self, input: &dyn Fn(usize) -> Bounds) -> bool {
        match &self.kind {
            ExprKind::Arithmetic { op, left, right } => !op.range(left.bounds(input), right.bounds(input)).fits(self.ty.limits()),
            ExprKind::Cast(value) => !Exact::from(value.bounds(input)).fits(self.ty.limits()),
            ExprKind::Abs(value) => !Exact::from(value.bounds(input)).abs().fits(self.ty.limits()),
            ExprKind::Convert(value) => conversion_can_fail(value.ty, self.ty),
            ExprKind::Parsed { .. } => true,
            ExprKind::OfDate { function, value } => !Exact::from(function.bounds(value.bounds(input))).fits(self.ty.limits()),
            _ => false,
        }
    }

    /// Whether calculating it could fail if all columns could have any value. Unlike `can_fail`, this doesn't
    /// depend on statistics.
    ///
    /// This decides what runs first, and then rules out rows for everything else. Dates and timestamps that are calculated from
    /// others should be among that, so it doesn't count that this fails if they are hundreds of thousands of years away.
    pub fn is_fallible(&self) -> bool {
        const DAYS: i64 = 200_000 * 365;
        let columns = self.columns();
        let any = |number: usize| {
            let column = columns.iter().find(|column| column.kind == ExprKind::Column(number));
            match (column.map(|column| column.ty), self.ty) {
                (Some(Type::Date), Type::Date | Type::Timestamp) => Bounds::new(-DAYS, DAYS),
                (Some(Type::Timestamp), Type::Date | Type::Timestamp) => Bounds::new(-DAYS * calendar::DAY, DAYS * calendar::DAY),
                (ty, _) => ty.map_or(Bounds::ANY, |ty| ty.limits()),
            }
        };
        let is_known = matches!(&self.kind, ExprKind::IsNull(value) if value.is_strict());
        !is_known && (self.can_fail_itself(&any) || self.parts().iter().any(|part| part.is_fallible()))
    }

    /// A condition where only what makes it true matters, so that a null is the same as false.
    pub fn as_filter(&self) -> Expr {
        match &self.kind {
            ExprKind::Null => Expr::constant(0, Type::Boolean),
            ExprKind::And(left, right) => left.as_filter().and(right.as_filter()),
            ExprKind::Or(left, right) => left.as_filter().or(right.as_filter()),
            _ => self.clone(),
        }
    }

    /// Replaces whatever is certain, given the columns of its input. Whether a query fails must not depend on
    /// statistics, so anything that can fail stays.
    pub fn simplified(&self, input: &dyn Fn(usize) -> Bounds) -> Expr {
        // The text may be a constant by now.
        if let Some((function, text)) = self.as_second_of_text() {
            return Expr::second_of_text(function.clone(), text.simplified(input));
        }
        let expr = self.map_parts(|part| part.simplified(input)).with_smaller_divisor(input);
        let is = |expr: &Expr, value: i64| expr.kind == ExprKind::Constant(value);
        let constant = |value: i64| Expr::constant(value, self.ty);
        match &expr.kind {
            ExprKind::And(left, right) if (is(left, 0) || is(right, 0)) && !expr.can_fail(input) => return constant(0),
            ExprKind::Or(left, right) if (is(left, 1) || is(right, 1)) && !expr.can_fail(input) => return constant(1),
            ExprKind::And(left, right) if is(left, 1) => return (**right).clone(),
            ExprKind::And(left, right) if is(right, 1) => return (**left).clone(),
            ExprKind::Or(left, right) if is(left, 0) => return (**right).clone(),
            ExprKind::Or(left, right) if is(right, 0) => return (**left).clone(),
            // What isn't picked can't fail.
            ExprKind::Case { condition, then, .. } if is(condition, 1) => return (**then).clone(),
            ExprKind::Case { condition, otherwise, .. } if is(condition, 0) || condition.kind == ExprKind::Null => return (**otherwise).clone(),
            ExprKind::Parsed { value, error } if is(error, 0) || value.kind == ExprKind::Null => return (**value).clone(),
            // What was calculated like a column may be a constant by now, or one of several texts.
            ExprKind::Rest(text) if !text.is_like_column() => return (**text).clone().rest(),
            ExprKind::OfText { function, value } if !value.is_like_column() => return Expr::of_text(function.clone(), (**value).clone()),
            ExprKind::Compare { op, left, right } if expr.compares_texts() && !(left.is_like_column() && right.is_like_column()) => {
                return Expr::compare_texts(*op, (**left).clone(), (**right).clone());
            }
            // All that matters is whether one of the columns is null.
            ExprKind::IsNull(value) if value.is_strict() && !matches!(value.kind, ExprKind::Column(_)) => {
                let nullable = value.columns().into_iter().filter(|column| column.bounds(input).nullable);
                return nullable.map(|column| column.clone().is_null()).reduce(Expr::or).unwrap_or(constant(0));
            }
            _ => {}
        }
        let Bounds { min, max, nullable } = expr.bounds(input);
        if min == max && !nullable && !expr.can_fail(input) { constant(min) } else { expr }
    }

    /// `x * 6 // 60` is `x // 10`, rounded down, unless the product doesn't fit. Numbers of seconds often become timestamps like
    /// this.
    fn with_smaller_divisor(self, input: &dyn Fn(usize) -> Bounds) -> Expr {
        let ExprKind::Arithmetic { op: Arithmetic::Floor, left, right } = &self.kind else { return self };
        let ExprKind::Arithmetic { op: Arithmetic::Multiply, left: value, right: factor } = &left.kind else { return self };
        match (&factor.kind, &right.kind) {
            (&ExprKind::Constant(factor @ 1..), &ExprKind::Constant(divisor)) if divisor % factor == 0 && !left.can_fail(input) => {
                let smaller = Expr::arithmetic(Arithmetic::Floor, (**value).clone(), Expr::constant(divisor / factor, right.ty), self.ty);
                smaller.with_smaller_divisor(input)
            }
            _ => self,
        }
    }

    /// The columns in it, each of them once.
    pub fn columns(&self) -> Vec<&Expr> {
        self.find(|expr| matches!(expr.kind, ExprKind::Column(_)))
    }

    /// What it needs from its input: columns, the rest of those with text, functions and comparisons of text, and what's [made](Expr::is_made)
    /// from several columns. Each of them once.
    pub fn inputs(&self) -> Vec<&Expr> {
        self.find(|expr| match &expr.kind {
            ExprKind::Column(_) | ExprKind::OfText { .. } | ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::Place => true,
            ExprKind::Rest(text) => !matches!(text.kind, ExprKind::Text(_)),
            _ => expr.compares_texts(),
        })
    }

    /// Whether text comes from a column, or is calculated like one.
    pub fn is_like_column(&self) -> bool {
        matches!(self.kind, ExprKind::Column(_) | ExprKind::OfText { .. }) || self.is_made()
    }

    /// Whether it's calculated for all rows of a batch, before anything knows where it's needed. That's the case for text that's put together,
    /// and for functions of several values.
    pub fn is_made(&self) -> bool {
        matches!(self.kind, ExprKind::Concat(_) | ExprKind::OfRow { .. })
    }

    pub fn compares_texts(&self) -> bool {
        matches!(&self.kind, ExprKind::Compare { left, .. } if left.ty.is_text())
    }

    /// Whether it can only be calculated for the columns of a table, because some of it is [made](Expr::is_made), or a function of text that needs
    /// memory.
    pub fn needs_table(&self) -> bool {
        let needs_table = |expr: &Expr| match &expr.kind {
            ExprKind::OfText { function, .. } => function.needs_work(),
            _ => expr.is_made(),
        };
        needs_table(self) || self.parts().iter().any(|part| part.needs_table())
    }

    /// Whether some of it [is made](Expr::is_made).
    pub fn has_made(&self) -> bool {
        self.is_made() || self.parts().iter().any(|part| part.has_made())
    }

    /// The outermost parts of this kind, each of them once.
    pub fn find(&self, is_wanted: impl Fn(&Expr) -> bool + Copy) -> Vec<&Expr> {
        if is_wanted(self) {
            return vec![self];
        }
        let mut found = vec![];
        for part in self.parts().into_iter().flat_map(|part| part.find(is_wanted)) {
            if !found.contains(&part) {
                found.push(part);
            }
        }
        found
    }

    /// Puts others in place of the outermost parts for which there is one.
    pub fn replaced(&self, other: &dyn Fn(&Expr) -> Option<Expr>) -> Expr {
        other(self).unwrap_or_else(|| self.map_parts(|part| part.replaced(other)))
    }

    pub fn column_numbers(&self) -> BTreeSet<usize> {
        self.columns().into_iter().map(|column| column.column_number()).collect()
    }

    /// Of an expression that is a column.
    pub fn column_number(&self) -> usize {
        if let ExprKind::Column(number) = self.kind { number } else { unreachable!("{self:?} is not a column") }
    }

    /// The columns that make it null if they are.
    pub fn strict_columns(&self) -> BTreeSet<usize> {
        match &self.kind {
            ExprKind::Column(number) => BTreeSet::from([*number]),
            ExprKind::And(left, right) | ExprKind::Or(left, right) | ExprKind::Extreme { left, right, .. } => &left.strict_columns() & &right.strict_columns(),
            ExprKind::OfRow { function, values } if function.ignores_nulls() => values.iter().map(Expr::strict_columns).reduce(|a, b| &a & &b).unwrap_or_default(),
            // Null is always null.
            ExprKind::Case { then: value, otherwise: null, .. } | ExprKind::Case { then: null, otherwise: value, .. } if null.kind == ExprKind::Null => value.strict_columns(),
            ExprKind::Case { then, otherwise, .. } => &then.strict_columns() & &otherwise.strict_columns(),
            ExprKind::IsNull(_) => BTreeSet::new(),
            _ => self.parts().into_iter().flat_map(|part| part.strict_columns()).collect(),
        }
    }

    /// Whether it's null exactly if one of its columns is.
    pub fn is_strict(&self) -> bool {
        self.strict_columns() == self.column_numbers() && self.find(|expr| expr.kind == ExprKind::Null).is_empty()
    }

    /// The condition that it isn't null.
    pub fn is_present(self) -> Expr {
        self.is_null().negated()
    }

    /// The same expression with other ones as the columns of its input. `None` if it needs anything else.
    pub fn in_terms_of(&self, others: &[Expr]) -> Option<Expr> {
        if let Some(number) = others.iter().position(|other| other == self) {
            return Some(Expr::column(number, self.ty));
        }
        if let ExprKind::Column(_) = self.kind {
            return None;
        }
        let parts: Option<Vec<Expr>> = self.parts().into_iter().map(|part| part.in_terms_of(others)).collect();
        let mut parts = parts?.into_iter();
        Some(self.map_parts(|_| parts.next().unwrap()))
    }

    /// Splits it at every `AND` that isn't inside of something else.
    pub fn conjuncts(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::And(left, right) => [left.conjuncts(), right.conjuncts()].concat(),
            _ => vec![self],
        }
    }

    /// The same for `OR`.
    pub fn disjuncts(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::Or(left, right) => [left.disjuncts(), right.disjuncts()].concat(),
            _ => vec![self],
        }
    }
}

/// The largest [`ExprKind::Place`]: the number of the morsel comes before that of the row in there.
pub const LAST_PLACE: i64 = (1 << (PLACES_IN_MORSEL + 20)) - 1;
/// How many bits the second one of these has.
pub const PLACES_IN_MORSEL: u32 = 32;

/// Compares text with a constant.
fn against_text(op: Comparison, value: Expr, text: &[u8]) -> Expr {
    let is_same = |value| Expr::of_text(TextFunction::Equals(text.into()), value);
    match op {
        Comparison::Eq => is_same(value),
        Comparison::Ne => is_same(value).negated(),
        Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge => {
            let end = Some(End::new(text, matches!(op, Comparison::Le | Comparison::Ge)));
            let is_start = matches!(op, Comparison::Gt | Comparison::Ge);
            let range = if is_start { TextRange { from: end, to: None } } else { TextRange { from: None, to: end } };
            Expr::of_text(TextFunction::Within(range), value)
        }
    }
}

/// The bounds of one of two values, given those of both. If one is always null, no number needs room for it.
pub fn either_bounds(values: [&Expr; 2], [a, b]: [Bounds; 2]) -> Bounds {
    let nullable = a.nullable || b.nullable;
    match values.map(|value| value.kind == ExprKind::Null) {
        [true, _] => Bounds { nullable, ..b },
        [_, true] => Bounds { nullable, ..a },
        _ => Bounds { min: a.min.min(b.min), max: a.max.max(b.max), nullable },
    }
}

/// The bounds of the larger or smaller one of two values, given those of both.
pub fn extreme_bounds(largest: bool, ty: Type, [a, b]: [Bounds; 2]) -> Bounds {
    let nullable = a.nullable && b.nullable;
    if ty.is_float() {
        // These are about their bits, which have another order. But it's one of the two in any case.
        return Bounds { min: a.min.min(b.min), max: a.max.max(b.max), nullable };
    }
    // If one of them is null, it's the other one.
    let ends = |of: fn(Bounds) -> i64| {
        let both = if largest { of(a).max(of(b)) } else { of(a).min(of(b)) };
        [Some(both), a.nullable.then_some(of(b)), b.nullable.then_some(of(a))].into_iter().flatten()
    };
    let (min, max) = (ends(|bounds| bounds.min).min(), ends(|bounds| bounds.max).max());
    Bounds { min: min.expect("there's always one"), max: max.expect("there's always one"), nullable }
}

/// See [`ExprKind::FloatOrder`]. Takes the bits of a float that's stored like this.
pub fn float_order(bits: i64, ty: ColumnType) -> i64 {
    // The first bit is the sign.
    let (size, infinity) = (bits & ty.max(), ty.infinity());
    match size {
        _ if size > infinity => infinity + 1,
        _ if bits < 0 => -size,
        _ => size,
    }
}

/// The closest float to it.
pub fn power_of_ten(exponent: impl Into<u32>) -> f64 {
    format!("1e{}", exponent.into()).parse().unwrap()
}

/// Whether some value of a type has no counterpart in another one, where at least one of the two is a float.
pub fn conversion_can_fail(from: Type, to: Type) -> bool {
    from.is_float() && to != Type::Float64
}

/// The closest value of another type, where at least one of the two is a float. `None` if there is none: a number that's
/// too large, but also NaN if the other type isn't a float.
///
/// If two are equally close, a decimal is the one further away from 0, and a whole number the even one, as in DuckDB.
pub fn converted(value: i64, from: Type, to: Type) -> Option<i64> {
    let bits = match from {
        Type::Float32 => widened(value as u32),
        Type::Float64 => value as u64,
        _ => (value as f64 / power_of_ten(from.scale())).to_bits(),
    };
    let float = f64::from_bits(bits);
    match to {
        Type::Float64 => Some(bits as i64),
        Type::Float32 => {
            let result = narrowed(bits) as i32;
            (!f32::from_bits(result as u32).is_infinite() || float.is_infinite()).then_some(result as i64)
        }
        _ => {
            let is_decimal = matches!(to, Type::Decimal { .. });
            let rounded = if is_decimal { (float * power_of_ten(to.scale())).round() } else { float.round_ties_even() };
            (!rounded.is_nan() && to.limits().contains(rounded as i128)).then_some(rounded as i64)
        }
    }
}

/// The bits of the float with this order. See [`ExprKind::FromFloatOrder`].
pub fn from_float_order(order: i64, ty: ColumnType) -> i64 {
    if order < 0 { ty.min() - order } else { order }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
    /// For whole numbers, this is without the digits after the point.
    Divide,
    /// What's left if the result is a whole number, with the sign of the left side.
    Remainder,
    /// The same two, but the result is rounded down instead, so that nothing negative is left. Only for whole numbers, and only
    /// if the right side is a constant that's larger than 0.
    Floor,
    Modulo,
    /// The left side to the power of the right one. Only for floats.
    Power,
}

/// In place of the result of dividing by 0. It doesn't fit in any type, so that fails.
pub const NO_RESULT: i128 = i128::MAX;

impl Arithmetic {
    /// The exact result.
    pub fn apply(self, left: i64, right: i64) -> i128 {
        let (left, right) = (left as i128, right as i128);
        match self {
            Arithmetic::Add => left + right,
            Arithmetic::Subtract => left - right,
            Arithmetic::Multiply => left * right,
            Arithmetic::Divide => left.checked_div(right).unwrap_or(NO_RESULT),
            Arithmetic::Remainder => left.checked_rem(right).unwrap_or(NO_RESULT),
            Arithmetic::Floor => left.div_euclid(right),
            Arithmetic::Modulo => left.rem_euclid(right),
            Arithmetic::Power => unreachable!("this is for floats"),
        }
    }

    /// The bits of the result for two floats that are stored like this.
    pub fn apply_to_floats(self, left: i64, right: i64, ty: ColumnType) -> i64 {
        let is_narrow = ty == ColumnType::Int32;
        let bits = [left, right].map(|side| if is_narrow { widened(side as u32) } else { side as u64 });
        let [left_float, right_float] = bits.map(f64::from_bits);
        // Rounding this again to 32 bits gives the same as if it was only rounded once.
        let result = match self {
            Arithmetic::Add => left_float + right_float,
            Arithmetic::Subtract => left_float - right_float,
            Arithmetic::Multiply => left_float * right_float,
            Arithmetic::Divide => left_float / right_float,
            Arithmetic::Remainder => {
                let rest = remainder(bits[0], bits[1]);
                return if is_narrow { narrowed(rest) as i32 as i64 } else { rest as i64 };
            }
            Arithmetic::Power => {
                let power = math::power(&mut math::Simple, bits[0], bits[1]);
                return if is_narrow { narrowed(power) as i32 as i64 } else { power as i64 };
            }
            Arithmetic::Floor | Arithmetic::Modulo => unreachable!("these are for whole numbers"),
        };
        if is_narrow { or_nan32(result as f32, &[left as u32, right as u32]) as i32 as i64 } else { or_nan64(result, &bits) as i64 }
    }

    pub fn divides(self) -> bool {
        matches!(self, Arithmetic::Divide | Arithmetic::Remainder | Arithmetic::Floor | Arithmetic::Modulo)
    }

    /// All results, including [`NO_RESULT`] if the right side can be 0.
    pub fn range(self, left: Bounds, right: Bounds) -> Exact {
        let results = self.results(left, right);
        if self.divides() && right.contains(0) { Exact { max: NO_RESULT, ..results } } else { results }
    }

    /// The same without that.
    pub fn results(self, left: Bounds, right: Bounds) -> Exact {
        if self == Arithmetic::Remainder {
            let largest = right.min.unsigned_abs().max(right.max.unsigned_abs()).saturating_sub(1) as i128;
            return Exact { min: (left.min as i128).clamp(-largest, 0), max: (left.max as i128).clamp(0, largest) };
        }
        if self == Arithmetic::Modulo && Arithmetic::Floor.apply(left.min, right.min) != Arithmetic::Floor.apply(left.max, right.min) {
            return Exact { min: 0, max: right.min as i128 - 1 };
        }
        // The largest results of a division come from the divisors that are the closest to 0.
        let smallest = [-1, 1].into_iter().filter(|_| self == Arithmetic::Divide);
        let is_possible = |side: &i64| right.contains(*side as i128) && !(self == Arithmetic::Divide && *side == 0);
        let ends = [right.min, right.max].into_iter().chain(smallest).filter(is_possible);
        let results = ends.flat_map(|right| [left.min, left.max].map(|left| self.apply(left, right)));
        let range = results.fold(None, |range: Option<Exact>, result| {
            let Exact { min, max } = range.unwrap_or(Exact { min: result, max: result });
            Some(Exact { min: min.min(result), max: max.max(result) })
        });
        range.unwrap_or(Exact { min: 0, max: 0 })
    }
}

/// The range of a result, before anything makes sure that it fits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Exact {
    pub min: i128,
    pub max: i128,
}

impl From<Bounds> for Exact {
    fn from(Bounds { min, max, .. }: Bounds) -> Self {
        Exact { min: min as i128, max: max as i128 }
    }
}

impl Exact {
    pub fn fits(self, limits: Bounds) -> bool {
        limits.contains(self.min) && limits.contains(self.max)
    }

    /// The same numbers without their signs.
    pub fn abs(self) -> Exact {
        let [a, b] = [self.min.abs(), self.max.abs()];
        Exact { min: if self.min <= 0 && self.max >= 0 { 0 } else { a.min(b) }, max: a.max(b) }
    }

    /// What's left once everything outside of the limits has failed.
    pub fn within(self, limits: Bounds) -> Bounds {
        let clamp = |value: i128| value.clamp(limits.min as i128, limits.max as i128) as i64;
        Bounds::new(clamp(self.min), clamp(self.max))
    }
}

/// What's known about a value: it's between `min` and `max`, unless it's null.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub min: i64,
    pub max: i64,
    pub nullable: bool,
}

impl Bounds {
    /// Nothing, apart from that it isn't null.
    pub const ANY: Bounds = Bounds { min: i64::MIN, max: i64::MAX, nullable: false };
    /// Of the constant that is always null.
    pub const NULL: Bounds = Bounds { min: 0, max: 0, nullable: true };

    pub fn new(min: i64, max: i64) -> Bounds {
        Bounds { min, max, nullable: false }
    }

    pub fn constant(value: i64) -> Bounds {
        Bounds::new(value, value)
    }

    pub fn contains(self, value: i128) -> bool {
        (self.min as i128..=self.max as i128).contains(&value)
    }

    /// Whether 32 bits are enough.
    pub fn is_narrow(self) -> bool {
        ColumnType::Int32.min() <= self.min && self.max <= ColumnType::Int32.max()
    }

    /// Of something that is always true if it's `certain`, and never if it isn't `possible`.
    fn boolean(certain: bool, possible: bool) -> Bounds {
        Bounds::new(certain as i64, possible as i64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Comparison {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl Comparison {
    pub fn holds(self, left: i64, right: i64) -> bool {
        match self {
            Comparison::Eq => left == right,
            Comparison::Ne => left != right,
            Comparison::Lt => left < right,
            Comparison::Le => left <= right,
            Comparison::Gt => left > right,
            Comparison::Ge => left >= right,
        }
    }

    fn bounds(self, left: Bounds, right: Bounds) -> Bounds {
        match self {
            Comparison::Eq => Bounds::boolean(left.min == right.max && left.max == right.min, left.min <= right.max && right.min <= left.max),
            Comparison::Lt => Bounds::boolean(left.max < right.min, left.min < right.max),
            Comparison::Le => Bounds::boolean(left.max <= right.min, left.min <= right.max),
            Comparison::Gt | Comparison::Ge => self.swapped().bounds(right, left),
            Comparison::Ne => {
                let equal = Comparison::Eq.bounds(left, right);
                Bounds::new(1 - equal.max, 1 - equal.min)
            }
        }
    }

    /// The one that is true whenever this isn't.
    pub fn negated(self) -> Self {
        match self {
            Comparison::Eq => Comparison::Ne,
            Comparison::Ne => Comparison::Eq,
            Comparison::Lt => Comparison::Ge,
            Comparison::Le => Comparison::Gt,
            Comparison::Gt => Comparison::Le,
            Comparison::Ge => Comparison::Lt,
        }
    }

    /// The same comparison with its sides swapped.
    pub fn swapped(self) -> Self {
        match self {
            Comparison::Lt => Comparison::Gt,
            Comparison::Le => Comparison::Ge,
            Comparison::Gt => Comparison::Lt,
            Comparison::Ge => Comparison::Le,
            same => same,
        }
    }
}

/// A comparison between a column and a constant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Condition {
    /// By its number in the scanned table.
    pub column: usize,
    pub op: Comparison,
    pub constant: i64,
}

impl Condition {
    /// Whether it's true for all values from `min` to `max`.
    pub fn always_holds(&self, min: i64, max: i64) -> bool {
        match self.op {
            Comparison::Eq => min == self.constant && max == self.constant,
            Comparison::Ne => !(min..=max).contains(&self.constant),
            Comparison::Lt | Comparison::Le => self.op.holds(max, self.constant),
            Comparison::Gt | Comparison::Ge => self.op.holds(min, self.constant),
        }
    }

    /// Whether it can be true for any value from `min` to `max`.
    pub fn can_hold(&self, min: i64, max: i64) -> bool {
        match self.op {
            Comparison::Eq => (min..=max).contains(&self.constant),
            Comparison::Ne => min != self.constant || max != self.constant,
            Comparison::Lt | Comparison::Le => self.op.holds(min, self.constant),
            Comparison::Gt | Comparison::Ge => self.op.holds(max, self.constant),
        }
    }
}

/// Whether the value of a column is one of these numbers, which are sorted. They are the keys of a table that was stored.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyCondition {
    pub column: usize,
    pub numbers: Arc<[i64]>,
}

impl KeyCondition {
    /// Whether it can be true for any value from `min` to `max`.
    pub fn can_hold(&self, min: i64, max: i64) -> bool {
        self.numbers.get(self.numbers.partition_point(|number| *number < min)).is_some_and(|next| *next <= max)
    }
}

/// The same for a column with text: whether its value is in a range, or that it isn't.
#[derive(Clone, Debug, PartialEq)]
pub struct TextCondition {
    pub column: usize,
    pub range: TextRange,
    pub negated: bool,
}

impl TextCondition {
    /// Whether it can be true for any value from `min` to `max`, if these are known.
    pub fn can_hold(&self, min: Option<&[u8]>, max: Option<&[u8]>) -> bool {
        if self.negated {
            return ![min, max].iter().all(|end| end.is_some_and(|end| self.range.contains(end)));
        }
        self.range.overlaps(min, max)
    }
}

/// The variance, or its square root, which is the standard deviation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spread {
    /// Whether the values are only some of those that it should be about. Then it's a bit larger, and there have to be two of them.
    pub of_sample: bool,
    pub is_root: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Aggregate {
    CountRows,
    /// How many values aren't null.
    Count(Expr),
    /// The others are null if there are no values. If this and the average are about floats, they have 64 bits.
    Sum(Expr),
    Average(Expr),
    Min(Expr),
    Max(Expr),
    /// How far the values are from their average. That's a float with 64 bits, and null if there are too few values.
    Spread { of: Expr, kind: Spread },
    /// The smaller or larger one of the two values in the middle of all, for the median. If there's only one, both are the same. In the last
    /// stages, where the values are only those in the middle, these are the smallest and largest one.
    Middle { of: Expr, upper: bool },
    /// A count, a sum, an average, a spread or a middle where each value only counts once.
    Distinct(Box<Aggregate>),
    /// Puts the text of all rows together, see [`TextOfRows`].
    Concat(Box<TextOfRows>),
}

/// The texts of all rows where it isn't null, one after the other. Null if there are none.
#[derive(Clone, Debug, PartialEq)]
pub struct TextOfRows {
    pub text: Expr,
    /// Comes between any two of them.
    pub separator: ConstantText,
    /// Whether the same text only counts once, where it comes first.
    pub is_distinct: bool,
    /// Where that doesn't decide, they come in the order of the table. If each text only counts once, all of these are the same for the same text.
    pub order: Vec<SortKey>,
}

impl TextOfRows {
    /// Whether the rows have to be sorted for it. Otherwise, all that matters is the order of the table.
    fn needs_sorting(&self) -> bool {
        self.is_distinct || !self.order.is_empty()
    }
}

/// Decides how texts get into the order of the table. That's easy if the rows of a group come one after the other. But if there are first parts of it that are about
/// different values, or more keys, then the rows of several of them alternate, so that these texts have to be sorted as well.
pub fn with_sorted_texts(aggregates: &[Aggregate], sets: &[KeySet]) -> Vec<Aggregate> {
    let has_parts = !sets.is_empty() || aggregates.iter().any(|aggregate| aggregate.distinct_value().is_some() || aggregate.sorts_values());
    let sorted = |aggregate: &Aggregate| match aggregate {
        Aggregate::Concat(of) if has_parts && !of.needs_sorting() => {
            let order = vec![SortKey { expr: Expr::place(), descending: false, nulls_first: false }];
            Aggregate::Concat(Box::new(TextOfRows { order, ..(**of).clone() }))
        }
        _ => aggregate.clone(),
    };
    aggregates.iter().map(sorted).collect()
}

impl Aggregate {
    pub fn ty(&self) -> Type {
        match self {
            Aggregate::Distinct(of) => of.ty(),
            Aggregate::Concat(_) => Type::Text,
            Aggregate::Sum(Expr { ty: Type::Decimal { scale, .. }, .. }) => Type::Decimal { digits: 38, scale: *scale },
            Aggregate::Sum(Expr { ty: Type::Float64, .. }) => Type::Float64,
            Aggregate::CountRows | Aggregate::Count(_) | Aggregate::Sum(_) => Type::Int64,
            Aggregate::Average(_) | Aggregate::Spread { .. } => Type::Float64,
            Aggregate::Min(value) | Aggregate::Max(value) | Aggregate::Middle { of: value, .. } => value.ty,
        }
    }

    /// What it's about, unless it only counts rows.
    pub fn value(&self) -> Option<&Expr> {
        match self {
            Aggregate::CountRows => None,
            Aggregate::Count(value) | Aggregate::Sum(value) | Aggregate::Average(value) | Aggregate::Min(value) | Aggregate::Max(value) => Some(value),
            Aggregate::Spread { of, .. } | Aggregate::Middle { of, .. } => Some(of),
            Aggregate::Distinct(of) => of.value(),
            Aggregate::Concat(of) => Some(&of.text),
        }
    }

    /// What it's calculated from.
    pub fn exprs(&self) -> Vec<&Expr> {
        let order = if let Aggregate::Concat(of) = self { &of.order[..] } else { &[] };
        self.value().into_iter().chain(order.iter().map(|key| &key.expr)).collect()
    }

    /// The same about something else.
    pub fn map(&self, change: &dyn Fn(&Expr) -> Expr) -> Aggregate {
        match self {
            Aggregate::CountRows => Aggregate::CountRows,
            Aggregate::Count(value) => Aggregate::Count(change(value)),
            Aggregate::Sum(value) => Aggregate::Sum(change(value)),
            Aggregate::Average(value) => Aggregate::Average(change(value)),
            Aggregate::Spread { of, kind } => Aggregate::Spread { of: change(of), kind: *kind },
            Aggregate::Middle { of, upper } => Aggregate::Middle { of: change(of), upper: *upper },
            Aggregate::Min(value) => Aggregate::Min(change(value)),
            Aggregate::Max(value) => Aggregate::Max(change(value)),
            Aggregate::Distinct(of) => Aggregate::Distinct(Box::new(of.map(change))),
            Aggregate::Concat(of) => {
                let order = of.order.iter().map(|key| key.map(change)).collect();
                Aggregate::Concat(Box::new(TextOfRows { text: change(&of.text), order, ..(**of).clone() }))
            }
        }
    }

    pub fn is_count(&self) -> bool {
        match self {
            Aggregate::CountRows | Aggregate::Count(_) => true,
            Aggregate::Distinct(of) => of.is_count(),
            _ => false,
        }
    }

    /// The value of which only those in the middle matter, and whether each one only counts once.
    pub fn middle_value(&self) -> Option<(&Expr, bool)> {
        match self {
            Aggregate::Middle { of, .. } => Some((of, false)),
            Aggregate::Distinct(aggregate) => aggregate.middle_value().map(|(of, _)| (of, true)),
            _ => None,
        }
    }

    /// Whether it needs all values at once: to sort them, or to find out which ones are the same. For all others, it's enough to go through the
    /// rows in any order, and to keep a few numbers.
    pub fn needs_all_values(&self) -> bool {
        matches!(self, Aggregate::Middle { .. } | Aggregate::Distinct(_) | Aggregate::Concat(_))
    }

    /// Whether the values have to be sorted.
    pub fn sorts_values(&self) -> bool {
        self.middle_value().is_some() || matches!(self, Aggregate::Concat(of) if of.needs_sorting())
    }

    /// The value of which each one only counts once.
    pub fn distinct_value(&self) -> Option<&Expr> {
        if let Aggregate::Distinct(of) = self { of.value().filter(|_| of.middle_value().is_none()) } else { None }
    }
}

/// As in SQL.
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Type::Boolean => write!(f, "BOOLEAN"),
            Type::Int32 => write!(f, "INTEGER"),
            Type::Int64 => write!(f, "BIGINT"),
            Type::Date => write!(f, "DATE"),
            Type::Timestamp => write!(f, "TIMESTAMP"),
            Type::TimestampNs => write!(f, "TIMESTAMP_NS"),
            Type::Decimal { digits, scale } => write!(f, "DECIMAL({digits}, {scale})"),
            Type::Float32 => write!(f, "FLOAT"),
            Type::Float64 => write!(f, "DOUBLE"),
            Type::Text => write!(f, "VARCHAR"),
            Type::Json => write!(f, "JSON"),
        }
    }
}
