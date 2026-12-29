//! What a Parquet file says about its columns, and the footer with that.

use super::thrift::Struct;
use compiler::{Type, lists::values_of};

/// Numbers in `parquet.thrift`.
const OPTIONAL: i32 = 1;
const REPEATED: i32 = 2;

/// How the values of a column are stored.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Physical {
    Boolean,
    Int32,
    Int64,
    /// The same bits, but without a sign.
    UInt64,
    Float,
    Double,
    Bytes,
    /// All values have so many bytes.
    Fixed(usize),
}

impl Physical {
    pub fn of(ty: Type) -> Physical {
        match ty.without_zone() {
            Type::Boolean => Physical::Boolean,
            Type::Int32 | Type::Date => Physical::Int32,
            // Readers have to support both, and that's half the size.
            Type::Decimal { digits: ..=9, .. } => Physical::Int32,
            Type::UInt64 => Physical::UInt64,
            Type::Float32 => Physical::Float,
            Type::Float64 => Physical::Double,
            Type::Text | Type::Json => Physical::Bytes,
            Type::Interval(_) => Physical::Fixed(12),
            // Files can't have them as numbers with 64 bits, also if all of them would fit.
            Type::Decimal { digits: digits @ 19.., .. } | Type::LargeDecimal { digits, .. } => Physical::Fixed(bytes_for(digits)),
            Type::List(of) => Physical::of(*of),
            _ => Physical::Int64,
        }
    }

    pub fn number(self) -> i32 {
        match self {
            Physical::Boolean => 0,
            Physical::Int32 => 1,
            Physical::Int64 | Physical::UInt64 => 2,
            Physical::Float => 4,
            Physical::Double => 5,
            Physical::Bytes => 6,
            Physical::Fixed(_) => 7,
        }
    }
}

/// How many bytes a decimal with so many digits needs, with its sign.
fn bytes_for(digits: u8) -> usize {
    (1..=16).find(|bytes| 10i128.pow(digits as u32) - 1 <= i128::MAX >> (128 - 8 * bytes)).expect("there are at most 38 digits")
}

/// A column of the file.
#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub ty: Type,
}

impl Field {
    /// The type of its values, also if these are in lists, and how many lists are within each other.
    pub fn values(&self) -> (Type, u8) {
        let (mut ty, mut depth) = (self.ty, 0);
        while let Some(of) = values_of(ty) {
            (ty, depth) = (of, depth + 1);
        }
        (ty, depth)
    }

    /// Where its values are in the schema.
    pub fn path(&self) -> Vec<String> {
        let (_, depth) = self.values();
        [self.name.clone()].into_iter().chain((0..depth).flat_map(|_| ["list".into(), "element".into()])).collect()
    }

    /// Everything in the schema that belongs to it. `is_text` says whether all of its texts are valid UTF-8. Otherwise, they are bytes for the reader.
    fn schema(&self, is_text: bool) -> Vec<Struct> {
        let mut elements = vec![];
        let (mut name, mut ty) = (&self.name[..], self.ty);
        while let Some(of) = values_of(ty) {
            elements.push(Struct::default().int(3, OPTIONAL).binary(4, name.as_bytes()).int(5, 1).int(6, 3).structure(10, Struct::default().structure(3, Struct::default())));
            elements.push(Struct::default().int(3, REPEATED).binary(4, b"list").int(5, 1));
            (name, ty) = ("element", of);
        }
        elements.push(leaf(name, ty, is_text));
        elements
    }
}

/// A column with values, with its type in the old way and in the new one.
fn leaf(name: &str, ty: Type, is_text: bool) -> Struct {
    let physical = Physical::of(ty);
    let empty = Struct::default;
    let of_time = |is_utc: bool, unit: u8| empty().boolean(1, is_utc).structure(2, empty().structure(unit, empty()));
    let [micros, nanos] = [2, 3];
    let decimal = |digits: u8, scale: u8| (Some(5), Some(empty().structure(5, empty().int(1, scale as i32).int(2, digits as i32))));
    let (old, new) = match ty {
        Type::Text if is_text => (Some(0), Some(empty().structure(1, empty()))),
        Type::Json if is_text => (Some(19), Some(empty().structure(12, empty()))),
        Type::UInt64 => (Some(14), Some(empty().structure(10, empty().byte(1, 64).boolean(2, false)))),
        Type::Date => (Some(6), Some(empty().structure(6, empty()))),
        // Many readers only know the old way, which is always about UTC. So the format says that local times have to look like that as well.
        Type::Time => (Some(8), Some(empty().structure(7, of_time(false, micros)))),
        Type::TimeNs => (None, Some(empty().structure(7, of_time(false, nanos)))),
        Type::Timestamp => (Some(10), Some(empty().structure(8, of_time(false, micros)))),
        Type::TimestampNs => (None, Some(empty().structure(8, of_time(false, nanos)))),
        Type::TimestampTz(_) => (Some(10), Some(empty().structure(8, of_time(true, micros)))),
        Type::TimestampTzNs(_) => (None, Some(empty().structure(8, of_time(true, nanos)))),
        Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } => decimal(digits, scale),
        Type::Interval(_) => (Some(21), None),
        _ => (None, None),
    };
    let digits = if let Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } = ty { Some((scale, digits)) } else { None };
    let len = if let Physical::Fixed(len) = physical { Some(len as i32) } else { None };
    empty()
        .int(1, physical.number())
        .maybe(len, |element, len| element.int(2, len))
        .int(3, OPTIONAL)
        .binary(4, name.as_bytes())
        .maybe(old, |element, old| element.int(6, old))
        .maybe(digits, |element, (scale, digits)| element.int(7, scale as i32).int(8, digits as i32))
        .maybe(new, |element, new| element.structure(10, new))
}

/// What's written about a row group.
pub struct RowGroup {
    pub rows: usize,
    /// Where it starts in the file.
    pub start: usize,
    pub columns: Vec<ColumnChunk>,
}

/// All places are counted from the start of the row group until it's in the footer.
pub struct ColumnChunk {
    pub encodings: Vec<i32>,
    pub codec: i32,
    /// With nulls, and with empty lists.
    pub values: usize,
    pub uncompressed: usize,
    pub compressed: usize,
    pub first_page: usize,
    pub dictionary: Option<usize>,
    pub statistics: Struct,
}

/// Everything after the last row group.
pub fn footer(fields: &[Field], are_texts: &[bool], row_groups: Vec<RowGroup>) -> Vec<u8> {
    let root = Struct::default().binary(4, b"schema").int(5, fields.len() as i32);
    let schema: Vec<Struct> = [root].into_iter().chain(fields.iter().zip(are_texts).flat_map(|(field, is_text)| field.schema(*is_text))).collect();
    let rows: usize = row_groups.iter().map(|group| group.rows).sum();
    let groups = row_groups.into_iter().map(|group| group.metadata(fields)).collect();
    let orders = fields.iter().map(|_| Struct::default().structure(1, Struct::default())).collect();
    let footer = Struct::default()
        .int(1, 1)
        .structures(2, schema)
        .long(3, rows as i64)
        .structures(4, groups)
        .binary(6, concat!("sqlasm version ", env!("CARGO_PKG_VERSION"), " (build 1)").as_bytes())
        .structures(7, orders)
        .finish();
    let len = (footer.len() as u32).to_le_bytes();
    [&footer[..], &len, MAGIC].concat()
}

/// At the start and at the end of each file.
pub const MAGIC: &[u8] = b"PAR1";

impl RowGroup {
    fn metadata(self, fields: &[Field]) -> Struct {
        let RowGroup { rows, start, columns } = self;
        let sizes = |size: fn(&ColumnChunk) -> usize| columns.iter().map(size).sum::<usize>() as i64;
        let (uncompressed, compressed) = (sizes(|column| column.uncompressed), sizes(|column| column.compressed));
        let of_column = |(field, column): (&Field, ColumnChunk)| {
            let ty = Physical::of(field.ty).number();
            let first = start + column.dictionary.unwrap_or(column.first_page);
            let metadata = Struct::default()
                .int(1, ty)
                .ints(2, &column.encodings)
                .texts(3, &field.path())
                .int(4, column.codec)
                .long(5, column.values as i64)
                .long(6, column.uncompressed as i64)
                .long(7, column.compressed as i64)
                .long(9, (start + column.first_page) as i64)
                .maybe(column.dictionary, |metadata, place| metadata.long(11, (start + place) as i64))
                .structure(12, column.statistics);
            Struct::default().long(2, first as i64).structure(3, metadata)
        };
        let columns = fields.iter().zip(columns).map(of_column).collect();
        Struct::default().structures(1, columns).long(2, uncompressed).long(3, rows as i64).long(5, start as i64).long(6, compressed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_of_decimals() {
        assert_eq!([1, 2, 3, 9, 18, 19, 38].map(bytes_for), [1, 1, 2, 4, 8, 9, 16]);
    }
}
