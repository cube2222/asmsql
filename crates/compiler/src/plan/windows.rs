//! Window functions, and the rows that they are about.

use super::{Aggregate, Expr, ExprKind, Type};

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

/// If a function needs rows that are further away than this, all rows have to be there.
const FURTHEST: i64 = 1 << 12;

impl WindowFunction {
    /// Whether it matters in which order rows with the same place come.
    fn depends_on_ties(&self) -> bool {
        match &self.value {
            WindowValue::RowNumber | WindowValue::Ntile(_) | WindowValue::Before { .. } | WindowValue::Of { .. } => true,
            WindowValue::Rank | WindowValue::DenseRank | WindowValue::PercentRank | WindowValue::CumeDist => false,
            WindowValue::Aggregate(_, frame) => frame.units == FrameUnits::Rows && (&frame.start, &frame.end) != (&FrameEnd::Unbounded, &FrameEnd::Unbounded),
        }
    }

    /// How many rows before and after the current one it needs at most, apart from the first one of the partition, and those with the same place. `None` if that can be any.
    pub fn reach(&self) -> Option<[usize; 2]> {
        let to = |rows: i64| (rows.abs() <= FURTHEST).then(|| [rows.min(0).unsigned_abs() as usize, rows.max(0) as usize]);
        // Where a frame starts or ends, compared with the current row. Without any order, all rows have the same place.
        let has_order = self.order > self.partition;
        let end = |frame: &Frame, end: &FrameEnd| match (frame.units, end) {
            (FrameUnits::Rows, FrameEnd::Offset(rows)) => to(*rows),
            (_, FrameEnd::Offset(0)) if has_order => Some([0, 0]),
            _ => None,
        };
        let has_start = |frame: &Frame| frame.start == FrameEnd::Unbounded && frame.excluded == Excluded::Nothing;
        match &self.value {
            WindowValue::RowNumber | WindowValue::Rank | WindowValue::DenseRank | WindowValue::PercentRank | WindowValue::CumeDist | WindowValue::Ntile(_) => Some([0, 0]),
            WindowValue::Before { rows, ignores_nulls: false, .. } => match rows.kind {
                ExprKind::Constant(rows) => to(rows.checked_neg()?),
                _ => None,
            },
            WindowValue::Of { place: WindowPlace::First, frame, ignores_nulls: false, .. } if has_start(frame) => Some([0, 0]),
            WindowValue::Of { place: WindowPlace::Last, frame, ignores_nulls: false, .. } if has_start(frame) => end(frame, &frame.end),
            WindowValue::Aggregate(_, frame) if frame.excluded == Excluded::Nothing => {
                let start = if frame.start == FrameEnd::Unbounded { [0, 0] } else { end(frame, &frame.start)? };
                let end = end(frame, &frame.end)?;
                Some([start[0].max(end[0]), start[1].max(end[1])])
            }
            _ => None,
        }
    }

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

/// Whether these are about the order that the rows have in their table, because there's no other one after so many keys, as for `row_number() OVER ()`. Nobody promises it in SQL, but that's how people
/// number the lines of a file.
pub fn are_in_table_order(functions: &[WindowFunction], keys: usize) -> bool {
    functions.iter().any(|function| function.partition == keys && function.depends_on_ties())
}
