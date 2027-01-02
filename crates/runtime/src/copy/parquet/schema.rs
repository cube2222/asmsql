//! What a Parquet file says about its columns, and the end of the file with that.

use super::{arrow, index::{PagePlace, of_places}, thrift::Struct};
use compiler::{SmallInt, StructFields, Type, UUID_LEN};
use std::ops::RangeFrom;

/// Numbers in `parquet.thrift`.
const REQUIRED: i32 = 0;
const OPTIONAL: i32 = 1;
const REPEATED: i32 = 2;

/// How the values of a column are stored.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Physical {
    Boolean,
    Int32,
    Int64,
    /// The same bits as in the ones above, but without a sign.
    UInt32,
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
            Type::Small(SmallInt::UInt32) => Physical::UInt32,
            Type::Small(_) => Physical::Int32,
            Type::UInt64 => Physical::UInt64,
            Type::Float32 => Physical::Float,
            Type::Float64 => Physical::Double,
            Type::Text | Type::Blob | Type::Json => Physical::Bytes,
            Type::Interval(_) => Physical::Fixed(12),
            Type::Uuid => Physical::Fixed(UUID_LEN),
            // Files can't have them as numbers with 64 bits, also if all of them would fit.
            Type::Decimal { digits: digits @ 19.., .. } | Type::LargeDecimal { digits, .. } => Physical::Fixed(bytes_for(digits)),
            Type::List(of) | Type::Array((of, _)) => Physical::of(*of),
            _ => Physical::Int64,
        }
    }

    pub fn number(self) -> i32 {
        match self {
            Physical::Boolean => 0,
            Physical::Int32 | Physical::UInt32 => 1,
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

/// A column of the file. If it's a struct, there are others in it.
#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub ty: Type,
}

/// A column with values. These can be in lists and structs, which are then a part of the column.
#[derive(Clone, Debug)]
pub struct Leaf {
    /// Where the values are in the schema.
    pub path: Vec<String>,
    /// What's around each of them, from the outside to the inside.
    pub around: Vec<Around>,
    /// Their type, without anything around them.
    pub ty: Type,
    /// Whether they can be null. The keys of a map can't.
    pub is_optional: bool,
    /// Which column of the rows has them, or lists of them.
    pub column: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Around {
    /// Or a map.
    List { is_optional: bool },
    /// With the column of the rows that says whether the struct is there. Within lists, it has lists of that.
    Struct { column: usize, is_optional: bool },
}

impl Around {
    /// How much it adds to the largest definition level.
    pub fn levels(self) -> usize {
        match self {
            Around::List { is_optional } => 1 + is_optional as usize,
            Around::Struct { is_optional, .. } => is_optional as usize,
        }
    }
}

/// What the fields of a struct are called. They have no names in a row, where these are the ones of DuckDB.
pub fn names(of: &StructFields) -> impl Iterator<Item = (String, Type)> {
    of.fields.iter().enumerate().map(|(number, (name, ty))| (if name.is_empty() { format!("element{}", number + 1) } else { name.clone() }, *ty))
}

impl Leaf {
    /// Those of all fields, whose rows have [all of their parts](Type::stored_types) next to each other.
    pub fn of(fields: &[Field]) -> Vec<Leaf> {
        let (mut leaves, mut columns) = (vec![], 0..);
        fields.iter().for_each(|Field { name, ty }| Leaf::add((vec![name.clone()], vec![]), *ty, true, &mut columns, &mut leaves));
        leaves
    }

    /// `place` is its path, and what's around it.
    fn add(place: (Vec<String>, Vec<Around>), ty: Type, is_optional: bool, columns: &mut RangeFrom<usize>, to: &mut Vec<Leaf>) {
        let mut column = || columns.next().expect("there are enough numbers");
        let within = |names: &[&str], around: Around| ([place.0.clone(), names.iter().map(|name| name.to_string()).collect()].concat(), [&place.1[..], &[around]].concat());
        match ty {
            Type::List(of) | Type::Array((of, _)) => Leaf::add(within(&["list", "element"], Around::List { is_optional }), *of, true, columns, to),
            Type::Map((key, value)) => {
                Leaf::add(within(&["key_value", "key"], Around::List { is_optional }), *key, false, columns, to);
                Leaf::add(within(&["key_value", "value"], Around::List { is_optional }), *value, true, columns, to);
            }
            Type::Struct(of) => {
                let around = Around::Struct { column: column(), is_optional };
                names(of).for_each(|(name, ty)| Leaf::add(within(&[&name], around), ty, true, columns, to));
            }
            _ => to.push(Leaf { path: place.0, around: place.1, ty, is_optional, column: column() }),
        }
    }
}

/// Adds everything in the schema that belongs to a column, where `repetition` says whether it can be null. `are_texts` says for each column with values whether all of its texts
/// are valid UTF-8. Otherwise, they are bytes for the reader.
fn add_schema(name: &str, ty: Type, repetition: i32, are_texts: &mut impl Iterator<Item = bool>, elements: &mut Vec<Struct>) {
    let group = |repetition: i32, name: &str, children: usize| Struct::default().int(3, repetition).binary(4, name.as_bytes()).int(5, children as i32);
    match ty {
        // That all of them have the same length is somewhere else, see [`arrow`].
        Type::List(of) | Type::Array((of, _)) => {
            elements.push(group(repetition, name, 1).int(6, 3).structure(10, Struct::default().structure(3, Struct::default())));
            elements.push(group(REPEATED, "list", 1));
            add_schema("element", *of, OPTIONAL, are_texts, elements);
        }
        Type::Map((key, value)) => {
            elements.push(group(repetition, name, 1).int(6, 1).structure(10, Struct::default().structure(2, Struct::default())));
            elements.push(group(REPEATED, "key_value", 2));
            add_schema("key", *key, REQUIRED, are_texts, elements);
            add_schema("value", *value, OPTIONAL, are_texts, elements);
        }
        Type::Struct(of) => {
            elements.push(group(repetition, name, of.fields.len()));
            names(of).for_each(|(name, ty)| add_schema(&name, ty, OPTIONAL, are_texts, elements));
        }
        _ => elements.push(leaf(name, ty, repetition, are_texts.next().expect("there's one for each column"))),
    }
}

/// A column with values, with its type in the old way and in the new one.
fn leaf(name: &str, ty: Type, repetition: i32, is_text: bool) -> Struct {
    let physical = Physical::of(ty);
    let empty = Struct::default;
    let of_time = |is_utc: bool, unit: u8| empty().boolean(1, is_utc).structure(2, empty().structure(unit, empty()));
    let [micros, nanos] = [2, 3];
    let decimal = |digits: u8, scale: u8| (Some(5), Some(empty().structure(5, empty().int(1, scale as i32).int(2, digits as i32))));
    let integer = |old: i32, bits: u8, is_signed: bool| (Some(old), Some(empty().structure(10, empty().byte(1, bits).boolean(2, is_signed))));
    let (old, new) = match ty {
        Type::Text if is_text => (Some(0), Some(empty().structure(1, empty()))),
        Type::Json if is_text => (Some(19), Some(empty().structure(12, empty()))),
        Type::UInt64 => integer(14, 64, false),
        Type::Small(small) => match small {
            SmallInt::UInt8 => integer(11, 8, false),
            SmallInt::UInt16 => integer(12, 16, false),
            SmallInt::UInt32 => integer(13, 32, false),
            SmallInt::Int8 => integer(15, 8, true),
            SmallInt::Int16 => integer(16, 16, true),
        },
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
        Type::Uuid => (None, Some(empty().structure(14, empty()))),
        _ => (None, None),
    };
    let digits = if let Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } = ty { Some((scale, digits)) } else { None };
    let len = if let Physical::Fixed(len) = physical { Some(len as i32) } else { None };
    empty()
        .int(1, physical.number())
        .maybe(len, |element, len| element.int(2, len))
        .int(3, repetition)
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
    pub dictionary: Option<usize>,
    pub statistics: Struct,
    /// Of the pages with values. There's always one.
    pub places: Vec<PagePlace>,
    /// What's in these pages, already as bytes.
    pub contents: Option<Vec<u8>>,
    /// The Bloom filter.
    pub filter: Option<Part>,
}

/// Where something is, and how many bytes it has.
pub type Part = (usize, usize);

/// Everything after the last row group, which ends here.
pub fn end(fields: &[Field], are_texts: &[bool], mut row_groups: Vec<RowGroup>, at: usize) -> Vec<u8> {
    let mut indexes = vec![];
    let mut add = |index: Vec<u8>| {
        let part = (at + indexes.len(), index.len());
        indexes.extend(index);
        part
    };
    // All contents come first, because they say which of the places are needed.
    let contents: Vec<Vec<Option<Part>>> = row_groups.iter_mut().map(|group| group.columns.iter_mut().map(|column| column.contents.take().map(&mut add)).collect()).collect();
    let places: Vec<Vec<Part>> = row_groups.iter().map(|group| group.columns.iter().map(|column| add(of_places(&column.places, group.start))).collect()).collect();

    let root = Struct::default().binary(4, b"schema").int(5, fields.len() as i32);
    let arrow = arrow::schema(fields, are_texts).map(|schema| vec![Struct::default().binary(1, arrow::KEY.as_bytes()).binary(2, schema.as_bytes())]);
    let (mut schema, mut are_texts) = (vec![root], are_texts.iter().copied());
    fields.iter().for_each(|Field { name, ty }| add_schema(name, *ty, OPTIONAL, &mut are_texts, &mut schema));
    let leaves = Leaf::of(fields);
    let rows: usize = row_groups.iter().map(|group| group.rows).sum();
    let groups = row_groups.into_iter().zip(contents.iter().zip(&places)).map(|(group, (contents, places))| group.metadata(&leaves, contents, places)).collect();
    let orders = leaves.iter().map(|_| Struct::default().structure(1, Struct::default())).collect();
    let footer = Struct::default()
        .int(1, 1)
        .structures(2, schema)
        .long(3, rows as i64)
        .structures(4, groups)
        .maybe(arrow, |footer, arrow| footer.structures(5, arrow))
        .binary(6, concat!("asmsql version ", env!("CARGO_PKG_VERSION"), " (build 1)").as_bytes())
        .structures(7, orders)
        .finish();
    let len = (footer.len() as u32).to_le_bytes();
    [&indexes[..], &footer, &len, MAGIC].concat()
}

/// At the start and at the end of each file.
pub const MAGIC: &[u8] = b"PAR1";

impl RowGroup {
    fn metadata(self, leaves: &[Leaf], contents: &[Option<Part>], places: &[Part]) -> Struct {
        let RowGroup { rows, start, columns } = self;
        let sizes = |size: fn(&ColumnChunk) -> usize| columns.iter().map(size).sum::<usize>() as i64;
        let (uncompressed, compressed) = (sizes(|column| column.uncompressed), sizes(|column| column.compressed));
        let of_column = |((leaf, column), (contents, places)): ((&Leaf, ColumnChunk), (&Option<Part>, &Part))| {
            let ty = Physical::of(leaf.ty).number();
            let first_page = column.places[0].start;
            let first = start + column.dictionary.unwrap_or(first_page);
            let metadata = Struct::default()
                .int(1, ty)
                .ints(2, &column.encodings)
                .binaries(3, &leaf.path)
                .int(4, column.codec)
                .long(5, column.values as i64)
                .long(6, column.uncompressed as i64)
                .long(7, column.compressed as i64)
                .long(9, (start + first_page) as i64)
                .maybe(column.dictionary, |metadata, place| metadata.long(11, (start + place) as i64))
                .structure(12, column.statistics)
                .maybe(column.filter, |metadata, (at, len)| metadata.long(14, (start + at) as i64).int(15, len as i32));
            Struct::default()
                .long(2, first as i64)
                .structure(3, metadata)
                .long(4, places.0 as i64)
                .int(5, places.1 as i32)
                .maybe(contents.as_ref(), |chunk, (start, len)| chunk.long(6, *start as i64).int(7, *len as i32))
        };
        let columns = leaves.iter().zip(columns).zip(contents.iter().zip(places)).map(of_column).collect();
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
