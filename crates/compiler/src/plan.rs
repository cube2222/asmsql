//! What a query computes, with resolved columns and known types.

use std::{collections::BTreeSet, fmt};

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
    /// The number without its point, which has `scale` digits after it. Columns have at most 18 digits
    /// in total. Results can have up to 38, but we only support those that fit in 64 bits.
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

    /// The numbers that it can have.
    pub fn limits(self) -> Bounds {
        let symmetric = |max: i64| Bounds::new(-max, max);
        match self {
            Type::Boolean => Bounds::new(0, 1),
            // The two around it stand for infinity in DuckDB.
            Type::Date => symmetric(i32::MAX as i64 - 1),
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
        let known = Exact::from(Bounds::new(self.min, self.max));
        // Dates can also be infinite.
        let range = if self.ty == Type::Date { known.within(Bounds::ANY) } else { known.within(self.ty.limits()) };
        Bounds { nullable: self.nullable, ..range }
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
    /// Calculates with the numbers that stand for the values, so both sides of a sum have the same
    /// scale. Null if either side is. Fails if the type can't have the result.
    Arithmetic { op: Arithmetic, left: Box<Expr>, right: Box<Expr> },
    /// The same number as a value of another type. Fails if that type can't have it.
    Cast(Box<Expr>),
    /// An integer that compares to others of its kind like the float does. Both kinds of zero are the same, and
    /// so are all NaNs, which are larger than everything else.
    FloatOrder(Box<Expr>),
    /// Of numbers with the same scale. Null if either side is.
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

    /// One that is true or false.
    pub fn boolean(kind: ExprKind) -> Expr {
        Expr { ty: Type::Boolean, kind }
    }

    pub fn float_order(self) -> Expr {
        Expr { ty: Type::Int64, kind: ExprKind::FloatOrder(Box::new(self)) }
    }

    pub fn compare(op: Comparison, left: Expr, right: Expr) -> Expr {
        Expr::boolean(ExprKind::Compare { op, left: Box::new(left), right: Box::new(right) })
    }

    pub fn arithmetic(op: Arithmetic, left: Expr, right: Expr, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Arithmetic { op, left: Box::new(left), right: Box::new(right) } }
    }

    pub fn cast(self, ty: Type) -> Expr {
        Expr { ty, kind: ExprKind::Cast(Box::new(self)) }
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
        Expr::boolean(ExprKind::IsNull(Box::new(self)))
    }

    /// The expressions that it's made of, one level down.
    pub fn parts(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::Column(_) | ExprKind::Constant(_) => vec![],
            ExprKind::Arithmetic { left, right, .. } | ExprKind::Compare { left, right, .. } => vec![left, right],
            ExprKind::And(left, right) | ExprKind::Or(left, right) => vec![left, right],
            ExprKind::Cast(value) | ExprKind::FloatOrder(value) | ExprKind::Not(value) | ExprKind::IsNull(value) => vec![value],
            ExprKind::In { value, .. } => vec![value],
        }
    }

    /// The same expression with other parts.
    pub fn map_parts(&self, mut change: impl FnMut(&Expr) -> Expr) -> Expr {
        let mut change = |part: &Expr| Box::new(change(part));
        let kind = match &self.kind {
            ExprKind::Column(_) | ExprKind::Constant(_) => self.kind.clone(),
            ExprKind::Arithmetic { op, left, right } => ExprKind::Arithmetic { op: *op, left: change(left), right: change(right) },
            ExprKind::Compare { op, left, right } => ExprKind::Compare { op: *op, left: change(left), right: change(right) },
            ExprKind::And(left, right) => ExprKind::And(change(left), change(right)),
            ExprKind::Or(left, right) => ExprKind::Or(change(left), change(right)),
            ExprKind::Cast(value) => ExprKind::Cast(change(value)),
            ExprKind::FloatOrder(value) => ExprKind::FloatOrder(change(value)),
            ExprKind::In { value, list } => ExprKind::In { value: change(value), list: list.clone() },
            ExprKind::Not(value) => ExprKind::Not(change(value)),
            ExprKind::IsNull(value) => ExprKind::IsNull(change(value)),
        };
        Expr { ty: self.ty, kind }
    }

    /// What's known about its values, given the columns of its input.
    pub fn bounds(&self, input: &dyn Fn(usize) -> Bounds) -> Bounds {
        let bounds: Vec<Bounds> = self.parts().iter().map(|part| part.bounds(input)).collect();
        let nullable = bounds.iter().any(|b| b.nullable);
        match &self.kind {
            ExprKind::Column(number) => input(*number),
            ExprKind::Constant(value) => Bounds::constant(*value),
            ExprKind::Arithmetic { op, .. } => Bounds { nullable, ..op.range(bounds[0], bounds[1]).within(self.ty.limits()) },
            ExprKind::Cast(_) => Bounds { nullable, ..Exact::from(bounds[0]).within(self.ty.limits()) },
            ExprKind::FloatOrder(_) => Bounds { nullable, ..Bounds::new(-INFINITY, INFINITY + 1) },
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
        let fails = match &self.kind {
            ExprKind::Arithmetic { op, left, right } => !op.range(left.bounds(input), right.bounds(input)).fits(self.ty.limits()),
            ExprKind::Cast(value) => !Exact::from(value.bounds(input)).fits(self.ty.limits()),
            // This can be said without calculating the value. See `simplified`.
            ExprKind::IsNull(value) if value.is_strict() => return false,
            _ => false,
        };
        fails || self.parts().iter().any(|part| part.can_fail(input))
    }

    /// Whether calculating it could fail if all columns could have any value. Unlike `can_fail`, this doesn't
    /// depend on statistics.
    pub fn is_fallible(&self) -> bool {
        let columns = self.columns();
        let any = |number: usize| columns.iter().find(|column| column.kind == ExprKind::Column(number)).map_or(Bounds::ANY, |column| column.ty.limits());
        self.can_fail(&any)
    }

    /// Replaces whatever is certain, given the columns of its input. Whether a query fails must not depend on
    /// statistics, so anything that can fail stays.
    pub fn simplified(&self, input: &dyn Fn(usize) -> Bounds) -> Expr {
        let expr = self.map_parts(|part| part.simplified(input));
        let is = |expr: &Expr, value: i64| expr.kind == ExprKind::Constant(value);
        let constant = |value: i64| Expr::constant(value, self.ty);
        match &expr.kind {
            ExprKind::And(left, right) if (is(left, 0) || is(right, 0)) && !expr.can_fail(input) => return constant(0),
            ExprKind::Or(left, right) if (is(left, 1) || is(right, 1)) && !expr.can_fail(input) => return constant(1),
            ExprKind::And(left, right) if is(left, 1) => return (**right).clone(),
            ExprKind::And(left, right) if is(right, 1) => return (**left).clone(),
            ExprKind::Or(left, right) if is(left, 0) => return (**right).clone(),
            ExprKind::Or(left, right) if is(right, 0) => return (**left).clone(),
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

    /// The columns in it, each of them once.
    pub fn columns(&self) -> Vec<&Expr> {
        let mut columns = if let ExprKind::Column(_) = self.kind { vec![self] } else { vec![] };
        for column in self.parts().into_iter().flat_map(|part| part.columns()) {
            if !columns.contains(&column) {
                columns.push(column);
            }
        }
        columns
    }

    pub fn column_numbers(&self) -> BTreeSet<usize> {
        self.columns().into_iter().filter_map(|column| if let ExprKind::Column(number) = column.kind { Some(number) } else { None }).collect()
    }

    /// The columns that make it null if they are.
    pub fn strict_columns(&self) -> BTreeSet<usize> {
        match &self.kind {
            ExprKind::Column(number) => BTreeSet::from([*number]),
            ExprKind::And(left, right) | ExprKind::Or(left, right) => &left.strict_columns() & &right.strict_columns(),
            ExprKind::IsNull(_) => BTreeSet::new(),
            _ => self.parts().into_iter().flat_map(|part| part.strict_columns()).collect(),
        }
    }

    /// Whether it's null exactly if one of its columns is.
    pub fn is_strict(&self) -> bool {
        self.strict_columns() == self.column_numbers()
    }

    /// Splits it at every `AND` that isn't inside of something else.
    pub fn conjuncts(&self) -> Vec<&Expr> {
        match &self.kind {
            ExprKind::And(left, right) => [left.conjuncts(), right.conjuncts()].concat(),
            _ => vec![self],
        }
    }
}

/// The bits of a float that is infinite.
pub const INFINITY: i64 = 0x7ff0 << 48;

/// See [`ExprKind::FloatOrder`]. Takes the bits of a float.
pub fn float_order(bits: i64) -> i64 {
    let float = f64::from_bits(bits as u64);
    let size = if float.is_nan() { INFINITY + 1 } else { float.abs().to_bits() as i64 };
    if float < 0.0 { -size } else { size }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Arithmetic {
    Add,
    Subtract,
    Multiply,
}

impl Arithmetic {
    /// The exact result.
    pub fn apply(self, left: i64, right: i64) -> i128 {
        let (left, right) = (left as i128, right as i128);
        match self {
            Arithmetic::Add => left + right,
            Arithmetic::Subtract => left - right,
            Arithmetic::Multiply => left * right,
        }
    }

    pub fn range(self, left: Bounds, right: Bounds) -> Exact {
        let corners = [(left.min, right.min), (left.min, right.max), (left.max, right.min), (left.max, right.max)];
        let results = corners.map(|(left, right)| self.apply(left, right));
        Exact { min: *results.iter().min().unwrap(), max: *results.iter().max().unwrap() }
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
    /// How many values aren't null.
    Count(Expr),
    /// The others are null if there are no values.
    Sum(Expr),
    Average(Expr),
    Min(Expr),
    Max(Expr),
}

impl Aggregate {
    pub fn ty(&self) -> Type {
        match self {
            Aggregate::Sum(Expr { ty: Type::Decimal { scale, .. }, .. }) => Type::Decimal { digits: 38, scale: *scale },
            Aggregate::CountRows | Aggregate::Count(_) | Aggregate::Sum(_) => Type::Int64,
            Aggregate::Average(_) => Type::Float,
            Aggregate::Min(value) | Aggregate::Max(value) => value.ty,
        }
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
            Type::Decimal { digits, scale } => write!(f, "DECIMAL({digits}, {scale})"),
            Type::Float => write!(f, "DOUBLE"),
        }
    }
}
