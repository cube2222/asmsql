//! What's known about rows.

use super::{Arithmetic, Bounds, ColumnType, Exact, Expr, Type};
use crate::ReadAs;
use std::{collections::BTreeMap, ops::Range};

/// What's known about some rows: those of a table, the result of a query, or groups. All of it is certain, apart from the estimate.
///
/// But it can come from what a file says about itself, and nobody has to trust that. If it's wrong, so are the results, and that's all that may happen. So
/// it can decide about plans, what's skipped, and how many bits a value gets, but never about a position in memory or the size of a buffer. These only come
/// from values that we've seen.
#[derive(Clone, Debug, PartialEq)]
pub struct Facts {
    /// There are never more rows than this. For everything that would give wrong results if there were: whether counts fit in
    /// 32 bits and sums in 64, and the bounds of both.
    pub most_rows: usize,
    pub estimated_rows: Estimate,
    pub columns: Vec<Column>,
}

/// About how many rows there are, which can be far off. Only for choosing what's probably faster.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Estimate(pub usize);

/// What a column of these rows is like. If it has floats, the bounds are about their [order](super::float_order), unlike those of an expression.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Column {
    pub ty: Type,
    pub bounds: Bounds,
}

impl Column {
    /// Whatever a file says about it, no value is outside of its type.
    pub fn new(ty: Type, known: Bounds) -> Self {
        let range = Exact::from(known);
        // Dates and timestamps can also be infinite.
        let range = if matches!(ty.without_zone(), Type::Date | Type::Timestamp | Type::TimestampNs) { range.within(Bounds::ANY) } else { range.within(ty.limits()) };
        Column { ty, bounds: Bounds { nullable: known.nullable, ..range } }
    }

    /// It can have any value that fits.
    pub fn any(ty: Type, nullable: bool) -> Self {
        let (min, max) = Column::widest(ty);
        Column::new(ty, Bounds { min, max, nullable })
    }

    /// The smallest and largest number if nothing is known about the values.
    pub fn widest(ty: Type) -> (i64, i64) {
        // Whoever makes a decimal checks that it doesn't have more digits.
        if let Type::Decimal { digits: ..=18, .. } = ty {
            let Bounds { min, max, .. } = ty.limits();
            return (min, max);
        }
        let stored = ty.stored();
        if ty.is_float() { (-stored.infinity(), stored.infinity() + 1) } else { (stored.min(), stored.max()) }
    }
}

impl Facts {
    /// If it's known how many rows there are.
    pub fn exact(rows: usize, columns: Vec<Column>) -> Self {
        Facts { most_rows: rows, estimated_rows: Estimate(rows), columns }
    }

    /// Nothing but the types of the columns.
    pub fn unknown(types: impl IntoIterator<Item = Type>) -> Self {
        // A larger number could rule out plans that are possible.
        Facts::exact(u32::MAX as usize, types.into_iter().map(|ty| Column::any(ty, true)).collect())
    }

    /// How many rows several ones have together, or how many the largest one has: `both` says that for two of them.
    pub fn rows<'a>(all: impl Iterator<Item = &'a Facts>, both: fn(usize, usize) -> usize) -> (usize, Estimate) {
        all.fold((0, Estimate(0)), |(most, about), facts| (both(most, facts.most_rows), Estimate(both(about.0, facts.estimated_rows.0))))
    }

    /// Takes over what's known about a stored result, which only has some of the columns.
    pub fn become_exact(&mut self, stored: &Facts, columns: &[usize]) {
        (self.most_rows, self.estimated_rows) = (stored.most_rows, stored.estimated_rows);
        columns.iter().for_each(|column| self.columns[*column] = stored.columns[*column]);
    }

    /// Of a column.
    pub fn of(&self, column: usize) -> Bounds {
        self.columns[column].bounds
    }

    /// Of all of them.
    pub fn all_bounds(&self) -> Vec<Bounds> {
        self.columns.iter().map(|column| column.bounds).collect()
    }

    /// Of the value that is calculated for an expression.
    pub fn bounds(&self, expr: &Expr) -> Bounds {
        let known = |number: usize| self.of(number);
        expr.simplified_with_bounds(&known).1
    }

    pub fn can_fail(&self, expr: &Expr) -> bool {
        expr.can_fail(&|number| self.of(number))
    }

    /// How values are stored for each group.
    pub fn stored(&self, expr: &Expr) -> ColumnType {
        if self.bounds(expr).is_narrow() { ColumnType::Int32 } else { ColumnType::Int64 }
    }

    pub fn count_bounds(&self) -> Bounds {
        Bounds::new(0, self.most_rows as i64)
    }

    /// All values that the sum of an expression can have, also of only some of the rows.
    pub fn sum_bounds(&self, expr: &Expr) -> Exact {
        Arithmetic::Multiply.range(self.bounds(expr), self.count_bounds())
    }
}

/// What a query can use of a table.
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    pub facts: Facts,
    /// Of its columns.
    pub names: Vec<String>,
    /// Those with structs in them are [several columns](Type::stored_types) in the facts. Their types, by their numbers among the names.
    pub composite: BTreeMap<usize, Type>,
    pub unsupported: Vec<UnsupportedColumn>,
    /// The names of the columns after these, which come from folders. If there's another one with the same name, they take its place.
    pub folders: Vec<String>,
    /// More columns that can be used by their names, but aren't a part of `*`. They come after all others.
    pub hidden: Vec<String>,
    /// Whether the very last column has a number for each row that no other row of the table has. Nobody can use it by a name, but it's what random numbers are made from.
    pub numbers_rows: bool,
    /// Columns that are read as something else, by their numbers among the names. In the facts, they have the types that the reader returns.
    pub read_as: BTreeMap<usize, ReadAs>,
}

impl Schema {
    /// All of its columns are supported.
    pub fn new(names: impl IntoIterator<Item = impl Into<String>>, facts: Facts) -> Self {
        Schema { facts, names: names.into_iter().map(Into::into).collect(), composite: BTreeMap::new(), unsupported: vec![], folders: vec![], hidden: vec![], numbers_rows: false, read_as: BTreeMap::new() }
    }

    /// The names of all columns in the facts, apart from the one that only numbers the rows.
    pub fn stored_names(&self) -> Vec<String> {
        let of = |(number, name): (usize, &String)| self.composite.get(&number).map_or(vec![name.clone()], |ty| ty.stored_names(name));
        self.names.iter().chain(&self.folders).chain(&self.hidden).enumerate().flat_map(of).collect()
    }

    /// Where the columns are in the facts that come from the names of files, and not from what's in these.
    pub fn from_names(&self) -> Range<usize> {
        let count = self.facts.columns.len() - self.numbers_rows as usize;
        count - self.folders.len() - self.hidden.len()..count
    }

    /// Columns with these names and types, about which nothing else is known yet.
    pub fn unknown(columns: impl IntoIterator<Item = (String, Type)>) -> Self {
        let (names, types): (Vec<String>, Vec<Type>) = columns.into_iter().unzip();
        let facts = Facts::unknown(types.iter().flat_map(|ty| ty.stored_types()));
        Schema::with_types(names, &types, facts)
    }

    /// Columns with these types, of which some can have structs in them.
    pub fn with_types(names: Vec<String>, types: &[Type], facts: Facts) -> Self {
        let composite = types.iter().enumerate().filter(|(_, ty)| ty.is_composite()).map(|(number, ty)| (number, *ty)).collect();
        Schema { composite, ..Schema::new(names, facts) }
    }
}

/// A column that exists, but can't be used.
#[derive(Clone, Debug, PartialEq)]
pub struct UnsupportedColumn {
    pub name: String,
    /// Continues a sentence after the name.
    pub reason: String,
}
