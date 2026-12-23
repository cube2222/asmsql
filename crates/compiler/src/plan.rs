//! What a query computes, with resolved columns and known types.

/// How the numbers of a column are stored. That's all that generated code knows about them.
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

/// What a value means. Each one is an integer to generated code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    /// 1 for true, and 0 for false.
    Boolean,
    Int32,
    Int64,
    /// The number of days since 1970-01-01.
    Date,
    /// The number without its point, which has `scale` digits after it. At most 18 digits in total.
    Decimal { digits: u8, scale: u8 },
    /// The bits of a 64-bit float. Only in results so far, and no column has this type.
    Float,
}

impl Type {
    pub fn stored(self) -> ColumnType {
        match self {
            Type::Boolean | Type::Int32 | Type::Date => ColumnType::Int32,
            Type::Decimal { digits, .. } if digits <= 9 => ColumnType::Int32,
            Type::Int64 | Type::Decimal { .. } | Type::Float => ColumnType::Int64,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: Type,
    pub nullable: bool,
    /// All values are between these two.
    pub min: i64,
    pub max: i64,
}

impl Column {
    /// A column that can have any value that fits.
    pub fn new(name: impl Into<String>, ty: Type, nullable: bool) -> Self {
        Column { name: name.into(), ty, nullable, min: ty.stored().min(), max: ty.stored().max() }
    }

    pub fn bounds(&self) -> Bounds {
        Bounds { min: self.min, max: self.max, nullable: self.nullable }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    /// The number of rows in the table.
    pub rows: usize,
    pub columns: Vec<Column>,
    pub unsupported: Vec<UnsupportedColumn>,
}

/// A column that exists, but can't be used.
#[derive(Clone, Debug, PartialEq)]
pub struct UnsupportedColumn {
    pub name: String,
    /// Continues a sentence after the name.
    pub reason: String,
}

/// A chain of operators, from the table to the result: scan, filter, aggregate, filter, sort, limit,
/// project. Most of them are optional. Expressions refer to the columns of the operator's input.
#[derive(Debug, PartialEq)]
pub enum Plan {
    Scan { schema: Schema },
    /// Keeps the rows for which the predicate is true, so neither false nor null.
    Filter { input: Box<Plan>, predicate: Expr },
    /// Makes a row for each distinct combination of the keys, or a single one if there are no keys.
    /// Its columns are the keys, and then the aggregates.
    Aggregate { input: Box<Plan>, keys: Vec<Expr>, aggregates: Vec<Aggregate> },
    Sort { input: Box<Plan>, keys: Vec<SortKey> },
    /// Skips `offset` rows, and keeps at most `rows` of the others. If the input is sorted, the first ones.
    Limit { input: Box<Plan>, offset: usize, rows: Option<usize> },
    Project { input: Box<Plan>, columns: Vec<Expr> },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
    pub nulls_first: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Expr {
    pub ty: Type,
    pub kind: ExprKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ExprKind {
    /// By its number in the input.
    Column(usize),
    Constant(i64),
    /// Both sides have the same type. Null if either is.
    Compare { op: Comparison, left: Box<Expr>, right: Box<Expr> },
}

impl Expr {
    pub fn column(number: usize, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Column(number) }
    }

    pub fn constant(value: i64, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Constant(value) }
    }

    pub fn compare(op: Comparison, left: Expr, right: Expr) -> Expr {
        Expr { ty: Type::Boolean, kind: ExprKind::Compare { op, left: Box::new(left), right: Box::new(right) } }
    }

    /// What's known about its values, given the columns of its input.
    pub fn bounds(&self, input: &dyn Fn(usize) -> Bounds) -> Bounds {
        match &self.kind {
            ExprKind::Column(number) => input(*number),
            ExprKind::Constant(value) => Bounds { min: *value, max: *value, nullable: false },
            ExprKind::Compare { left, right, .. } => {
                Bounds { min: 0, max: 1, nullable: left.bounds(input).nullable || right.bounds(input).nullable }
            }
        }
    }
}

/// All values that aren't null are between `min` and `max`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds {
    pub min: i64,
    pub max: i64,
    pub nullable: bool,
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

#[derive(Clone, Debug, PartialEq)]
pub enum Aggregate {
    CountRows,
    /// Null if there are no values.
    Sum(Expr),
}

impl Aggregate {
    pub fn ty(&self) -> Type {
        match self {
            Aggregate::CountRows | Aggregate::Sum(_) => Type::Int64,
        }
    }
}
