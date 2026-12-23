//! What a query computes, with resolved columns and known types.

/// Types of columns. All integers for now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnType {
    Int32,
    Int64,
}

impl ColumnType {
    /// The size of a value in bytes.
    pub fn width(self) -> usize {
        match self {
            ColumnType::Int32 => 4,
            ColumnType::Int64 => 8,
        }
    }

    pub fn min(self) -> i64 {
        match self {
            ColumnType::Int32 => i32::MIN as i64,
            ColumnType::Int64 => i64::MIN,
        }
    }

    pub fn max(self) -> i64 {
        match self {
            ColumnType::Int32 => i32::MAX as i64,
            ColumnType::Int64 => i64::MAX,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: ColumnType,
    pub nullable: bool,
    /// All values are between these two.
    pub min: i64,
    pub max: i64,
}

impl Column {
    /// A column that can have any value of its type.
    pub fn new(name: impl Into<String>, ty: ColumnType, nullable: bool) -> Self {
        Column { name: name.into(), ty, nullable, min: ty.min(), max: ty.max() }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    /// The number of rows in the table.
    pub rows: usize,
    pub columns: Vec<Column>,
    /// Names of columns that exist, but have a type we can't handle, or not the same one in all files.
    pub unsupported: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub enum Plan {
    Scan { schema: Schema },
    /// Keeps the rows for which the predicate is true, so neither false nor null.
    Filter { input: Box<Plan>, predicate: Expr },
    /// Makes a row for each distinct combination of the keys, or a single one if there are no keys.
    /// Its columns are the keys, which are columns of the input, and then the aggregates.
    Aggregate { input: Box<Plan>, keys: Vec<usize>, aggregates: Vec<Aggregate> },
    /// Picks columns of the input, by number.
    Project { input: Box<Plan>, columns: Vec<usize> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    /// By its number in the input.
    Column(usize),
    Constant(i64),
    /// Both sides have the same type.
    Compare { op: Comparison, left: Box<Expr>, right: Box<Expr> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Aggregate {
    CountRows,
    /// The sum of a column, or null if there are no values.
    Sum(usize),
}
