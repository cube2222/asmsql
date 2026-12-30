//! Footers and page headers.

use super::thrift::{Field, Reader};
use crate::{
    ColumnType, Error, Result, Type, Zone,
    broken::{broken, require},
    limit::{Counted, ReadMemory},
    zstd::Around,
};
use compiler::{Column, Condition, Conversion, IntervalKind, KeyCondition, SmallInt, TextCondition, TextKeyCondition, TimeUnit, float_order, intervals::IN_FILE, large::{LARGEST, to_bytes}, uuid};
use std::{
    ops::Range,
    sync::{Arc, Mutex},
};

/// What the footer says about a file.
pub struct Metadata {
    pub schema: Arc<FileSchema>,
    pub row_groups: Vec<RowGroup>,
    /// All of it, for the bounds of texts. Those of decimals with more than 18 digits come after it.
    footer: Vec<u8>,
}

/// The columns of a file. Most files of a table have the same ones, and then they share this.
pub struct FileSchema {
    pub columns: Vec<FileColumn>,
    /// How many of them have values.
    leaves: usize,
    /// As it's written.
    bytes: Vec<u8>,
}

/// All schemas of the files of a table.
#[derive(Default)]
pub struct Schemas(Mutex<Vec<Arc<FileSchema>>>);

impl Schemas {
    /// Usually, there's only one.
    fn of(&self, bytes: &[u8]) -> Arc<FileSchema> {
        let find = |all: &[Arc<FileSchema>]| all.iter().find(|schema| schema.bytes == bytes).cloned();
        if let Some(schema) = find(&self.0.lock().unwrap()) {
            return schema;
        }
        let schema = Arc::new(FileSchema::parse(bytes));
        let mut all = self.0.lock().unwrap();
        find(&all).unwrap_or_else(|| {
            all.push(schema.clone());
            schema
        })
    }
}

impl FileSchema {
    fn parse(bytes: &[u8]) -> Self {
        let elements = Reader::new(bytes).list(SchemaElement::parse);
        require(elements.iter().all(|element| element.children < elements.len()), "the schema has fewer columns than it says");
        let (mut at, mut leaves) = (1, 0);
        let columns = (0..elements.first().map_or(0, |root| root.children)).map(|_| FileColumn::next(&elements, &mut at, &mut leaves, &Nesting::default(), 0)).collect();
        FileSchema { columns, leaves, bytes: bytes.into() }
    }

    pub fn is_same(&self, other: &FileSchema) -> bool {
        std::ptr::eq(self, other) || self.bytes == other.bytes
    }

    /// The column with this name. Usually, all files of a table have it in the same place.
    pub fn column(&self, place: usize, name: &str) -> Option<&FileColumn> {
        self.columns.get(place).filter(|column| column.name == name).or_else(|| find_column(&self.columns, name))
    }
}

/// The one with this name. Only capital letters can be different, if there's none that's exactly the same.
pub fn find_column<'c>(columns: &'c [FileColumn], name: &str) -> Option<&'c FileColumn> {
    columns.iter().find(|column| column.name == name).or_else(|| columns.iter().find(|column| column.name.eq_ignore_ascii_case(name)))
}

/// A column, or a field of a struct.
pub struct FileColumn {
    pub name: String,
    /// Or why we can't read it, as in [`UnsupportedColumn`](compiler::UnsupportedColumn).
    pub content: Possible<ColumnContent>,
}

type Possible<T> = std::result::Result<T, &'static str>;

pub enum ColumnContent {
    Values(Leaf),
    /// Structs, or lists of them. Their fields are columns of their own in the file, which also have these lists.
    Struct { is_there: Presence, fields: Vec<FileColumn> },
    /// Maps, within so many lists. The first one of these is about the keys, and the second one about the values. Both have one more list.
    Map { lists: usize, entries: Vec<FileColumn> },
}

/// A column with values.
pub struct Leaf {
    pub ty: Type,
    /// The type in SQL, which can be [smaller](Type::Small).
    pub declared: Type,
    /// Its number among all of the file.
    pub number: usize,
    pub physical: Physical,
    /// If a number means something else than what we store.
    pub conversion: Option<Conversion>,
    /// The definition level of a value. It's 0 if all of them are there.
    pub level: u8,
    /// If it has lists, or is in some.
    pub nesting: Option<Nesting>,
}

/// Where to find out whether a struct is there.
#[derive(Clone, Debug, PartialEq)]
pub struct Presence {
    /// From which definition level on it is. If that's 0, it always is.
    pub level: u8,
    /// The lists that the struct is in, the outermost first.
    pub lists: Vec<ListLevels>,
    /// The columns of everything in the struct, which all say that. Each one with the definition level of its values, and how many lists these are in.
    pub leaves: Vec<(usize, u8, u8)>,
}

/// What the levels of a column with lists mean. Each value has two: the repetition level is 0 at the start of a row, 1 if the outermost list goes on, 2 if that's the
/// one inside of it, and so on. The definition level says how much of what's around the value is there.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Nesting {
    /// The definition level of a value that isn't null.
    pub value: u8,
    /// For each list, the outermost first.
    pub lists: Vec<ListLevels>,
}

/// From which definition level a list isn't null, and from which it isn't empty.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListLevels {
    pub present: u8,
    pub filled: u8,
}

/// The most lists in lists that a column can have. Each of them can add two levels, which have to fit in a byte.
const MOST_NESTED: usize = 60;

/// How a file stores the values of a column, unless they are delta-packed. If they are bytes and stand for decimals, the
/// most significant one comes first.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Physical {
    /// One bit for each value, for true and false.
    Bit,
    /// Or a float of the same size, like the next one.
    Int32,
    Int64,
    /// Only for old timestamps, see [`TimeUnit::Julian`].
    Int96,
    /// The same number of bytes for all values.
    FixedBytes(usize),
    /// Each value comes after its length, which has 4 bytes.
    Bytes,
}

/// The number in the bytes of a decimal. Its most significant bytes are lost if it doesn't fit.
pub fn big_endian(bytes: &[u8]) -> i64 {
    let is_negative = bytes.first().is_some_and(|b| *b >= 0x80);
    bytes.iter().fold(-(is_negative as i64), |value, byte| value << 8 | *byte as i64)
}

/// The same with 128 bits.
pub fn wide(bytes: &[u8]) -> i128 {
    let is_negative = bytes.first().is_some_and(|b| *b >= 0x80);
    bytes.iter().fold(-(is_negative as i128), |value, byte| value << 8 | *byte as i128)
}

pub struct RowGroup {
    pub rows: usize,
    chunks: Vec<Chunk>,
}

struct Chunk {
    /// The number of its physical type.
    ty: i64,
    codec: i64,
    range: Range<u64>,
    /// How many bytes its pages have in total after decompressing them, or 0 if the file doesn't say so. Nothing relies on that.
    uncompressed_len: u64,
    statistics: Statistics,
    /// Where its Bloom filter is, together with its header. Older files don't say how long it is, and then we don't use it.
    filter: Option<Range<u64>>,
    index: Option<PageIndex>,
}

/// Where a file has more about each page of a column.
#[derive(Clone, Debug, PartialEq)]
pub struct PageIndex {
    /// The smallest and largest values. Some files don't have them.
    pub bounds: Option<Range<u64>>,
    /// The places of the pages, and how many rows come before each of them.
    pub places: Range<u64>,
}

impl PageIndex {
    /// If there's only one, the footer says the same about it. Its place takes at most 18 bytes, together with what's around it: two numbers with up to 5 bytes, its first row, and 7 more.
    pub fn has_several_pages(&self) -> bool {
        self.bounds.is_some() && self.places.end - self.places.start > 18
    }
}

/// The smallest and largest value of each page of a column.
pub struct PageBounds {
    /// How many rows each of them has.
    pages: Vec<(usize, Statistics)>,
    /// Where their texts are.
    texts: Vec<u8>,
}

/// About some rows of a column: those of a row group, or of a page.
#[derive(Clone, Copy, Default)]
struct Statistics {
    /// The smallest and largest value, or a bound for it, or for the order of floats. They don't mean anything for text and
    /// for types that we can't read.
    min: Option<i64>,
    max: Option<i64>,
    nulls: Option<usize>,
    /// Whether there really are such values. If a file doesn't say that, they could be lower and higher.
    are_exact: bool,
    /// The same bounds as bytes: where they start in the footer or the index, and how many there are. Writers shorten long texts there,
    /// and make up for it by choosing a larger one as the largest, so they are still bounds.
    min_text: Option<(u32, u32)>,
    max_text: Option<(u32, u32)>,
}

/// The smallest or largest value as a number. This is always inlined, because every query reads the bounds of all columns in all row groups.
#[inline(always)]
fn bound(bytes: Option<&[u8]>, ty: i64) -> Option<i64> {
    let bytes = bytes?;
    // A bound that is NaN doesn't say anything.
    let order = |bits: i64, stored: ColumnType| Some(float_order(bits, stored)).filter(|order| *order <= stored.infinity());
    match ty {
        BOOLEAN => bytes.first().map(|byte| (*byte != 0) as i64),
        INT32 => bytes.try_into().map(|b| i32::from_le_bytes(b) as i64).ok(),
        INT64 => bytes.try_into().map(i64::from_le_bytes).ok(),
        FLOAT => bytes.try_into().ok().and_then(|b| order(i32::from_le_bytes(b) as i64, ColumnType::Int32)),
        DOUBLE => bytes.try_into().ok().and_then(|b| order(i64::from_le_bytes(b), ColumnType::Int64)),
        // Writers don't agree on their order.
        INT96 => None,
        _ => Some(big_endian(bytes)),
    }
}

impl Statistics {
    /// `ty` is the number of the physical type.
    fn parse(r: &mut Reader, ty: i64) -> Self {
        // The largest and the smallest value.
        let (mut older, mut newer, mut places, mut nulls) = ([None; 2], [None; 2], [None; 2], None);
        let mut exact = 0;
        let mut field = Field::default();
        while r.next(&mut field) {
            let bound = match field.id {
                1 | 2 => &mut older[field.id as usize - 1],
                5 | 6 => &mut newer[field.id as usize - 5],
                3 => {
                    nulls = Some(r.large_size() as usize);
                    continue;
                }
                // A boolean is a part of the field itself.
                7 | 8 => {
                    exact += field.kind.is_true() as usize;
                    continue;
                }
                _ => {
                    r.skip(field.kind);
                    continue;
                }
            };
            let len = r.varint() as usize;
            if field.id >= 5 {
                places[field.id as usize - 5] = Some((r.pos as u32, len as u32));
            }
            *bound = Some(r.bytes(len));
        }
        // Older writers only have the older fields. For bytes, they didn't agree on the order.
        let older = if matches!(ty, BOOLEAN | INT32 | INT64) { older } else { [None; 2] };
        let (max, min) = (bound(newer[0].or(older[0]), ty), bound(newer[1].or(older[1]), ty));
        let [max_text, min_text] = places;
        Statistics { min, max, nulls, are_exact: exact == 2, min_text, max_text }
    }

    /// Changes them in the same way as the values of a column that isn't in a list.
    fn adapt(&mut self, ty: Type, conversion: Option<Conversion>, texts: &mut Vec<u8>) {
        if conversion == Some(Conversion::Uuid) {
            self.of_uuids(texts);
        } else if let Some(conversion) = conversion {
            self.convert(conversion);
        } else if ty.can_be_large() {
            self.of_long_decimals(texts);
        } else if let Type::Interval(_) = ty {
            // The format doesn't say how they are ordered.
            *self = Statistics { nulls: self.nulls, ..Statistics::default() };
        }
    }

    /// For decimals with more than 18 digits. Bounds beyond 64 bits become the first or the last number, see [`Bounds`](crate::Bounds). As texts, they're the same as the
    /// [values](compiler::large), which isn't how the file stores them.
    fn of_long_decimals(&mut self, texts: &mut Vec<u8>) {
        let [min, max] = [self.min_text, self.max_text].map(|place| {
            let (start, len) = place?;
            Some(wide(&texts[start as usize..][..len as usize])).filter(|number| number.unsigned_abs() <= LARGEST as u128)
        });
        let in_64_bits = |number: i128| number.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
        (self.min, self.max) = (min.map(in_64_bits), max.map(in_64_bits));
        [self.min_text, self.max_text] = [min, max].map(|number| {
            let (start, bytes) = (u32::try_from(texts.len()).ok()?, to_bytes(number?));
            texts.extend(&bytes);
            Some((start, bytes.len() as u32))
        });
    }

    /// As texts, UUIDs have the same order. Writers can shorten bounds, and then zeros after them are right for both.
    fn of_uuids(&mut self, texts: &mut Vec<u8>) {
        (self.min, self.max) = (None, None);
        for place in [&mut self.min_text, &mut self.max_text] {
            *place = place.and_then(|(from, len)| {
                let mut bytes = [0; uuid::IN_FILE];
                bytes.get_mut(..len as usize)?.copy_from_slice(&texts[from as usize..][..len as usize]);
                let start = u32::try_from(texts.len()).ok()?;
                texts.extend(uuid::to_text(bytes));
                Some((start, uuid::LEN as u32))
            });
        }
    }

    fn convert(&mut self, conversion: Conversion) {
        for bound in [&mut self.min, &mut self.max] {
            *bound = bound.and_then(|value| match conversion {
                Conversion::Time(TimeUnit::Milliseconds) => value.checked_mul(1000),
                Conversion::Time(TimeUnit::Julian) | Conversion::Uuid => None,
                Conversion::Unsigned32 => Some(value as u32 as i64),
                Conversion::Unsigned64 => Some(value ^ i64::MIN),
            });
        }
        // Older writers compared them as if they had a sign. That's only the same if all of them have the same first bit, and otherwise, the bounds are the wrong way around now.
        let is_unsigned = matches!(conversion, Conversion::Unsigned32 | Conversion::Unsigned64);
        if is_unsigned && !self.min.zip(self.max).is_some_and(|(min, max)| min <= max) {
            (self.min, self.max) = (None, None);
        }
    }

    /// Whether the condition can be true for any of so many rows. It never is for nulls.
    ///
    /// Some writers don't mention NaN, which is larger than everything else. DuckDB and DataFusion then skip it as well.
    fn can_match(&self, rows: usize, condition: &Condition) -> bool {
        self.nulls != Some(rows) && condition.can_hold(self.min.unwrap_or(i64::MIN), self.max.unwrap_or(i64::MAX))
    }

    /// The same for the keys of another table.
    fn can_match_key(&self, rows: usize, condition: &KeyCondition) -> bool {
        self.nulls != Some(rows) && condition.can_hold(self.min.unwrap_or(i64::MIN), self.max.unwrap_or(i64::MAX))
    }

    /// Bounds for the values, or `None` if there are only nulls.
    fn values(&self, rows: usize, ty: Type) -> Option<(i64, i64)> {
        let widest = Column::widest(ty);
        match ty {
            _ if self.nulls == Some(rows) => None,
            _ if ty.is_text() => Some(widest),
            // Others rely on these bounds, so they have to include a NaN that the writer didn't mention.
            _ if ty.is_float() => Some((self.min.unwrap_or(widest.0), widest.1)),
            _ => Some((self.min.unwrap_or(widest.0), self.max.unwrap_or(widest.1))),
        }
    }

    /// The same for a column with text, as far as they are known. `all` is where the texts are.
    fn texts<'t>(&self, rows: usize, all: &'t [u8]) -> Option<[Option<&'t [u8]>; 2]> {
        let text = |place: Option<(u32, u32)>| place.map(|(start, len)| &all[start as usize..][..len as usize]);
        (self.nulls != Some(rows)).then(|| [text(self.min_text), text(self.max_text)])
    }
}

impl PageBounds {
    pub fn can_match(&self, page: usize, condition: &Condition) -> bool {
        let (rows, statistics) = &self.pages[page];
        statistics.can_match(*rows, condition)
    }

    pub fn can_match_key(&self, page: usize, condition: &KeyCondition) -> bool {
        let (rows, statistics) = &self.pages[page];
        statistics.can_match_key(*rows, condition)
    }

    /// See [`RowGroup::values`].
    pub fn values(&self, page: usize, ty: Type) -> Option<(i64, i64)> {
        let (rows, statistics) = &self.pages[page];
        statistics.values(*rows, ty)
    }

    /// See [`Metadata::texts`].
    pub fn texts(&self, page: usize) -> Option<[Option<&[u8]>; 2]> {
        let (rows, statistics) = &self.pages[page];
        statistics.texts(*rows, &self.texts)
    }

    pub fn can_have_nulls(&self, page: usize) -> bool {
        self.pages[page].1.nulls != Some(0)
    }
}

/// The end of a file: the footer's length, and a magic number.
pub const TAIL: usize = 8;

/// The length of the footer, given the last bytes of the file.
pub fn footer_len(end: &[u8]) -> Result<usize> {
    match end {
        [.., a, b, c, d, b'P', b'A', b'R', b'1'] => Ok(u32::from_le_bytes([*a, *b, *c, *d]) as usize),
        _ => Err(Error::File("not a Parquet file".into())),
    }
}

/// The most rows of a table. No number of rows or bytes gets anywhere near 64 bits then.
const MOST_ROWS: usize = 1 << 48;

impl Metadata {
    /// `size` is the size of the file.
    pub fn parse(footer: &[u8], size: u64, schemas: &Schemas) -> Self {
        let mut r = Reader::new(footer);
        // The number of items in an empty list.
        let (mut schema, mut row_groups) = (&[0][..], vec![]);
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                2 => {
                    let start = r.pos;
                    r.skip(field.kind);
                    schema = &footer[start..r.pos];
                }
                4 => row_groups = r.list(RowGroup::parse),
                _ => r.skip(field.kind),
            }
        }
        // Some writers write row groups without rows, whose offsets don't mean anything.
        row_groups.retain(|group| group.rows > 0);
        require(row_groups.iter().try_fold(0, |all: usize, group| all.checked_add(group.rows)).is_some_and(|all| all <= MOST_ROWS), "it has too many rows");
        let ranges = row_groups.iter().flat_map(|group| &group.chunks).map(|chunk| &chunk.range);
        ranges.for_each(|range| require(range.end <= size, "a column isn't inside of the file"));
        // Nobody needs these.
        for chunk in row_groups.iter_mut().flat_map(|group| &mut group.chunks) {
            let is_inside = |range: &Range<u64>| range.end <= size;
            chunk.filter = chunk.filter.take().filter(is_inside);
            chunk.index = chunk.index.take().filter(|index| is_inside(&index.places) && index.bounds.as_ref().is_none_or(is_inside));
        }

        let (schema, mut footer) = (schemas.of(schema), footer.to_vec());
        for leaf in schema.columns.iter().flat_map(FileColumn::leaves) {
            if leaf.nesting.is_some() {
                // They are about the values, and not about the lists.
                row_groups.iter_mut().for_each(|group| group.chunk_mut(leaf.number).statistics = Statistics::default());
            } else {
                row_groups.iter_mut().for_each(|group: &mut RowGroup| group.chunk_mut(leaf.number).statistics.adapt(leaf.ty, leaf.conversion, &mut footer));
            }
            let has_more_nulls = |group: &mut RowGroup| group.chunk_mut(leaf.number).statistics.nulls.is_some_and(|nulls| nulls > group.rows);
            require(!row_groups.iter_mut().any(has_more_nulls), "a column has more nulls than rows");
        }
        require(row_groups.iter().all(|group| group.chunks.len() >= schema.leaves), "a row group doesn't have all columns");
        Metadata { schema, row_groups, footer }
    }

    /// The part of the file with everything that it says about single pages. Writers put all of it together, right before the footer.
    pub fn indexes(&self) -> Range<u64> {
        let all = || self.row_groups.iter().flat_map(|group| &group.chunks).filter_map(|chunk| chunk.index.as_ref()).flat_map(|index| [Some(&index.places), index.bounds.as_ref()]).flatten();
        all().map(|range| range.start).min().unwrap_or(0)..all().map(|range| range.end).max().unwrap_or(0)
    }

    /// Like [`RowGroup::can_match`], for a column with text.
    pub fn can_match_text(&self, group: &RowGroup, condition: &TextCondition, leaf: usize) -> bool {
        self.texts(group, leaf).is_some_and(|[min, max]| condition.can_hold(min, max))
    }

    /// The same for the only texts that can pass.
    pub fn can_match_text_key(&self, group: &RowGroup, condition: &TextKeyCondition, leaf: usize) -> bool {
        self.texts(group, leaf).is_some_and(|[min, max]| condition.can_hold(min, max))
    }

    /// Bounds for the values of a column with text, as far as they are known. `None` if there are only nulls.
    pub fn texts(&self, group: &RowGroup, leaf: usize) -> Option<[Option<&[u8]>; 2]> {
        group.chunks[leaf].statistics.texts(group.rows, &self.footer)
    }
}

#[derive(Default)]
struct SchemaElement {
    name: String,
    /// The type of what's stored, and what it stands for. There's an older and a newer way to say the
    /// latter, and many files use both.
    physical: Option<i64>,
    converted: Option<i64>,
    logical: Option<Meaning>,
    /// The size of a value that consists of bytes.
    len: i64,
    /// Only for decimals, together with the older way to declare them.
    decimal: Decimal,
    repetition: Option<i64>,
    children: usize,
}

/// What a stored number stands for.
#[derive(Clone, Copy, PartialEq)]
enum Meaning {
    Itself,
    /// Itself, but only the numbers of a smaller type.
    Small(SmallInt),
    /// A number without a sign, with this many bits. The largest ones look like negative ones.
    Unsigned32,
    Unsigned64,
    Text,
    Json,
    Date,
    /// Microseconds, unless there's another unit. They are either moments in UTC, or local times that don't say where.
    Timestamp { unit: Option<TimeUnit>, is_utc: bool },
    Nanoseconds { is_utc: bool },
    /// The time of a day, in microseconds unless there's another unit. Whether it's in UTC doesn't matter, because nobody can change that without a date.
    Time { unit: Option<TimeUnit> },
    TimeNs,
    Decimal(Decimal),
    /// Months, days and milliseconds.
    Interval,
    Uuid,
    /// What's in it are the values of a list.
    List,
    /// What's in it are keys with their values.
    Map,
    Other,
}

#[derive(Clone, Copy, Default, PartialEq)]
struct Decimal {
    digits: i64,
    scale: i64,
}

impl Meaning {
    fn converted(number: i64, decimal: Decimal) -> Self {
        match number {
            // Also enumerations.
            0 | 4 => Meaning::Text,
            19 => Meaning::Json,
            3 => Meaning::List,
            // The second one was meant for what's in the first one, but some older writers only have that.
            1 | 2 => Meaning::Map,
            5 => Meaning::Decimal(decimal),
            6 => Meaning::Date,
            // These should be in UTC. But older programs also wrote local times like that, so nobody can tell, and as in DuckDB, they don't have a zone.
            9 => Meaning::Timestamp { unit: Some(TimeUnit::Milliseconds), is_utc: false },
            10 => Meaning::Timestamp { unit: None, is_utc: false },
            7 => Meaning::Time { unit: Some(TimeUnit::Milliseconds) },
            8 => Meaning::Time { unit: None },
            11 => Meaning::Small(SmallInt::UInt8),
            12 => Meaning::Small(SmallInt::UInt16),
            15 => Meaning::Small(SmallInt::Int8),
            16 => Meaning::Small(SmallInt::Int16),
            17 | 18 => Meaning::Itself,
            13 => Meaning::Unsigned32,
            14 => Meaning::Unsigned64,
            21 => Meaning::Interval,
            _ => Meaning::Other,
        }
    }

    /// Each logical type is a different field of the same struct.
    fn logical(r: &mut Reader) -> Self {
        let mut meaning = Meaning::Other;
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                1..=4 | 12 => {
                    meaning = match field.id {
                        2 => Meaning::Map,
                        3 => Meaning::List,
                        12 => Meaning::Json,
                        _ => Meaning::Text,
                    };
                    r.skip(field.kind);
                }
                5 => meaning = Meaning::decimal(r),
                6 => {
                    meaning = Meaning::Date;
                    r.skip(field.kind);
                }
                // Both have the same fields.
                7 => {
                    meaning = match Meaning::timestamp(r) {
                        Meaning::Timestamp { unit, .. } => Meaning::Time { unit },
                        Meaning::Nanoseconds { .. } => Meaning::TimeNs,
                        other => other,
                    }
                }
                8 => meaning = Meaning::timestamp(r),
                10 => meaning = Meaning::integer(r),
                14 => {
                    meaning = Meaning::Uuid;
                    r.skip(field.kind);
                }
                _ => r.skip(field.kind),
            }
        }
        meaning
    }

    fn decimal(r: &mut Reader) -> Self {
        let mut decimal = Decimal::default();
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                1 => decimal.scale = r.zigzag(),
                2 => decimal.digits = r.zigzag(),
                _ => r.skip(field.kind),
            }
        }
        Meaning::Decimal(decimal)
    }

    fn timestamp(r: &mut Reader) -> Self {
        let (mut meaning, mut are_utc, mut field) = (Meaning::Other, false, Field::default());
        while r.next(&mut field) {
            if field.id == 1 {
                are_utc = field.kind.is_true();
                continue;
            }
            if field.id != 2 {
                r.skip(field.kind);
                continue;
            }
            // Each unit is a different field without any content.
            let mut unit = Field::default();
            while r.next(&mut unit) {
                meaning = match unit.id {
                    1 => Meaning::Timestamp { unit: Some(TimeUnit::Milliseconds), is_utc: false },
                    2 => Meaning::Timestamp { unit: None, is_utc: false },
                    3 => Meaning::Nanoseconds { is_utc: false },
                    _ => Meaning::Other,
                };
                r.skip(unit.kind);
            }
        }
        meaning.with_utc(are_utc)
    }

    /// The same timestamps in UTC, or as local times.
    fn with_utc(self, is_utc: bool) -> Self {
        match self {
            Meaning::Timestamp { unit, .. } => Meaning::Timestamp { unit, is_utc },
            Meaning::Nanoseconds { .. } => Meaning::Nanoseconds { is_utc },
            other => other,
        }
    }

    fn integer(r: &mut Reader) -> Self {
        let (mut bits, mut signed) = (0, true);
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                1 => bits = r.byte(),
                2 => signed = field.kind.is_true(),
                _ => r.skip(field.kind),
            }
        }
        match (bits, signed) {
            (8, true) => Meaning::Small(SmallInt::Int8),
            (16, true) => Meaning::Small(SmallInt::Int16),
            (8, false) => Meaning::Small(SmallInt::UInt8),
            (16, false) => Meaning::Small(SmallInt::UInt16),
            (_, true) | (..32, false) => Meaning::Itself,
            (32, false) => Meaning::Unsigned32,
            (64, false) => Meaning::Unsigned64,
            _ => Meaning::Other,
        }
    }
}

impl SchemaElement {
    fn parse(r: &mut Reader) -> Self {
        let mut element = SchemaElement::default();
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                1 => element.physical = Some(r.zigzag()),
                2 => element.len = r.zigzag(),
                3 => element.repetition = Some(r.zigzag()),
                4 => element.name = r.string(),
                5 => element.children = r.size(),
                6 => element.converted = Some(r.zigzag()),
                7 => element.decimal.scale = r.zigzag(),
                8 => element.decimal.digits = r.zigzag(),
                10 => element.logical = Some(Meaning::logical(r)),
                _ => r.skip(field.kind),
            }
        }
        element
    }

    fn meaning(&self) -> Possible<Meaning> {
        let converted = self.converted.map(|number| Meaning::converted(number, self.decimal));
        match (converted, self.logical) {
            (Some(older), Some(newer)) if older != newer.with_utc(false) => Err("whose type is declared in two ways that contradict each other"),
            (older, newer) => Ok(newer.or(older).unwrap_or(Meaning::Itself)),
        }
    }

    /// See [`FileColumn::conversion`].
    fn conversion(&self) -> Option<Conversion> {
        match (self.physical, self.meaning()) {
            (Some(INT96), _) => Some(Conversion::Time(TimeUnit::Julian)),
            (_, Ok(Meaning::Timestamp { unit, .. } | Meaning::Time { unit })) => unit.map(Conversion::Time),
            (_, Ok(Meaning::Unsigned32)) => Some(Conversion::Unsigned32),
            (_, Ok(Meaning::Unsigned64)) => Some(Conversion::Unsigned64),
            (_, Ok(Meaning::Uuid)) => Some(Conversion::Uuid),
            _ => None,
        }
    }

    fn column_type(&self) -> Possible<Type> {
        const UNKNOWN: &str = "whose type can't be read yet";
        let meaning = self.meaning()?;
        match (self.physical.ok_or(UNKNOWN)?, meaning) {
            (BOOLEAN, Meaning::Itself) => Ok(Type::Boolean),
            (INT32, Meaning::Itself | Meaning::Small(_)) => Ok(Type::Int32),
            (INT64, Meaning::Itself | Meaning::Small(_)) | (INT32, Meaning::Unsigned32) => Ok(Type::Int64),
            (INT64, Meaning::Unsigned64) => Ok(Type::UInt64),
            (FLOAT, Meaning::Itself) => Ok(Type::Float32),
            (DOUBLE, Meaning::Itself) => Ok(Type::Float64),
            // Many files don't say that it's text.
            (BYTE_ARRAY, Meaning::Text | Meaning::Itself) => Ok(Type::Text),
            (BYTE_ARRAY, Meaning::Json) => Ok(Type::Json),
            (INT32, Meaning::Date) => Ok(Type::Date),
            (INT32, Meaning::Time { unit: Some(TimeUnit::Milliseconds) }) | (INT64, Meaning::Time { unit: None }) => Ok(Type::Time),
            (INT64, Meaning::TimeNs) => Ok(Type::TimeNs),
            // Nothing else was ever stored like the latter.
            (INT64, Meaning::Timestamp { is_utc: false, .. }) | (INT96, Meaning::Itself) => Ok(Type::Timestamp),
            (INT64, Meaning::Nanoseconds { is_utc: false }) => Ok(Type::TimestampNs),
            // The table has them in the zone of the session.
            (INT64, Meaning::Timestamp { .. }) => Ok(Type::TimestampTz(Zone::utc())),
            (INT64, Meaning::Nanoseconds { .. }) => Ok(Type::TimestampTzNs(Zone::utc())),
            (FIXED_LEN_BYTE_ARRAY, Meaning::Interval) if self.len == IN_FILE as i64 => Ok(Type::Interval(IntervalKind::Parts)),
            (FIXED_LEN_BYTE_ARRAY, Meaning::Uuid) if self.len == uuid::IN_FILE as i64 => Ok(Type::Text),
            (_, Meaning::Decimal(Decimal { digits: 39.., .. })) => Err("a decimal with more than 38 digits"),
            (_, Meaning::Decimal(Decimal { digits, scale })) if digits < 1 || !(0..=digits).contains(&scale) => Err("a decimal with an impossible number of digits"),
            (FIXED_LEN_BYTE_ARRAY, Meaning::Decimal(_)) if !(1..=i32::MAX as i64).contains(&self.len) => Err("a decimal with an impossible size"),
            // The specification rules this out.
            (INT32, Meaning::Decimal(Decimal { digits: 10.., .. })) => Err("a decimal with more digits than 32 bits can have"),
            (INT64, Meaning::Decimal(Decimal { digits: 19.., .. })) => Err("a decimal with more digits than 64 bits can have"),
            (INT32 | INT64 | BYTE_ARRAY | FIXED_LEN_BYTE_ARRAY, Meaning::Decimal(Decimal { digits, scale })) => {
                Ok(Type::Decimal { digits: digits as u8, scale: scale as u8 })
            }
            _ => Err(UNKNOWN),
        }
    }

    fn physical_type(&self) -> Physical {
        match self.physical {
            Some(BOOLEAN) => Physical::Bit,
            Some(INT32 | FLOAT) => Physical::Int32,
            Some(FIXED_LEN_BYTE_ARRAY) => Physical::FixedBytes(self.len as usize),
            Some(INT96) => Physical::Int96,
            Some(BYTE_ARRAY) => Physical::Bytes,
            // The others are only for types that we can't read.
            _ => Physical::Int64,
        }
    }
}

// The numbers of physical types.
const BOOLEAN: i64 = 0;
const INT32: i64 = 1;
const INT64: i64 = 2;
const INT96: i64 = 3;
const FLOAT: i64 = 4;
const DOUBLE: i64 = 5;
const BYTE_ARRAY: i64 = 6;
const FIXED_LEN_BYTE_ARRAY: i64 = 7;

const NESTED: &str = "which is nested";

/// How deep structs can be within each other. Each of them can add a level, as for [lists](MOST_NESTED).
const DEEPEST_STRUCT: usize = 60;

impl FileColumn {
    /// Moves past it, and past everything in it. `around` is what it's in, with this many structs.
    fn next(elements: &[SchemaElement], at: &mut usize, leaf: &mut usize, around: &Nesting, depth: usize) -> FileColumn {
        let element = element_at(elements, *at);
        let content = ColumnContent::of(elements, *at, *leaf, around.clone(), depth);
        *leaf += skip_element(elements, at);
        FileColumn { name: element.name.clone(), content }
    }

    /// All columns with values that can be read.
    fn leaves(&self) -> Vec<&Leaf> {
        match &self.content {
            Ok(ColumnContent::Values(leaf)) => vec![leaf],
            Ok(ColumnContent::Struct { fields, .. } | ColumnContent::Map { entries: fields, .. }) => fields.iter().flat_map(FileColumn::leaves).collect(),
            Err(_) => vec![],
        }
    }
}

impl ColumnContent {
    fn of(elements: &[SchemaElement], at: usize, leaf: usize, mut around: Nesting, depth: usize) -> Possible<ColumnContent> {
        match element_at(elements, at).repetition {
            // Without a declaration, it's still a list, but neither the list nor a value can be null.
            Some(2) => around.add_list()?,
            Some(1) => around.value += 1,
            _ => {}
        }
        ColumnContent::inside(elements, at, leaf, around, depth)
    }

    /// The same if `around` has what the element says about itself.
    fn inside(elements: &[SchemaElement], at: usize, leaf: usize, mut around: Nesting, depth: usize) -> Possible<ColumnContent> {
        let element = element_at(elements, at);
        if element.children == 0 {
            return Leaf::new(element, leaf, around).map(ColumnContent::Values);
        }
        match element.meaning()? {
            Meaning::Itself => ColumnContent::structs(elements, at, leaf, around, depth),
            Meaning::List if element.children == 1 => {
                let repeated = element_at(elements, at + 1);
                if repeated.repetition != Some(2) {
                    return Err(NESTED);
                }
                around.add_list()?;
                // The rules of the [format](https://github.com/apache/parquet-format/blob/master/LogicalTypes.md#lists) for older writers. In files from Avro, the values can be
                // lists right away.
                let is_value = repeated.children != 1
                    || repeated.meaning()? == Meaning::List
                    || repeated.name == "array"
                    || repeated.name == format!("{}_tuple", element.name)
                    || element_at(elements, at + 2).repetition == Some(2);
                if is_value { ColumnContent::inside(elements, at + 1, leaf, around, depth) } else { ColumnContent::of(elements, at + 2, leaf, around, depth) }
            }
            Meaning::Map if element.children == 1 => {
                let entries = element_at(elements, at + 1);
                if entries.repetition != Some(2) || entries.children != 2 {
                    return Err(NESTED);
                }
                let lists = around.lists.len();
                around.add_list()?;
                let (mut next, mut number) = (at + 2, leaf);
                let entries: Vec<FileColumn> = (0..2).map(|_| FileColumn::next(elements, &mut next, &mut number, &around, depth + 1)).collect();
                match entries.iter().find_map(|entry| entry.content.as_ref().err()) {
                    Some(reason) => Err(reason),
                    None => Ok(ColumnContent::Map { lists, entries }),
                }
            }
            _ => Err(NESTED),
        }
    }

    fn structs(elements: &[SchemaElement], at: usize, leaf: usize, around: Nesting, depth: usize) -> Possible<ColumnContent> {
        if depth == DEEPEST_STRUCT {
            return Err("which has too many structs in structs");
        }
        let leaves = leaves_in(elements, at, leaf, &around);
        let (mut next, mut number) = (at + 1, leaf);
        let fields: Vec<FileColumn> = (0..element_at(elements, at).children).map(|_| FileColumn::next(elements, &mut next, &mut number, &around, depth + 1)).collect();
        if fields.iter().all(|field| field.content.is_err()) {
            return Err("a struct without any field that can be read");
        }
        let Nesting { value: level, lists } = around;
        Ok(ColumnContent::Struct { is_there: Presence { level, lists, leaves }, fields })
    }
}

/// Finds all columns with values in a struct. See [`Presence::leaves`].
fn leaves_in(elements: &[SchemaElement], mut at: usize, mut leaf: usize, around: &Nesting) -> Vec<(usize, u8, u8)> {
    // How many elements are still to come in the ones around the current one, and which levels these have.
    let mut open = vec![(element_at(elements, at).children, around.value, around.lists.len() as u8)];
    let mut leaves = vec![];
    at += 1;
    while let Some((left, level, lists)) = open.last_mut() {
        if *left == 0 {
            open.pop();
            continue;
        }
        *left -= 1;
        let element = element_at(elements, at);
        at += 1;
        let is_repeated = element.repetition == Some(2);
        let (level, lists) = (level.saturating_add((is_repeated || element.repetition == Some(1)) as u8), lists.saturating_add(is_repeated as u8));
        if element.children == 0 {
            leaves.push((leaf, level, lists));
            leaf += 1;
        } else {
            open.push((element.children, level, lists));
        }
    }
    leaves
}

impl Nesting {
    fn add_list(&mut self) -> Possible<()> {
        if self.lists.len() == MOST_NESTED {
            return Err("which has too many lists in lists");
        }
        self.lists.push(ListLevels { present: self.value, filled: self.value + 1 });
        self.value += 1;
        Ok(())
    }
}

impl Leaf {
    fn new(element: &SchemaElement, number: usize, nesting: Nesting) -> Possible<Leaf> {
        let of = element.column_type()?;
        if !nesting.lists.is_empty() && of.can_be_large() {
            return Err("which has decimals with more than 18 digits in lists");
        }
        // The specification rules out others for larger numbers.
        let declared = match element.meaning()? {
            Meaning::Small(small) if of == Type::Int32 => Type::Small(small),
            Meaning::Unsigned32 => Type::Small(SmallInt::UInt32),
            _ => of,
        };
        let [ty, declared] = [of, declared].map(|of| nesting.lists.iter().fold(of, |ty, _| Type::list(ty)));
        Ok(Leaf { ty, declared, number, physical: element.physical_type(), conversion: element.conversion(), level: nesting.value, nesting: Some(nesting).filter(|nesting| !nesting.lists.is_empty()) })
    }
}

/// Moves past an element with everything nested in it, and returns how many columns that was.
fn skip_element(elements: &[SchemaElement], at: &mut usize) -> usize {
    let (mut left, mut columns) = (1, 0);
    while left > 0 {
        let children = element_at(elements, *at).children;
        *at += 1;
        left += children;
        left -= 1;
        columns += (children == 0) as usize;
    }
    columns
}

fn element_at(elements: &[SchemaElement], at: usize) -> &SchemaElement {
    elements.get(at).unwrap_or_else(|| broken("the schema has fewer columns than it says"))
}

impl Chunk {
    fn parse(r: &mut Reader) -> Self {
        let mut chunk = Chunk { ty: 0, codec: 0, range: 0..0, uncompressed_len: 0, statistics: Statistics::default(), filter: None, index: None };
        let (mut places, mut bounds) = ([0; 2], [0; 2]);
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                3 => chunk = Chunk::parse_metadata(r),
                4 | 5 => places[field.id as usize - 4] = r.zigzag(),
                6 | 7 => bounds[field.id as usize - 6] = r.zigzag(),
                _ => r.skip(field.kind),
            }
        }
        chunk.index = part_of_file(places).map(|places| PageIndex { bounds: part_of_file(bounds), places });
        chunk
    }

    fn parse_metadata(r: &mut Reader) -> Self {
        let (mut ty, mut codec, mut uncompressed_len, mut len, mut data, mut dictionary) = (0, 0, 0, 0, 0, 0);
        let (mut statistics, mut filter, mut filter_len) = (Statistics::default(), 0, 0);
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                1 => ty = r.zigzag(),
                4 => codec = r.zigzag(),
                6 => uncompressed_len = r.zigzag().max(0) as u64,
                7 => len = r.large_size(),
                9 => data = r.large_size(),
                11 => dictionary = r.zigzag(),
                12 => statistics = Statistics::parse(r, ty),
                14 => filter = r.zigzag(),
                15 => filter_len = r.zigzag(),
                _ => r.skip(field.kind),
            }
        }
        // Some writers set the dictionary's offset to 0 if there is none.
        let start = if dictionary > 0 { data.min(dictionary as u64) } else { data };
        // Both have less than 64 bits, so this can't wrap around.
        Chunk { ty, codec, range: start..start + len, uncompressed_len, statistics, filter: part_of_file([filter, filter_len]), index: None }
    }
}

/// Something that not every file has, given by its start and its length.
fn part_of_file([start, len]: [i64; 2]) -> Option<Range<u64>> {
    (start > 0 && len > 0).then(|| start as u64..(start as u64).saturating_add(len as u64))
}

impl RowGroup {
    fn parse(r: &mut Reader) -> Self {
        let mut group = RowGroup { rows: 0, chunks: vec![] };
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                1 => group.chunks = r.list(Chunk::parse),
                3 => group.rows = r.large_size() as usize,
                _ => r.skip(field.kind),
            }
        }
        group
    }
}

impl RowGroup {
    fn chunk_mut(&mut self, leaf: usize) -> &mut Chunk {
        self.chunks.get_mut(leaf).unwrap_or_else(|| broken("a row group doesn't have all columns"))
    }

    /// Whether the condition can be true for any row, where `leaf` is its column. It never is for nulls.
    pub fn can_match(&self, condition: &Condition, leaf: usize) -> bool {
        self.chunks[leaf].statistics.can_match(self.rows, condition)
    }

    /// The same for the keys of another table.
    pub fn can_match_key(&self, condition: &KeyCondition, leaf: usize) -> bool {
        self.chunks[leaf].statistics.can_match_key(self.rows, condition)
    }

    /// Bounds for the values of a column, or `None` if there are only nulls.
    pub fn values(&self, leaf: usize, ty: Type) -> Option<(i64, i64)> {
        self.chunks[leaf].statistics.values(self.rows, ty)
    }

    /// No value of a column is smaller or larger than these, if they are known. Only for numbers that aren't floats.
    pub fn bounds(&self, leaf: usize) -> Option<(i64, i64)> {
        let Statistics { min, max, .. } = self.chunks[leaf].statistics;
        min.zip(max)
    }

    /// The same if there really are such values. The format allows others as well, if it's shorter to write them.
    pub fn extremes(&self, leaf: usize) -> Option<(i64, i64)> {
        self.bounds(leaf).filter(|_| self.chunks[leaf].statistics.are_exact)
    }

    /// How many nulls a column has, if that's known.
    pub fn nulls(&self, leaf: usize) -> Option<usize> {
        self.chunks[leaf].statistics.nulls
    }

    /// Whether a column can have nulls, if it's declared as optional.
    pub fn can_have_nulls(&self, leaf: usize) -> bool {
        self.chunks[leaf].statistics.nulls != Some(0)
    }

    /// Where the pages of a column are in the file.
    pub fn range(&self, leaf: usize) -> Range<u64> {
        self.chunks[leaf].range.clone()
    }

    /// Where the Bloom filter of a column is.
    pub fn filter(&self, leaf: usize) -> Option<Range<u64>> {
        self.chunks[leaf].filter.clone()
    }

    /// Where the file has more about the pages of a column.
    pub fn index(&self, leaf: usize) -> Option<&PageIndex> {
        self.chunks[leaf].index.as_ref()
    }

    /// The bounds of the pages of a column that isn't in a list, given the bytes in their range, and how many rows each page has. Panics if they don't fit together.
    pub fn page_bounds(&self, leaf: usize, (ty, conversion): (Type, Option<Conversion>), bytes: &[u8], rows: &[usize]) -> PageBounds {
        let text = |r: &mut Reader| {
            let len = r.varint() as usize;
            let start = r.pos as u32;
            r.bytes(len);
            (start, len as u32)
        };
        let (mut are_empty, mut smallest, mut largest, mut nulls) = (vec![], vec![], vec![], vec![]);
        let mut r = Reader::new(bytes);
        let mut field = Field::default();
        while r.next(&mut field) {
            match field.id {
                1 => are_empty = r.list(|r| r.byte() == 1),
                2 => smallest = r.list(text),
                3 => largest = r.list(text),
                5 => nulls = r.list(Reader::zigzag),
                _ => r.skip(field.kind),
            }
        }
        require([are_empty.len(), smallest.len(), largest.len()] == [rows.len(); 3], "the bounds are about other pages");
        let mut texts = bytes.to_vec();
        let pages = rows.iter().enumerate().map(|(page, rows)| {
            let ((min, min_len), (max, max_len)) = (smallest[page], largest[page]);
            let number = |start: u32, len: u32| bound(Some(&bytes[start as usize..][..len as usize]), self.chunks[leaf].ty);
            // Pages without values say so, and only their bounds are empty for no reason.
            let nulls = if are_empty[page] { Some(*rows) } else { nulls.get(page).map(|nulls| *nulls as usize).filter(|nulls| nulls < rows) };
            let mut of_page = Statistics { min: number(min, min_len), max: number(max, max_len), nulls, are_exact: false, min_text: Some((min, min_len)), max_text: Some((max, max_len)) };
            of_page.adapt(ty, conversion, &mut texts);
            (*rows, of_page)
        });
        let pages = pages.collect();
        PageBounds { pages, texts }
    }

    /// How large the pages of a column are in total, if the footer says so.
    pub fn uncompressed_len(&self, leaf: usize) -> Option<usize> {
        Some(self.chunks[leaf].uncompressed_len as usize).filter(|len| *len > 0)
    }

    /// The pages of a column, given what was read of it.
    pub fn pages<'a>(&self, leaf: usize, levels: HasLevels, pieces: impl IntoIterator<Item = Piece<'a>>, counted: &mut Counted, memory: &ReadMemory) -> Result<Vec<Page<'a>>> {
        let codec = match self.chunks[leaf].codec {
            0 => None,
            1 => Some(Codec::Snappy),
            2 => Some(Codec::Gzip),
            6 => Some(Codec::Zstd),
            codec => return Err(Error::File(format!("compression codec {codec} is not supported"))),
        };
        let mut pages: Vec<Page> = vec![];
        let mut add = |page: Page<'a>, pages: &mut Vec<Page<'a>>| {
            if pages.len() == pages.capacity() {
                // A file can have far more headers than anything else.
                let room = (2 * pages.len()).max(4);
                counted.grow_to(room * size_of::<Page>(), memory);
                pages.reserve_exact(room - pages.len());
            }
            pages.push(page);
        };
        let mut rows = 0;
        for piece in pieces {
            let (data, starts) = match piece {
                Piece::Pages { data, starts } => (data, starts),
                Piece::Missing { rows: missing } => {
                    rows += missing;
                    add(Page::missing(missing), &mut pages);
                    continue;
                }
            };
            let mut expected = starts.map(|starts| starts.windows(2).map(|pair| pair[1] - pair[0]));
            let mut reader = Reader::new(data);
            while !reader.is_empty() {
                let Some(page) = Page::parse(&mut reader, levels, codec)? else { continue };
                if matches!(page.kind, PageKind::Dictionary) {
                    require(pages.is_empty(), "there's a dictionary after other pages");
                } else {
                    rows += page.values;
                    require(expected.as_mut().is_none_or(|expected| expected.next() == Some(page.values)), OTHER_ROWS);
                }
                add(page, &mut pages);
            }
            require(expected.is_none_or(|mut expected| expected.next().is_none()), OTHER_ROWS);
        }
        require(rows >= self.rows, "the pages have fewer rows than the row group");
        Ok(pages)
    }
}

const OTHER_ROWS: &str = "the index says that its pages have other rows";

/// A part of a column.
pub enum Piece<'a> {
    /// Whole pages. If they were found with an index, it says which row comes first in each of them, and after the last one.
    Pages { data: &'a [u8], starts: Option<&'a [usize]> },
    /// So many rows weren't read, because nobody needs them.
    Missing { rows: usize },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Encoding {
    Plain,
    Dictionary,
    /// The same mix of runs and bit-packed groups as for dictionary codes, but these are the values. Only for true and false.
    Runs,
    Delta,
    /// Strings, whose lengths come first and are delta-packed.
    DeltaLength,
    /// Bytes of any or a fixed length, without those at the start that are the same as in the value before. How many that
    /// is comes first, then the lengths of the rest, and both are delta-packed.
    DeltaBytes,
    /// The first bytes of all values, then all second ones, and so on.
    Split,
}

impl Encoding {
    /// Not all of them make sense for all values.
    pub fn is_for(self, physical: Physical) -> bool {
        match physical {
            // Anything else could have other values than true and false.
            Physical::Bit => matches!(self, Encoding::Plain | Encoding::Runs),
            Physical::Int32 | Physical::Int64 => matches!(self, Encoding::Plain | Encoding::Dictionary | Encoding::Delta | Encoding::Split),
            Physical::Int96 => matches!(self, Encoding::Plain | Encoding::Dictionary),
            Physical::FixedBytes(_) => matches!(self, Encoding::Plain | Encoding::Dictionary | Encoding::DeltaBytes | Encoding::Split),
            Physical::Bytes => matches!(self, Encoding::Plain | Encoding::Dictionary | Encoding::DeltaLength | Encoding::DeltaBytes),
        }
    }
}

/// How a page is compressed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Codec {
    Snappy,
    Gzip,
    Zstd,
}

pub struct Page<'a> {
    pub kind: PageKind<'a>,
    /// The repetition levels, unless they are at the start of the data. Only columns with lists have them.
    pub repetition: &'a [u8],
    /// The number of values in a dictionary, or rows including nulls in a data page. In a column with lists, it's the number of
    /// their values, and one for each list that's null or empty.
    pub values: usize,
    /// What's left after `kind`.
    pub data: &'a [u8],
    /// How many bytes of the column come before and after the data.
    pub before: usize,
    pub after: usize,
    pub codec: Option<Codec>,
    pub uncompressed_len: usize,
    /// Whether probably only the start of it is needed.
    pub is_sampled: bool,
}

#[derive(Clone, Copy)]
pub enum PageKind<'a> {
    Dictionary,
    /// The definition levels are at the start of the data, if the column is optional.
    V1(Encoding),
    /// The definition levels are separate and never compressed.
    V2(Encoding, &'a [u8]),
    /// It wasn't read, so its rows can only be skipped.
    Missing,
}

/// Which kinds of levels a column has.
#[derive(Clone, Copy, Default)]
pub struct HasLevels {
    pub repetition: bool,
    pub definition: bool,
}

/// The part of a page header that depends on the kind of page.
#[derive(Default)]
struct PageBody {
    values: usize,
    encoding: i64,
    /// For both kinds of levels, whether they have the encoding that everybody uses today.
    are_usual: HasLevels,
    definition_len: usize,
    repetition_len: usize,
    is_compressed: bool,
}

impl PageBody {
    /// `kind` is the field of the page header that it's in, as each kind has its own.
    fn parse(r: &mut Reader, kind: i64) -> Self {
        const V1: i64 = 5;
        const V2: i64 = 8;
        let mut body = PageBody { is_compressed: true, are_usual: HasLevels { repetition: true, definition: true }, ..Default::default() };
        let mut field = Field::default();
        while r.next(&mut field) {
            match (kind, field.id) {
                (_, 1) => body.values = r.size(),
                (V1, 2) | (V2, 4) => body.encoding = r.zigzag(),
                (V1, 3) => body.are_usual.definition = r.zigzag() == 3,
                (V1, 4) => body.are_usual.repetition = r.zigzag() == 3,
                (V2, 5) => body.definition_len = r.size(),
                (V2, 6) => body.repetition_len = r.size(),
                (V2, 7) => body.is_compressed = field.kind.is_true(),
                _ => r.skip(field.kind),
            }
        }
        body
    }
}

impl<'a> Page<'a> {
    /// Reads the next page. Returns `None` for kinds that readers may ignore.
    fn parse(reader: &mut Reader<'a>, levels: HasLevels, codec: Option<Codec>) -> Result<Option<Self>> {
        let (mut kind, mut uncompressed_len, mut len) = (0, 0, 0);
        let mut body = PageBody::default();
        let mut field = Field::default();
        while reader.next(&mut field) {
            match field.id {
                1 => kind = reader.zigzag(),
                2 => uncompressed_len = reader.size(),
                3 => len = reader.size(),
                5 | 7 | 8 => body = PageBody::parse(reader, field.id),
                _ => reader.skip(field.kind),
            }
        }
        let before = reader.pos;
        let data = reader.bytes(len);
        let after = reader.data.len() - reader.pos;
        let values = body.values;
        Ok(Some(match kind {
            // Columns without these levels don't have them, but parquet-java still says that they have this encoding.
            0 if levels.definition && !body.are_usual.definition || levels.repetition && !body.are_usual.repetition => {
                return Err(Error::File("the old encoding of levels is not supported".into()));
            }
            0 => Page { kind: PageKind::V1(encoding(body.encoding)?), repetition: &[], values, data, before, after, codec, uncompressed_len, is_sampled: false },
            2 => Page { kind: PageKind::Dictionary, repetition: &[], values, data, before, after, codec, uncompressed_len, is_sampled: false },
            3 => {
                // None of these numbers has more than 31 bits.
                let levels_len = body.repetition_len + body.definition_len;
                require(levels_len <= len.min(uncompressed_len), "the levels are longer than their page");
                let (levels, data) = data.split_at(levels_len);
                let (repetition, definition) = levels.split_at(body.repetition_len);
                Page {
                    kind: PageKind::V2(encoding(body.encoding)?, definition),
                    repetition,
                    values,
                    data,
                    before: before + levels_len,
                    after,
                    // parquet-java doesn't compress pages without values, but doesn't say so.
                    codec: codec.filter(|_| body.is_compressed && !data.is_empty()),
                    uncompressed_len: uncompressed_len - levels_len,
                    is_sampled: false,
                }
            }
            _ => return Ok(None),
        }))
    }
}

impl<'a> Page<'a> {
    fn missing(rows: usize) -> Self {
        Page { kind: PageKind::Missing, repetition: &[], values: rows, data: &[], before: 0, after: 0, codec: None, uncompressed_len: 0, is_sampled: false }
    }

    /// What the zstd decoder needs to know.
    pub fn around(&self) -> Around<'a> {
        Around { data: self.data, before: self.before, after: self.after }
    }
}

fn encoding(number: i64) -> Result<Encoding> {
    match number {
        0 => Ok(Encoding::Plain),
        2 | 8 => Ok(Encoding::Dictionary),
        3 => Ok(Encoding::Runs),
        5 => Ok(Encoding::Delta),
        6 => Ok(Encoding::DeltaLength),
        7 => Ok(Encoding::DeltaBytes),
        9 => Ok(Encoding::Split),
        other => Err(Error::File(format!("the encoding {other} is not supported yet"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// DuckDB only looks at the older way to declare a type, and DataFusion rejects files where the two
    /// differ.
    #[test]
    fn declared_types() {
        let decimal = |digits, scale| Decimal { digits, scale };
        let ty = |physical, converted, details, logical| {
            SchemaElement { physical: Some(physical), converted, decimal: details, logical, ..Default::default() }.column_type()
        };
        let none = Decimal::default();
        assert_eq!(ty(INT32, None, none, None), Ok(Type::Int32));
        assert_eq!(ty(INT32, None, none, Some(Meaning::Date)), Ok(Type::Date));
        assert_eq!(ty(INT32, Some(6), none, Some(Meaning::Date)), Ok(Type::Date));
        assert_eq!(ty(INT64, None, none, Some(Meaning::Decimal(decimal(9, 2)))), Ok(Type::Decimal { digits: 9, scale: 2 }));
        // Without a scale, it's 0. Both others insist on one.
        assert_eq!(ty(INT32, Some(5), decimal(9, 0), None), Ok(Type::Decimal { digits: 9, scale: 0 }));

        let timestamp = |unit| Some(Meaning::Timestamp { unit, is_utc: false });
        let in_utc = |meaning: Option<Meaning>| meaning.map(|meaning| meaning.with_utc(true));
        assert_eq!(ty(INT64, Some(9), none, timestamp(Some(TimeUnit::Milliseconds))), Ok(Type::Timestamp));
        assert_eq!(ty(INT64, None, none, Some(Meaning::Nanoseconds { is_utc: false })), Ok(Type::TimestampNs));
        assert_eq!(ty(INT64, Some(9), none, in_utc(timestamp(Some(TimeUnit::Milliseconds)))), Ok(Type::TimestampTz(Zone::utc())));
        assert_eq!(ty(INT64, None, none, Some(Meaning::Nanoseconds { is_utc: true })), Ok(Type::TimestampTzNs(Zone::utc())));
        assert_eq!(ty(INT64, Some(10), none, None), Ok(Type::Timestamp));
        assert_eq!(ty(INT96, None, none, None), Ok(Type::Timestamp));

        let time = |unit| Some(Meaning::Time { unit });
        assert_eq!((ty(INT32, Some(7), none, time(Some(TimeUnit::Milliseconds))), ty(INT64, None, none, Some(Meaning::TimeNs))), (Ok(Type::Time), Ok(Type::TimeNs)));
        assert_eq!((ty(INT64, Some(8), none, None), ty(INT64, Some(8), none, time(None))), (Ok(Type::Time), Ok(Type::Time)));
        // Milliseconds always have 32 bits, and the others 64.
        assert_eq!((ty(INT64, Some(7), none, None), ty(INT32, Some(8), none, None)), (Err("whose type can't be read yet"), Err("whose type can't be read yet")));

        let contradiction = Err("whose type is declared in two ways that contradict each other");
        assert_eq!(ty(INT32, Some(17), none, Some(Meaning::Date)), contradiction);
        assert_eq!(ty(INT64, Some(9), none, timestamp(None)), contradiction);
        assert_eq!(ty(INT32, Some(5), decimal(9, 2), Some(Meaning::Decimal(decimal(9, 3)))), contradiction);
        // An unsigned integer, and a signed one.
        assert_eq!(ty(INT32, Some(13), none, Some(Meaning::Itself)), contradiction);
        assert_eq!(ty(INT32, Some(5), decimal(12, 2), None), Err("a decimal with more digits than 32 bits can have"));
        assert_eq!((ty(INT32, Some(13), none, None), ty(INT64, Some(14), none, Some(Meaning::Unsigned64))), (Ok(Type::Int64), Ok(Type::UInt64)));
        assert_eq!((ty(INT64, Some(13), none, None), ty(INT32, Some(14), none, None)), (Err("whose type can't be read yet"), Err("whose type can't be read yet")));
    }

    /// DuckDB and DataFusion also trust the older fields for bytes, but writers didn't agree on how to
    /// compare them.
    #[test]
    fn older_bounds_are_only_for_integers() {
        // The largest value, which is 1, and the smallest one, -2, in the older or newer fields.
        let bounds = |first_field: u8, ty, [max, min]: [[u8; 4]; 2]| {
            let bytes = [&[first_field << 4 | 8, 4][..], &max, &[0x18, 4], &min, &[0]].concat();
            let Statistics { min, max, .. } = Statistics::parse(&mut Reader::new(&bytes), ty);
            (min, max)
        };
        let (integers, decimals) = ([1i32, -2].map(i32::to_le_bytes), [1i32, -2].map(i32::to_be_bytes));
        assert_eq!(bounds(1, INT32, integers), (Some(-2), Some(1)));
        assert_eq!(bounds(5, INT32, integers), (Some(-2), Some(1)));
        assert_eq!(bounds(1, FIXED_LEN_BYTE_ARRAY, decimals), (None, None));
        assert_eq!(bounds(5, FIXED_LEN_BYTE_ARRAY, decimals), (Some(-2), Some(1)));
    }

    #[test]
    fn unsigned_integers() {
        // The bits, and whether it's signed, in the field for integers.
        let meaning = |bits, signed: bool| Meaning::logical(&mut Reader::new(&[0xac, 0x13, bits, if signed { 0x11 } else { 0x12 }, 0, 0]));
        assert!(meaning(32, true) == Meaning::Itself && meaning(64, true) == Meaning::Itself);
        for (bits, signed, small) in [(8, true, SmallInt::Int8), (16, true, SmallInt::Int16), (8, false, SmallInt::UInt8), (16, false, SmallInt::UInt16)] {
            assert!(meaning(bits, signed) == Meaning::Small(small), "{bits} bits");
        }
        // The larger half of these would become negative.
        assert!(meaning(32, false) == Meaning::Unsigned32 && meaning(64, false) == Meaning::Unsigned64);
    }

    /// Older writers have compared them as if they had a sign. Then bounds only help if none of the numbers, or all of them, would be negative.
    #[test]
    fn bounds_of_unsigned_integers() {
        let converted = |conversion, min, max| {
            let mut statistics = Statistics { min, max, ..Default::default() };
            statistics.convert(conversion);
            (statistics.min, statistics.max)
        };
        assert_eq!(converted(Conversion::Unsigned32, Some(3), Some(-1)), (Some(3), Some(u32::MAX as i64)));
        assert_eq!(converted(Conversion::Unsigned32, Some(-9), Some(-1)), (Some(u32::MAX as i64 - 8), Some(u32::MAX as i64)));
        assert_eq!(converted(Conversion::Unsigned64, Some(0), Some(-1)), (Some(i64::MIN), Some(i64::MAX)));
        for conversion in [Conversion::Unsigned32, Conversion::Unsigned64] {
            assert_eq!(converted(conversion, Some(-1), Some(3)), (None, None));
            assert_eq!(converted(conversion, None, Some(3)), (None, None));
        }
    }

    /// A v1 page of parquet-java with the number 7. Its levels have the old encoding, if there are any.
    #[test]
    fn required_columns_have_no_levels() {
        // The type of page, its length twice, and then the values, the encoding, and the encoding of both
        // kinds of levels.
        let page = [0x15, 0, 0x15, 8, 0x15, 8, 0x2c, 0x15, 2, 0x15, 0, 0x15, 8, 0x15, 8, 0, 0, 7, 0, 0, 0];
        let read = |definition| Page::parse(&mut Reader::new(&page), HasLevels { repetition: false, definition }, None);
        assert_eq!(read(false).unwrap().unwrap().data, [7, 0, 0, 0]);
        assert!(read(true).is_err());
    }

    /// A v2 page of parquet-java with 5 nulls. It claims to be compressed, but there's nothing after the
    /// levels.
    #[test]
    fn pages_with_only_nulls() {
        // The type of page, its length twice, and then the rows, the nulls, the rows again, the encoding, the
        // length of both kinds of levels, and that it's compressed.
        let page = [0x15, 6, 0x15, 4, 0x15, 4, 0x5c, 0x15, 10, 0x15, 10, 0x15, 10, 0x15, 0, 0x15, 4, 0x15, 0, 0x11, 0, 0, 10, 0];
        let page = Page::parse(&mut Reader::new(&page), HasLevels { repetition: false, definition: true }, Some(Codec::Snappy)).unwrap().unwrap();
        assert!(matches!(page.kind, PageKind::V2(Encoding::Plain, [10, 0])));
        assert!(page.data.is_empty() && page.codec.is_none());
    }
}
