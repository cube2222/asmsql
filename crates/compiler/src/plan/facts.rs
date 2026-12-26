//! What's known about the rows of a table.

use super::{Bounds, Exact, Type};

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
