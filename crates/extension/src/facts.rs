//! What's known about rows, and about the columns of a table.

use crate::{Bounds, Exact, Type, Zone};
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

/// What a column of these rows is like. If it has floats, the bounds are about their [order](crate::float_order), unlike those of an expression.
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

    /// Of a column.
    pub fn of(&self, column: usize) -> Bounds {
        self.columns[column].bounds
    }

    /// Of all of them.
    pub fn all_bounds(&self) -> Vec<Bounds> {
        self.columns.iter().map(|column| column.bounds).collect()
    }

    /// Of how many rows there are.
    pub fn count_bounds(&self) -> Bounds {
        Bounds::new(0, self.most_rows as i64)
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

/// How a column becomes what its table says, if the reader can't do that on its own. Then the reader only returns the text of its values, or JSON, or a larger number, and the query does the rest.
#[derive(Clone, Debug, PartialEq)]
pub struct ReadAs {
    /// Texts that stand for null.
    pub nulls: Vec<Vec<u8>>,
    pub format: Option<MomentPattern>,
    pub ty: Type,
}

/// How dates or timestamps are written.
#[derive(Clone, Debug, PartialEq)]
pub struct MomentPattern {
    /// A format as in C, such as `%d.%m.%Y`.
    pub format: String,
    /// The time zone of those that are written with one.
    pub zone: Zone,
}
