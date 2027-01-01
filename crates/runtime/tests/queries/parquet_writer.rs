//! Writes Parquet files that are valid, but use everything that the format allows, chosen at random.
//! Files from real writers only have a small part of that.
//!
//! The [specification](https://github.com/apache/parquet-format) decides what's valid. Where real
//! writers deviate from it and we have to read their files anyway, a comment says so.

use crate::{
    changes::{Changes, Number, in_snappy, in_zstd},
    common::{Random, TestColumn, limits, long},
    nested::{NestedColumn, Node},
    random_columns::ListColumn,
};
use compiler::DAY;
use kernels::bloom;
use runtime::Type;
use std::{collections::HashMap, fmt, fmt::Write, ops::Range, slice};

pub struct RandomFile {
    pub bytes: Vec<u8>,
    /// What the file consists of, for error messages.
    pub layout: String,
}

/// What a file has apart from the values.
#[derive(Clone, Copy, PartialEq)]
pub enum Contents {
    /// Exactly these columns, in this order.
    Same,
    /// The columns in any order, with others in between.
    Mixed,
    /// The same, and also what DuckDB can't read.
    Exotic,
}

/// Writes some rows of a table.
pub fn write(columns: &[TestColumn], rows: Range<usize>, contents: Contents, random: &mut Random) -> RandomFile {
    write_changed(columns, rows, contents, random, &mut Changes::default())
}

/// The same, but some of the numbers in the file are replaced. Until the first of them, the random choices are the same.
pub fn write_changed(columns: &[TestColumn], rows: Range<usize>, contents: Contents, random: &mut Random, changes: &mut Changes) -> RandomFile {
    write_lists(columns, &[], rows, contents, random, changes)
}

/// The same with some columns that have lists, which come after the others.
pub fn write_lists(columns: &[TestColumn], lists: &[ListColumn], rows: Range<usize>, contents: Contents, random: &mut Random, changes: &mut Changes) -> RandomFile {
    write_nested(columns, lists, &[], rows, contents, random, changes)
}

/// The same with some that have structs, which come last.
pub fn write_nested(columns: &[TestColumn], lists: &[ListColumn], nested: &[NestedColumn], rows: Range<usize>, contents: Contents, random: &mut Random, changes: &mut Changes) -> RandomFile {
    let old_statistics = random.below(4) == 0;
    let (is_mixed, exotic) = (contents != Contents::Same, contents == Contents::Exotic);
    let mut writer = Writer { random, changes, is_mixed, exotic, old_statistics, bytes: b"PAR1".to_vec(), layout: format!("file with rows {rows:?}\n") };
    writer.file(columns, lists, nested, rows);
    RandomFile { bytes: writer.bytes, layout: writer.layout }
}

struct Writer<'a> {
    random: &'a mut Random,
    /// Every number goes through these.
    changes: &'a mut Changes,
    is_mixed: bool,
    exotic: bool,
    /// Whether the bounds in statistics are only in the fields that older writers used.
    old_statistics: bool,
    bytes: Vec<u8>,
    layout: String,
}

macro_rules! note {
    ($writer:expr, $($arguments:tt)*) => {
        writeln!($writer.layout, $($arguments)*).unwrap()
    };
}

/// A field of the schema.
enum Field<'a> {
    Column { column: &'a TestColumn, optional: bool, physical: Physical<'a> },
    Lists { column: &'a ListColumn, nesting: Nesting, physical: Physical<'a>, schema: Vec<Struct>, path: Vec<String> },
    /// Something with structs in it.
    Nested { schema: Vec<Struct>, leaves: Vec<NestedLeaf<'a>>, first_row: usize },
    /// Something that isn't part of the table, and that's missing in every row.
    Other { schema: Vec<Struct>, leaves: Vec<Leaf> },
}

/// What a column with lists declares as optional: each list, the outermost first, and their values.
struct Nesting {
    lists: Vec<bool>,
    value: bool,
}

impl Nesting {
    /// The definition level for a [place](ListColumn::places).
    fn definition(&self, place: u64) -> u64 {
        let lists = self.lists.iter().zip((1..).step_by(2)).map(|(optional, present)| (*optional && place >= present) as u64 + (place > present) as u64).sum::<u64>();
        lists + (self.value && place == self.value_place()) as u64
    }

    /// Of a value that isn't null.
    fn value_place(&self) -> u64 {
        2 * self.lists.len() as u64 + 1
    }
}

/// A column with values that's within others.
struct NestedLeaf<'a> {
    path: Vec<String>,
    physical: Physical<'a>,
    /// The values, where whatever is missing around them is null as well.
    column: TestColumn,
    levels: Levels,
    /// Where each row starts, and the end.
    starts: Vec<usize>,
}

/// What a file declares about something with structs in it.
enum Shape {
    /// The number of the leaf.
    Values { optional: bool, leaf: usize },
    Structs { optional: bool, fields: Vec<Shape> },
    Lists { optional: bool, values: Box<Shape> },
    /// The keys are values that are always there, with this number of the leaf.
    Maps { optional: bool, key: usize, value: Box<Shape> },
}

impl NestedLeaf<'_> {
    fn push(&mut self, value: Option<i64>, [repetition, definition]: [u64; 2]) {
        self.column.values.push(value);
        self.levels.levels[0].push(repetition);
        self.levels.levels[1].push(definition);
    }
}

impl Shape {
    /// Adds one of the values. The levels are those of what's around it, and `depth` is how many lists that are.
    fn add(&self, node: &Node, entry: usize, [repetition, definition]: [u64; 2], depth: u64, leaves: &mut [NestedLeaf]) {
        if node.is_null(entry) {
            return self.add_missing([repetition, definition], leaves);
        }
        match (self, node) {
            (Shape::Values { optional, leaf }, Node::Values(column)) => leaves[*leaf].push(column.values[entry], [repetition, definition + *optional as u64]),
            (Shape::Structs { optional, fields: shapes }, Node::Structs { fields, .. }) => {
                shapes.iter().zip(fields).for_each(|(shape, (_, field))| shape.add(field, entry, [repetition, definition + *optional as u64], depth, leaves));
            }
            (Shape::Lists { optional, values: shape }, Node::Lists { lists, values }) => {
                let list = lists[entry].clone().expect("it isn't null");
                let definition = definition + *optional as u64;
                if list.is_empty() {
                    return self.add_missing([repetition, definition], leaves);
                }
                for (number, entry) in list.enumerate() {
                    shape.add(values, entry, [if number == 0 { repetition } else { depth + 1 }, definition + 1], depth + 1, leaves);
                }
            }
            (Shape::Maps { optional, key, value }, Node::Maps { maps, keys, values }) => {
                let map = maps[entry].clone().expect("it isn't null");
                let definition = definition + *optional as u64;
                if map.is_empty() {
                    return self.add_missing([repetition, definition], leaves);
                }
                for (number, entry) in map.enumerate() {
                    let levels = [if number == 0 { repetition } else { depth + 1 }, definition + 1];
                    leaves[*key].push(keys.values[entry], levels);
                    value.add(values, entry, levels, depth + 1, leaves);
                }
            }
            _ => unreachable!("the shape was made for it"),
        }
    }

    fn add_missing(&self, levels: [u64; 2], leaves: &mut [NestedLeaf]) {
        match self {
            Shape::Values { leaf, .. } => leaves[*leaf].push(None, levels),
            Shape::Structs { fields, .. } => fields.iter().for_each(|field| field.add_missing(levels, leaves)),
            Shape::Lists { values, .. } => values.add_missing(levels, leaves),
            Shape::Maps { key, value, .. } => {
                leaves[*key].push(None, levels);
                value.add_missing(levels, leaves);
            }
        }
    }
}

/// The repetition and definition levels of some values, and the largest ones that are possible.
#[derive(Clone)]
struct Levels {
    levels: [Vec<u64>; 2],
    most: [u64; 2],
}

/// A column with values in a field that isn't part of the table.
struct Leaf {
    ty: i64,
    path: Vec<String>,
    /// The largest definition and repetition level.
    definition: u64,
    repetition: u64,
}

/// What the footer says about a column chunk.
struct Metadata<'a> {
    ty: i64,
    path: &'a [String],
    codec: i64,
    /// How many values it has, which includes nulls.
    values: usize,
    start: usize,
    first_page: usize,
    dictionary: Option<usize>,
    statistics: Option<Struct>,
    filter: Option<Vec<u8>>,
    index: Option<Index>,
}

/// Where the data pages of a column are.
struct PagePlace {
    start: usize,
    len: usize,
    /// Its values and nulls among those of the column.
    entries: Range<usize>,
    /// The first row in its row group.
    first_row: usize,
}

/// What a file says about these pages.
struct Index {
    /// Their smallest and largest values. Not all files have them.
    bounds: Option<Vec<u8>>,
    places: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq)]
enum Codec {
    None = 0,
    Snappy = 1,
    Zstd = 6,
}

/// How numbers are stored. Bytes start with the most significant one if they are for decimals.
#[derive(Clone, Copy, PartialEq)]
enum Physical<'a> {
    /// For true and false.
    Bit,
    Int32,
    Int64,
    /// Numbers without a sign. The larger half of them look like negative ones.
    Unsigned32,
    Unsigned64,
    /// Timestamps that aren't in microseconds.
    Milliseconds,
    /// The same for the time of a day, with 32 bits.
    MillisecondsOfDay,
    /// Timestamps in an old format, see [`TimeUnit`](compiler::TimeUnit).
    Int96,
    FixedBytes { len: usize, digits: u8 },
    /// As many bytes as each number needs, and some more.
    Bytes { more: usize, digits: u8 },
    /// The numbers are positions of these strings.
    Text(&'a [String]),
    /// The same if all of them have this length.
    FixedText { texts: &'a [String], len: usize },
    /// See [`interval`].
    Interval,
    Float,
    Double,
}

/// The months, days and milliseconds that a number stands for, which isn't negative.
pub fn interval(number: i64) -> [i64; 3] {
    [number % 30, number / 30 % 100_000, number % (1 << 40) * 977 % (1 << 32)]
}

// Numbers in `parquet.thrift`.
pub const BOOLEAN: i64 = 0;
pub const INT32: i64 = 1;
pub const INT64: i64 = 2;
pub const INT96: i64 = 3;
pub const FLOAT: i64 = 4;
pub const DOUBLE: i64 = 5;
pub const BYTE_ARRAY: i64 = 6;
pub const FIXED_LEN_BYTE_ARRAY: i64 = 7;

const REQUIRED: i64 = 0;
const OPTIONAL: i64 = 1;
const REPEATED: i64 = 2;

pub const PLAIN: i64 = 0;
const PLAIN_DICTIONARY: i64 = 2;
pub const RLE: i64 = 3;
const BIT_PACKED: i64 = 4;
pub const DELTA_BINARY_PACKED: i64 = 5;
pub const DELTA_LENGTH_BYTE_ARRAY: i64 = 6;
pub const DELTA_BYTE_ARRAY: i64 = 7;
pub const RLE_DICTIONARY: i64 = 8;
pub const BYTE_STREAM_SPLIT: i64 = 9;

pub const DATA_PAGE: i64 = 0;
const INDEX_PAGE: i64 = 1;
pub const DICTIONARY_PAGE: i64 = 2;
pub const DATA_PAGE_V2: i64 = 3;

impl fmt::Debug for Physical<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Physical::Bit => write!(f, "Bit"),
            Physical::Int32 => write!(f, "Int32"),
            Physical::Int64 => write!(f, "Int64"),
            Physical::Unsigned32 => write!(f, "Unsigned32"),
            Physical::Unsigned64 => write!(f, "Unsigned64"),
            Physical::Milliseconds => write!(f, "Milliseconds"),
            Physical::MillisecondsOfDay => write!(f, "MillisecondsOfDay"),
            Physical::Int96 => write!(f, "Int96"),
            Physical::FixedBytes { len, .. } => write!(f, "FixedBytes({len})"),
            Physical::Bytes { more, .. } => write!(f, "Bytes with {more} more"),
            Physical::Text(texts) => write!(f, "{} different strings", texts.len()),
            Physical::FixedText { texts, len } => write!(f, "{} different strings with {len} bytes", texts.len()),
            Physical::Interval => write!(f, "Interval"),
            Physical::Float => write!(f, "Float"),
            Physical::Double => write!(f, "Double"),
        }
    }
}

impl Physical<'_> {
    fn number(self) -> i64 {
        match self {
            Physical::Bit => BOOLEAN,
            Physical::Int32 | Physical::Unsigned32 | Physical::MillisecondsOfDay => INT32,
            Physical::Int64 | Physical::Unsigned64 | Physical::Milliseconds => INT64,
            Physical::Int96 => INT96,
            Physical::FixedBytes { .. } | Physical::FixedText { .. } | Physical::Interval => FIXED_LEN_BYTE_ARRAY,
            Physical::Bytes { .. } | Physical::Text(_) => BYTE_ARRAY,
            Physical::Float => FLOAT,
            Physical::Double => DOUBLE,
        }
    }

    fn is_unsigned(self) -> bool {
        matches!(self, Physical::Unsigned32 | Physical::Unsigned64)
    }

    fn is_integer(self) -> bool {
        matches!(self.number(), INT32 | INT64)
    }

    /// The number that is stored for a value, if it's stored as one.
    fn stored(self, value: i64) -> i64 {
        match self {
            Physical::Milliseconds | Physical::MillisecondsOfDay => value.div_euclid(1000),
            Physical::Unsigned32 => value as i32 as i64,
            // We store them minus 2^63.
            Physical::Unsigned64 => value ^ i64::MIN,
            _ => value,
        }
    }

    fn encode(self, value: i64) -> Vec<u8> {
        let number = |digits: u8| if digits > 18 { long(value, digits) } else { value as i128 };
        let (value, len) = match self {
            Physical::Bit => return vec![value as u8],
            Physical::Int32 | Physical::Unsigned32 | Physical::MillisecondsOfDay | Physical::Float => return (self.stored(value) as i32).to_le_bytes().to_vec(),
            Physical::Int64 | Physical::Unsigned64 | Physical::Milliseconds | Physical::Double => return self.stored(value).to_le_bytes().to_vec(),
            Physical::Int96 => {
                let (day, time) = (value.div_euclid(DAY) + 2_440_588, value.rem_euclid(DAY) * 1000);
                return [&time.to_le_bytes()[..], &(day as i32).to_le_bytes()].concat();
            }
            Physical::FixedBytes { len, digits } => (number(digits), len),
            Physical::Bytes { more, digits } => (number(digits), needed_bytes(number(digits)) + more),
            Physical::Text(texts) | Physical::FixedText { texts, .. } => return texts[value as usize].as_bytes().to_vec(),
            Physical::Interval => return interval(value).iter().flat_map(|part| (*part as u32).to_le_bytes()).collect(),
        };
        let sign = if value < 0 { 0xff } else { 0 };
        [vec![sign; len.saturating_sub(16)], value.to_be_bytes()[16 - len.min(16)..].to_vec()].concat()
    }

    fn plain(self, values: &[i64]) -> Vec<u8> {
        if self == Physical::Bit {
            return pack(&values.iter().map(|value| *value as u64).collect::<Vec<_>>(), 1);
        }
        let with_len = |bytes: Vec<u8>| [(bytes.len() as u32).to_le_bytes().to_vec(), bytes].concat();
        let encode = |value: &i64| if self.number() == BYTE_ARRAY { with_len(self.encode(*value)) } else { self.encode(*value) };
        values.iter().flat_map(encode).collect()
    }

    /// What pages can have apart from codes.
    fn encodings(self, exotic: bool) -> &'static [i64] {
        match self {
            _ if self.is_integer() => &[PLAIN, DELTA_BINARY_PACKED],
            Physical::Bit => &[PLAIN, RLE],
            Physical::Int96 => &[PLAIN],
            Physical::Float | Physical::Double => &[PLAIN, BYTE_STREAM_SPLIT],
            Physical::FixedBytes { .. } | Physical::FixedText { .. } | Physical::Interval => &[PLAIN, DELTA_BYTE_ARRAY],
            // DuckDB only reads the lengths of text.
            Physical::Bytes { .. } if !exotic => &[PLAIN, DELTA_BYTE_ARRAY],
            _ => &[PLAIN, DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY],
        }
    }

    /// The smallest and largest value. Strings are compared by their bytes.
    fn bounds(self, values: &[Option<i64>]) -> Option<(i64, i64)> {
        // Floats are bits here, which have another order.
        if matches!(self, Physical::Float | Physical::Double) {
            return None;
        }
        let order = |value: &i64| if let Physical::Text(texts) | Physical::FixedText { texts, .. } = self { (texts[*value as usize].as_bytes(), 0) } else { (&[][..], *value) };
        let values = || values.iter().flatten().copied();
        values().min_by_key(order).zip(values().max_by_key(order))
    }
}

/// How many bytes a signed number needs.
fn needed_bytes(value: i128) -> usize {
    (1..16).find(|n| value >> (8 * n - 1) == value >> 127).unwrap_or(16)
}

// ---- The file and its schema ----

impl Writer<'_> {
    fn file(&mut self, columns: &[TestColumn], lists: &[ListColumn], nested: &[NestedColumn], rows: Range<usize>) {
        let fields = self.fields(columns, lists, nested, &rows);
        let groups = self.split(rows.clone(), 12).into_iter().map(|rows| self.row_group(&fields, rows)).collect();

        let children = self.changes.apply(Number::Children, fields.len() as i64);
        let mut schema = vec![Struct::new().binary(4, b"schema").i32(5, children)];
        let mut leaf_count = 0;
        for field in fields {
            match field {
                Field::Column { column, optional, physical } => {
                    schema.push(self.schema_element(&column.name, column, if optional { OPTIONAL } else { REQUIRED }, physical));
                    leaf_count += 1;
                }
                Field::Lists { schema: elements, .. } => {
                    schema.extend(elements);
                    leaf_count += 1;
                }
                Field::Nested { schema: elements, leaves, .. } => {
                    schema.extend(elements);
                    leaf_count += leaves.len();
                }
                Field::Other { schema: elements, leaves } => {
                    schema.extend(elements);
                    leaf_count += leaves.len();
                }
            }
        }
        let (schema, groups) = (self.structs(Number::SchemaLen, schema), self.structs(Number::RowGroups, groups));
        let mut footer = Struct::new().i32(1, 1 + self.random.below(2) as i64).field(2, LIST, &schema).i64(3, rows.len() as i64).field(4, LIST, &groups);
        if self.chance(2) {
            footer = footer.structs(5, vec![Struct::new().binary(1, b"key").binary(2, b"value")]);
        }
        if self.chance(2) {
            footer = footer.binary(6, b"random writer");
        }
        // Without these, the bounds in statistics have no defined order.
        footer = footer.structs(7, (0..leaf_count).map(|_| Struct::new().structure(1, Struct::new())).collect());
        let footer = self.extended(footer).end();
        self.bytes.extend(&footer);
        let len = self.changes.apply(Number::FooterLen, footer.len() as i64);
        self.bytes.extend((len as u32).to_le_bytes());
        self.bytes.extend(b"PAR1");
    }

    /// A list of structs, without its type.
    fn structs(&mut self, number: Number, items: Vec<Struct>) -> Vec<u8> {
        let len = self.changes.apply(number, items.len() as i64);
        list(len as usize, STRUCT, items.into_iter().map(Struct::end).collect())
    }

    /// All columns, and others in between.
    fn fields<'a>(&mut self, columns: &'a [TestColumn], lists: &'a [ListColumn], nested: &'a [NestedColumn], rows: &Range<usize>) -> Vec<Field<'a>> {
        let mut fields = vec![];
        for column in columns {
            // Whether a column is required can differ between files.
            let has_nulls = column.values[rows.clone()].contains(&None);
            let field = Field::Column { column, optional: has_nulls || self.chance(2), physical: self.physical(column) };
            let place = if self.is_mixed { self.random.below(fields.len() + 1) } else { fields.len() };
            fields.insert(place, field);
        }
        for column in lists {
            let field = self.lists(column, rows);
            let place = if self.is_mixed { self.random.below(fields.len() + 1) } else { fields.len() };
            fields.insert(place, field);
        }
        for column in nested {
            let field = self.nested(column, rows);
            let place = if self.is_mixed { self.random.below(fields.len() + 1) } else { fields.len() };
            fields.insert(place, field);
        }
        if !self.is_mixed {
            return fields;
        }
        for i in 0..self.random.below(3) {
            let other = self.other_field(&format!("other{i}"));
            fields.insert(self.random.below(fields.len() + 1), other);
        }
        fields
    }

    /// A column with lists, in one of the ways that writers declare them.
    fn lists<'a>(&mut self, column: &'a ListColumn, rows: &Range<usize>) -> Field<'a> {
        let places = &column.places[column.entries(rows)];
        let mut is_optional = |null: usize| places.iter().any(|(_, place)| *place == null as u64) || self.random.below(2) == 0;
        let nesting = Nesting { lists: (0..column.depth).map(|list| is_optional(2 * list)).collect(), value: is_optional(2 * column.depth) };
        let physical = self.physical(&column.values);
        let name = &column.values.name[..];
        let mut path = vec![name.to_string()];
        let mut schema = vec![];
        if column.depth == 1 && !nesting.lists[0] && !nesting.value && self.chance(3) {
            // Without any declaration.
            schema.push(self.schema_element(name, &column.values, REPEATED, physical));
            return Field::Lists { column, nesting, physical, schema, path };
        }
        let group = |name: &str, repetition| Struct::new().i32(3, repetition).binary(4, name.as_bytes()).i32(5, 1);
        // Whether the element of the list around it is the list itself.
        let (mut name, mut is_element) = (name, false);
        for (list, optional) in nesting.lists.iter().enumerate() {
            let repetition = self.changes.apply(Number::Repetition, if is_element { REPEATED } else if *optional { OPTIONAL } else { REQUIRED });
            let mut element = group(name, repetition);
            // As for other types, there are an older and a newer way.
            let has_older = !self.exotic || self.chance(2);
            if has_older {
                element = element.i32(6, self.changes.apply(Number::Meaning, 3));
            }
            if !has_older || self.chance(2) {
                element = element.structure(10, Struct::new().structure(3, Struct::new()));
            }
            let element = self.extended(element);
            schema.push(element);
            let is_last = list + 1 == column.depth;
            let is_required = !if is_last { nesting.value } else { nesting.lists[list + 1] };
            is_element = is_required && self.chance(3);
            if is_element {
                // Older writers left out a level where values can't be null.
                name = "array";
            } else {
                let between = *self.random.pick(&["list", "bag"]);
                schema.push(group(between, REPEATED));
                path.push(between.into());
                name = *self.random.pick(&["element", "item", "array_element"]);
            }
            path.push(name.into());
        }
        let repetition = if is_element { REPEATED } else if nesting.value { OPTIONAL } else { REQUIRED };
        schema.push(self.schema_element(name, &column.values, repetition, physical));
        Field::Lists { column, nesting, physical, schema, path }
    }

    /// A column with structs, which can have lists in them.
    fn nested<'a>(&mut self, column: &'a NestedColumn, rows: &Range<usize>) -> Field<'a> {
        let (mut schema, mut leaves) = (vec![], vec![]);
        let shape = self.shape(&column.name, &column.node, &rows.clone().collect::<Vec<_>>(), &[], [0; 2], &mut schema, &mut leaves);
        for row in rows.clone() {
            leaves.iter_mut().for_each(|leaf| leaf.starts.push(leaf.column.values.len()));
            shape.add(&column.node, row, [0; 2], 0, &mut leaves);
        }
        leaves.iter_mut().for_each(|leaf| leaf.starts.push(leaf.column.values.len()));
        Field::Nested { schema, leaves, first_row: rows.start }
    }

    /// Declares something, given which of its values are in the file, and what's around it.
    fn shape<'a>(&mut self, name: &str, node: &'a Node, entries: &[usize], around: &[String], [repetition, definition]: [u64; 2], schema: &mut Vec<Struct>, leaves: &mut Vec<NestedLeaf<'a>>) -> Shape {
        let optional = entries.iter().any(|entry| node.is_null(*entry)) || self.chance(2);
        let path = [around, &[name.to_string()]].concat();
        let definition = definition + optional as u64;
        let own = if optional { OPTIONAL } else { REQUIRED };
        let group = |name: &str, repetition, children: usize| Struct::new().i32(3, repetition).binary(4, name.as_bytes()).i32(5, children as i64);
        match node {
            Node::Values(column) => Shape::Values { optional, leaf: self.leaf(name, column, own, path, [repetition, definition], schema, leaves) },
            Node::Structs { fields, .. } => {
                let repetition_of = self.changes.apply(Number::Repetition, own);
                let children = self.changes.apply(Number::Children, fields.len() as i64) as usize;
                let element = group(name, repetition_of, children);
                let element = self.extended(element);
                schema.push(element);
                let within: Vec<usize> = entries.iter().copied().filter(|entry| !node.is_null(*entry)).collect();
                let fields = fields.iter().map(|(name, field)| self.shape(name, field, &within, &path, [repetition, definition], schema, leaves)).collect();
                Shape::Structs { optional, fields }
            }
            Node::Lists { lists, values } => {
                let within: Vec<usize> = entries.iter().flat_map(|entry| lists[*entry].clone()).flatten().collect();
                // Without any nulls, older writers left out a level or two.
                if let Node::Structs { fields, .. } = &**values && !within.iter().any(|entry| values.is_null(*entry)) && self.exotic && self.chance(2) {
                    let mut path = path;
                    let mut name = name.to_string();
                    // Within the middle level of another list, it would look as if that was a struct.
                    let is_in_list = around.last().is_some_and(|name| ["list", "bag"].contains(&&name[..]));
                    if optional || is_in_list || self.chance(2) {
                        schema.push(group(&name, own, 1).i32(6, 3));
                        name = if fields.len() > 1 { self.random.pick(&["element", "list", "array"]).to_string() } else { self.random.pick(&["array", &format!("{name}_tuple")[..]]).to_string() };
                        path.push(name.clone());
                    }
                    schema.push(group(&name, REPEATED, fields.len()));
                    let fields = fields.iter().map(|(name, field)| self.shape(name, field, &within, &path, [repetition + 1, definition + 1], schema, leaves)).collect();
                    return Shape::Lists { optional, values: Box::new(Shape::Structs { optional: false, fields }) };
                }
                let element = group(name, own, 1).i32(6, 3);
                let element = if self.chance(2) { element.structure(10, Struct::new().structure(3, Struct::new())) } else { element };
                let element = self.extended(element);
                schema.push(element);
                let between = *self.random.pick(&["list", "bag"]);
                schema.push(group(between, REPEATED, 1));
                let name = *self.random.pick(&["element", "item", "array_element"]);
                let values = self.shape(name, values, &within, &[&path[..], &[between.to_string()]].concat(), [repetition + 1, definition + 1], schema, leaves);
                Shape::Lists { optional, values: Box::new(values) }
            }
            Node::Maps { maps, keys, values } => {
                let within: Vec<usize> = entries.iter().flat_map(|entry| maps[*entry].clone()).flatten().collect();
                let element = group(name, own, 1).i32(6, 1);
                let element = if self.chance(2) { element.structure(10, Struct::new().structure(2, Struct::new())) } else { element };
                let element = self.extended(element);
                schema.push(element);
                let between = *self.random.pick(&["key_value", "map", "entries"]);
                let element = group(between, REPEATED, 2);
                schema.push(if self.chance(3) { element.i32(6, 2) } else { element });
                let path = [&path[..], &[between.to_string()]].concat();
                let levels = [repetition + 1, definition + 1];
                let key = self.leaf("key", keys, REQUIRED, [&path[..], &["key".to_string()]].concat(), levels, schema, leaves);
                let value = self.shape("value", values, &within, &path, levels, schema, leaves);
                Shape::Maps { optional, key, value: Box::new(value) }
            }
        }
    }

    /// Declares a column with values, and returns its number.
    fn leaf<'a>(&mut self, name: &str, column: &'a TestColumn, own: i64, path: Vec<String>, most: [u64; 2], schema: &mut Vec<Struct>, leaves: &mut Vec<NestedLeaf<'a>>) -> usize {
        let physical = self.physical(column);
        schema.push(self.schema_element(name, column, own, physical));
        let levels = Levels { levels: [vec![], vec![]], most };
        let empty = TestColumn { name: path.join("."), values: vec![], ty: column.ty, texts: column.texts.clone(), nullable: true };
        leaves.push(NestedLeaf { path, physical, column: empty, levels, starts: vec![] });
        leaves.len() - 1
    }

    /// Only decimals, timestamps and some integers have a choice.
    fn physical<'a>(&mut self, column: &'a TestColumn) -> Physical<'a> {
        let digits = match column.ty {
            Type::Decimal { digits, .. } | Type::LargeDecimal { digits, .. } => digits,
            Type::Boolean => return Physical::Bit,
            Type::Float32 => return Physical::Float,
            Type::Float64 => return Physical::Double,
            Type::UInt64 => return Physical::Unsigned64,
            Type::Int64 if column.values.iter().flatten().all(|value| u32::try_from(*value).is_ok()) && self.chance(2) => return Physical::Unsigned32,
            Type::Int64 | Type::TimestampNs | Type::TimestampTzNs(_) | Type::TimeNs => return Physical::Int64,
            Type::Text | Type::Json => return Physical::Text(&column.texts),
            Type::Blob => return Physical::FixedText { texts: &column.texts, len: column.texts[0].len() },
            Type::Interval(_) => return Physical::Interval,
            Type::Timestamp | Type::TimestampTz(_) => {
                let all = |is_possible: fn(i64) -> bool| column.values.iter().flatten().all(|value| is_possible(*value));
                let mut possible = vec![Physical::Int64];
                // The old ones don't say whether they have a zone, so for DuckDB and us, they don't.
                possible.extend(column.ty.zone().is_none().then_some(Physical::Int96));
                possible.extend(all(|value| value % 1000 == 0).then_some(Physical::Milliseconds));
                return *self.random.pick(&possible);
            }
            Type::Time => {
                let are_whole = column.values.iter().flatten().all(|value| value % 1000 == 0);
                let mut possible = vec![Physical::Int64];
                possible.extend(are_whole.then_some(Physical::MillisecondsOfDay));
                return *self.random.pick(&possible);
            }
            _ => return Physical::Int32,
        };
        let needed = needed_bytes(10i128.pow(digits as u32) - 1);
        match self.random.below(8) {
            0 | 1 if digits <= 9 => Physical::Int32,
            0..3 if digits <= 18 => Physical::Int64,
            // Many programs always have 16.
            0..5 => Physical::FixedBytes { len: if digits > 18 && self.chance(2) { 16 } else { needed }, digits },
            5 => Physical::FixedBytes { len: needed + self.random.below(20), digits },
            6 => Physical::Bytes { more: 0, digits },
            // There should only be as many as necessary.
            _ => Physical::Bytes { more: self.random.below(10), digits },
        }
    }

    fn schema_element(&mut self, name: &str, column: &TestColumn, repetition: i64, physical: Physical) -> Struct {
        let mut element = Struct::new().i32(1, self.changes.apply(Number::PhysicalType, physical.number()));
        if let Some(len) = match physical { Physical::FixedBytes { len, .. } | Physical::FixedText { len, .. } => Some(len), Physical::Interval => Some(12), _ => None } {
            element = element.i32(2, self.changes.apply(Number::TypeLen, len as i64));
        }
        element = element.i32(3, self.changes.apply(Number::Repetition, repetition)).binary(4, name.as_bytes());
        if let Type::Interval(_) = column.ty {
            // There's no newer way.
            element = element.i32(6, self.changes.apply(Number::Meaning, 21));
            return self.extended(element);
        }
        // The older number for what the values mean, and the newer struct, which is a field of another one.
        let meaning = match column.ty {
            Type::Date => Some((6, 6, Struct::new())),
            Type::Time | Type::TimeNs => {
                let (converted, unit) = match physical {
                    _ if column.ty.has_nanos() => (None, 3),
                    Physical::MillisecondsOfDay => (Some(7), 1),
                    _ => (Some(8), 2),
                };
                // Without a date, nobody can say what that means, but DuckDB has another type for it as well.
                let is_utc = self.exotic && self.chance(2);
                let detail = Struct::new().bool(1, is_utc).structure(2, Struct::new().structure(unit, Struct::new()));
                if converted.is_none() {
                    element = element.structure(10, Struct::new().structure(7, detail));
                    return self.extended(element);
                }
                converted.map(|converted| (converted, 7, detail))
            }
            Type::Timestamp if physical == Physical::Int96 => None,
            Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) => {
                let (converted, unit) = match physical {
                    _ if column.ty.has_nanos() => (None, 3),
                    Physical::Milliseconds => (Some(9), 1),
                    _ => (Some(10), 2),
                };
                let detail = Struct::new().bool(1, column.ty.zone().is_some()).structure(2, Struct::new().structure(unit, Struct::new()));
                if converted.is_none() {
                    element = element.structure(10, Struct::new().structure(8, detail));
                    return self.extended(element);
                }
                converted.map(|converted| (converted, 8, detail))
            }
            Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } => {
                let (scale, digits) = (self.changes.apply(Number::Scale, scale as i64), self.changes.apply(Number::Digits, digits as i64));
                Some((5, 5, Struct::new().i32(1, scale).i32(2, digits)))
            }
            // It can also be an enumeration. Some files don't say anything.
            Type::Text => self.random.pick(&[None, Some((0, 1)), Some((4, 4))]).map(|(older, newer)| (older, newer, Struct::new())),
            Type::Json => Some((19, 12, Struct::new())),
            Type::Boolean | Type::Blob | Type::Float32 | Type::Float64 => None,
            // Without that, they would be other numbers.
            _ if physical.is_unsigned() => {
                let bits = if physical == Physical::Unsigned32 { 32u8 } else { 64 };
                Some((8 + bits.ilog2() as i64, 10, Struct::new().byte(1, bits).bool(2, false)))
            }
            _ => self.integer(column),
        };
        if let Some((converted, logical, detail)) = meaning {
            // The older one should always be there, and DuckDB ignores the other one without it.
            let (has_converted, has_logical) = (!self.exotic || self.chance(2), column.ty.zone().is_some() || self.chance(2));
            if has_converted {
                element = element.i32(6, self.changes.apply(Number::Meaning, converted));
                if let Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } = column.ty {
                    // It's optional if it's 0, but not for DuckDB.
                    if scale > 0 || !self.exotic || self.chance(2) {
                        element = element.i32(7, self.changes.apply(Number::Scale, scale as i64));
                    }
                    element = element.i32(8, self.changes.apply(Number::Digits, digits as i64));
                }
            }
            if has_logical || !has_converted {
                element = element.i32(9, 7).structure(10, Struct::new().structure(logical, detail));
            }
        }
        self.extended(element)
    }

    /// How a file can say that a column has integers. It can also not say anything, or that they are small.
    fn integer(&mut self, column: &TestColumn) -> Option<(i64, i64, Struct)> {
        let bits = if column.ty == Type::Int64 { 64u32 } else { *self.random.pick(&[8, 16, 32]) };
        let unsigned = bits <= 16 && self.chance(2);
        let (min, max) = if unsigned { (0, (1 << bits) - 1) } else { (i64::MIN >> (64 - bits), i64::MAX >> (64 - bits)) };
        if self.chance(2) || !column.values.iter().flatten().all(|v| (min..=max).contains(v)) {
            return None;
        }
        // That would be a type of its own, and calculations with it have less room.
        if !self.is_mixed && bits < 32 {
            return None;
        }
        let converted = if unsigned { 8 } else { 12 } + bits.ilog2() as i64;
        Some((converted, 10, Struct::new().byte(1, bits as u8).bool(2, !unsigned)))
    }

    fn other_field<'a>(&mut self, name: &str) -> Field<'a> {
        let group = |repetition, name: &str, children| Struct::new().i32(3, repetition).binary(4, name.as_bytes()).i32(5, children);
        let value = |ty, repetition, name: &str| Struct::new().i32(1, ty).i32(3, repetition).binary(4, name.as_bytes());
        let leaf = |ty, rest: &[&str], definition, repetition| {
            let path = [&[name], rest].concat().into_iter().map(String::from).collect();
            Leaf { ty, path, definition, repetition }
        };
        let (schema, leaves) = match self.random.below(8) {
            0 => (vec![value(DOUBLE, OPTIONAL, name)], vec![leaf(DOUBLE, &[], 1, 0)]),
            // Text, and a large unsigned integer.
            1 => (vec![value(BYTE_ARRAY, OPTIONAL, name).i32(6, 0)], vec![leaf(BYTE_ARRAY, &[], 1, 0)]),
            2 => (vec![value(INT64, OPTIONAL, name).i32(6, 14)], vec![leaf(INT64, &[], 1, 0)]),
            // A decimal with 38 digits.
            6 => {
                let schema = Struct::new().i32(1, FIXED_LEN_BYTE_ARRAY).i32(2, 16).i32(3, OPTIONAL).binary(4, name.as_bytes());
                (vec![schema.i32(6, 5).i32(7, 4).i32(8, 38)], vec![leaf(FIXED_LEN_BYTE_ARRAY, &[], 1, 0)])
            }
            // Two ways to write a list.
            3 => (vec![value(INT32, REPEATED, name)], vec![leaf(INT32, &[], 1, 1)]),
            4 => {
                let schema = vec![group(OPTIONAL, name, 1).i32(6, 3), group(REPEATED, "list", 1), value(INT64, OPTIONAL, "element")];
                (schema, vec![leaf(INT64, &["list", "element"], 3, 1)])
            }
            // A variant, which is the only type with a single byte in its annotation.
            5 => {
                let annotation = Struct::new().structure(16, Struct::new().byte(1, 1));
                let parts = [value(BYTE_ARRAY, REQUIRED, "metadata"), value(BYTE_ARRAY, REQUIRED, "value")];
                let schema = [group(OPTIONAL, name, 2).structure(10, annotation)].into_iter().chain(parts).collect();
                (schema, vec![leaf(BYTE_ARRAY, &["metadata"], 1, 0), leaf(BYTE_ARRAY, &["value"], 1, 0)])
            }
            _ => {
                let schema = vec![
                    group(OPTIONAL, name, 2),
                    group(OPTIONAL, "inner", 2),
                    value(INT32, REQUIRED, "a"),
                    value(INT64, OPTIONAL, "b"),
                    value(INT64, OPTIONAL, "c"),
                ];
                (schema, vec![leaf(INT32, &["inner", "a"], 2, 0), leaf(INT64, &["inner", "b"], 3, 0), leaf(INT64, &["c"], 2, 0)])
            }
        };
        Field::Other { schema, leaves }
    }

    fn row_group(&mut self, fields: &[Field], rows: Range<usize>) -> Struct {
        note!(self, "  row group of {} rows", rows.len());
        let start = self.bytes.len();
        let mut chunks = vec![];
        for field in fields {
            match field {
                Field::Column { column, optional, physical } => {
                    let levels = if *optional { [vec![], column.values.iter().map(|value| value.is_some() as u64).collect()] } else { [vec![], vec![]] };
                    let levels = Levels { levels, most: [0, *optional as u64] };
                    chunks.push(self.chunk(column, slice::from_ref(&column.name), levels, *physical, rows.clone(), &|row| row));
                }
                Field::Lists { column, nesting, physical, path, .. } => {
                    let levels = column.places.iter().map(|(list, place)| (*list, nesting.definition(*place))).unzip();
                    let most = [column.depth as u64, nesting.definition(nesting.value_place())];
                    chunks.push(self.chunk(&column.values, path, Levels { levels: levels.into(), most }, *physical, rows.clone(), &|row| column.starts[row]));
                }
                Field::Nested { leaves, first_row, .. } => for NestedLeaf { path, physical, column, levels, starts } in leaves {
                    chunks.push(self.chunk(column, path, levels.clone(), *physical, rows.clone(), &|row| starts[row - first_row]));
                },
                Field::Other { leaves, .. } => chunks.extend(leaves.iter().map(|leaf| self.other_chunk(leaf, rows.len()))),
            }
            // Bloom filters and indexes can be in between.
            if self.chance(4) {
                let gap = self.garbage(50);
                self.bytes.extend(gap);
            }
        }
        let size = (self.bytes.len() - start) as i64;
        let chunks = self.structs(Number::Chunks, chunks);
        let rows = self.changes.apply(Number::RowGroupRows, rows.len() as i64);
        let group = Struct::new().field(1, LIST, &chunks).i64(2, size).i64(3, rows);
        self.extended(group)
    }
}

// ---- Column chunks ----

struct Chunk<'a> {
    physical: Physical<'a>,
    levels: Levels,
    codec: Codec,
    dictionary: Option<Dictionary>,
    /// What each page is chosen from.
    encodings: Vec<i64>,
    versions: &'static [i64],
}

struct Dictionary {
    entries: Vec<i64>,
    codes: HashMap<i64, u64>,
}

impl Writer<'_> {
    /// `start_of` is where the values of a row start.
    fn chunk(&mut self, column: &TestColumn, path: &[String], levels: Levels, physical: Physical, rows: Range<usize>, start_of: &dyn Fn(usize) -> usize) -> Struct {
        const VERSIONS: [&[i64]; 3] = [&[DATA_PAGE], &[DATA_PAGE_V2], &[DATA_PAGE, DATA_PAGE_V2]];
        let codec = *self.random.pick(&[Codec::None, Codec::Snappy, Codec::Zstd]);
        let others = physical.encodings(self.exotic);
        let encodings = match self.random.below(5) {
            // A dictionary makes no sense for these.
            _ if physical == Physical::Bit => others.to_vec(),
            0 => vec![RLE_DICTIONARY],
            1 => vec![RLE_DICTIONARY, PLAIN],
            2 => [&[RLE_DICTIONARY], others].concat(),
            _ => vec![*self.random.pick(others)],
        };
        let versions = *self.random.pick(&VERSIONS);
        let entries = start_of(rows.start)..start_of(rows.end);
        // Only older pages can end within a row.
        let (pages, first_rows) = if levels.most[0] > 0 && versions == [DATA_PAGE] && self.chance(2) {
            (self.split(entries.clone(), 100), None)
        } else {
            let pages = self.split(rows.clone(), 100);
            let first_rows: Vec<usize> = pages.iter().map(|page| page.start - rows.start).collect();
            (pages.into_iter().map(|rows| start_of(rows.start)..start_of(rows.end)).collect(), Some(first_rows))
        };
        let dictionary = encodings.contains(&RLE_DICTIONARY).then(|| {
            // The writer can give up on it after some pages.
            let end = if !pages.is_empty() && self.chance(3) { self.random.pick(&pages).end } else { entries.end };
            self.dictionary(&column.values[entries.start..end], column)
        });
        note!(
            self,
            "    {}: levels up to {:?}, {:?} as {physical:?}{}",
            column.name,
            levels.most,
            column.ty,
            match codec {
                Codec::None => "",
                Codec::Snappy => ", Snappy",
                Codec::Zstd => ", zstd",
            }
        );

        let chunk = Chunk { physical, levels, codec, dictionary, encodings, versions };
        let start = self.bytes.len();
        if let Some(dictionary) = &chunk.dictionary {
            self.dictionary_page(dictionary, &chunk);
        }
        // Row groups without pages can have an offset that doesn't point to anything.
        let mut places: Vec<PagePlace> = vec![];
        for (i, page) in pages.iter().enumerate() {
            let start = self.bytes.len();
            self.data_page(&column.values[page.clone()], page.clone(), &chunk);
            places.push(PagePlace { start, len: self.bytes.len() - start, entries: page.clone(), first_row: first_rows.as_ref().map_or(0, |rows| rows[i]) });
            // Not before the first page, because that's where readers start.
            if self.chance(20) {
                self.skipped_page();
            }
        }
        let dictionary = match chunk.dictionary {
            Some(_) => Some(start),
            // Some writers do this, although it's optional.
            None => self.chance(4).then_some(0),
        };
        let values = &column.values[entries.clone()];
        let (statistics, filter) = (self.statistics(values, column.ty, physical), self.filter(values, physical));
        let index = if first_rows.is_some() && self.chance(2) { Some(self.index(column, &places, physical)) } else { None };
        let first_page = places.first().map_or(0, |place| place.start);
        self.metadata(Metadata { ty: physical.number(), path, codec: codec as i64, values: entries.len(), start, first_page, dictionary, statistics, filter, index })
    }

    /// The bounds don't have to be exact, and which one is the larger one doesn't mean anything if nobody knows how to compare the values.
    fn index(&mut self, column: &TestColumn, pages: &[PagePlace], physical: Physical) -> Index {
        let place = |page: &PagePlace, changes: &mut Changes| {
            let (start, len) = (changes.apply(Number::PageStart, page.start as i64), changes.apply(Number::PageLen, page.len as i64));
            Struct::new().i64(1, start).i32(2, len).i64(3, changes.apply(Number::FirstRow, page.first_row as i64))
        };
        let places = pages.iter().map(|page| place(page, self.changes)).collect();
        let places = self.structs(Number::IndexedPages, places);
        let mut places = Struct::new().field(1, LIST, &places);
        if self.chance(4) {
            places = places.list(2, I64, pages.iter().map(|_| zigzag(100)).collect());
        }
        let has_bounds = !self.chance(4);
        note!(self, "      index with{} bounds", if has_bounds { "" } else { "out" });
        let bounds = has_bounds.then(|| {
            let (mut are_empty, mut smallest, mut largest, mut nulls) = (vec![], vec![], vec![], vec![]);
            for page in pages {
                let values = &column.values[page.entries.clone()];
                let (min, max) = match physical.bounds(values) {
                    Some((min, max)) => {
                        let [min, max] = [min, max].map(|value| self.bound(Number::PageBound, value, physical));
                        let is_loose = self.chance(3);
                        self.bounds(min, max, is_loose, column.ty, physical)
                    }
                    None => (vec![], vec![]),
                };
                let is_empty = values.iter().all(Option::is_none);
                are_empty.push(vec![if self.changes.apply(Number::HasOnlyNulls, is_empty as i64) == 1 { 1 } else { 2 }]);
                smallest.push(binary(&min));
                largest.push(binary(&max));
                nulls.push(zigzag(self.changes.apply(Number::PageNulls, values.iter().filter(|value| value.is_none()).count() as i64)));
            }
            let mut bounds = Struct::new();
            for (id, kind, items) in [(1, 1, are_empty), (2, BINARY, smallest), (3, BINARY, largest)] {
                let len = self.changes.apply(Number::IndexedPages, items.len() as i64);
                bounds = bounds.field(id, LIST, &list(len as usize, kind, items));
            }
            // That they have no order is always right.
            bounds = bounds.i32(4, 0);
            if self.chance(2) { bounds.list(5, I64, nulls) } else { bounds }.end()
        });
        Index { bounds, places: self.extended(places).end() }
    }

    fn other_chunk(&mut self, leaf: &Leaf, rows: usize) -> Struct {
        let start = self.bytes.len();
        let mut levels = vec![];
        for most in [leaf.repetition, leaf.definition].into_iter().filter(|most| *most > 0) {
            // If all of them are 0, there's nothing in any row.
            let run = if rows > 0 { rle_run(0, rows, bits(most)) } else { vec![] };
            levels.extend((run.len() as u32).to_le_bytes());
            levels.extend(run);
        }
        let header = Struct::new().i32(1, rows as i64).i32(2, PLAIN).i32(3, RLE).i32(4, RLE);
        self.page(DATA_PAGE, 5, header, levels.len(), &levels);
        self.metadata(Metadata { ty: leaf.ty, path: &leaf.path, codec: 0, values: rows, start, first_page: start, dictionary: None, statistics: None, filter: None, index: None })
    }

    /// A Bloom filter with any number of blocks, for what files can have one. Many of them are so small that other values seem to be there as well.
    fn filter(&mut self, values: &[Option<i64>], physical: Physical) -> Option<Vec<u8>> {
        // DuckDB doesn't look for numbers that are stored in another way.
        let is_usual = matches!(physical, Physical::Int32 | Physical::Int64 | Physical::Unsigned64 | Physical::Text(_));
        if physical == Physical::Bit || !is_usual && !self.exotic || self.chance(2) {
            return None;
        }
        let most = values.len() / 16 + 2;
        let mut blocks = vec![[0; 8]; if self.chance(2) { 1 + self.random.below(most) } else { most.next_power_of_two() }];
        for value in values.iter().flatten() {
            let hash = bloom::hash(&physical.encode(*value));
            let place = bloom::place(hash, blocks.len());
            bloom::add(&mut blocks[place], hash);
        }
        note!(self, "      Bloom filter with {} blocks", blocks.len());
        let mut kind = || {
            let kind = self.changes.apply(Number::FilterKind, 1).clamp(1, 14);
            Struct::new().structure(kind, Struct::new())
        };
        let [algorithm, hash, compression] = [kind(), kind(), kind()];
        let size = self.changes.apply(Number::FilterBlocks, 32 * blocks.len() as i64);
        let mut filter = Struct::new().i32(1, size).structure(2, algorithm).structure(3, hash).structure(4, compression).end();
        filter.extend(blocks.iter().flatten().flat_map(|word| (self.changes.apply(Number::FilterWord, *word as i64) as u32).to_le_bytes()));
        Some(filter)
    }

    fn metadata(&mut self, chunk: Metadata) -> Struct {
        let encodings = [PLAIN, RLE, RLE_DICTIONARY, DELTA_BINARY_PACKED, DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY].map(zigzag).to_vec();
        let path = chunk.path.iter().map(|name| binary(name.as_bytes())).collect();
        let size = (self.bytes.len() - chunk.start) as i64;
        let (ty, codec) = (self.changes.apply(Number::PhysicalType, chunk.ty), self.changes.apply(Number::CodecNumber, chunk.codec));
        let mut metadata = Struct::new().i32(1, ty).list(2, I32, encodings).list(3, BINARY, path).i32(4, codec);
        metadata = metadata.i64(5, chunk.values as i64).i64(6, size).i64(7, self.changes.apply(Number::ChunkSize, size));
        if self.chance(4) {
            metadata = metadata.structs(8, (0..20).map(|_| Struct::new().binary(1, b"key")).collect());
        }
        metadata = metadata.i64(9, self.changes.apply(Number::FirstPage, chunk.first_page as i64));
        if let Some(offset) = chunk.dictionary {
            metadata = metadata.i64(11, self.changes.apply(Number::DictionaryPage, offset as i64));
        }
        if let Some(statistics) = chunk.statistics {
            metadata = metadata.structure(12, statistics);
        }
        if let Some(filter) = chunk.filter {
            metadata = metadata.i64(14, self.changes.apply(Number::FilterStart, self.bytes.len() as i64));
            // Older writers don't say that.
            if !self.chance(10) {
                metadata = metadata.i32(15, self.changes.apply(Number::FilterLen, filter.len() as i64));
            }
            self.bytes.extend(filter);
        }
        let metadata = self.extended(metadata);
        let mut all = Struct::new().i64(2, 0).structure(3, metadata);
        if let Some(Index { bounds, places }) = chunk.index {
            for (id, part) in [(4, Some(places)), (6, bounds)].into_iter().filter_map(|(id, part)| Some((id, part?))) {
                all = all.i64(id, self.changes.apply(Number::IndexStart, self.bytes.len() as i64)).i32(id + 1, self.changes.apply(Number::IndexLen, part.len() as i64));
                self.bytes.extend(part);
            }
        }
        all
    }

    /// One of the bounds of some values, as a number.
    fn bound(&mut self, number: Number, value: i64, physical: Physical) -> i64 {
        let bound = self.changes.apply(number, value);
        if let Physical::Text(texts) | Physical::FixedText { texts, .. } = physical { bound.rem_euclid(texts.len() as i64) } else { bound }
    }

    /// Both of them, as a file has them.
    fn bounds(&mut self, min: i64, max: i64, are_loose: bool, ty: Type, physical: Physical) -> (Vec<u8>, Vec<u8>) {
        let encode = |value: i64| physical.encode(value);
        match physical {
            // These have no order, so files shouldn't have any bounds, and readers can't use them.
            Physical::Interval => (encode(max), encode(min)),
            _ if !are_loose => (encode(min), encode(max)),
            Physical::Text(_) | Physical::FixedText { .. } => self.shortened(encode(min), encode(max)),
            _ => {
                // The type is one with more bits.
                let limits = if physical == Physical::Unsigned32 { (0, u32::MAX as i64) } else { limits(ty) };
                let (loose, (lowest, highest)) = (self.random.below(1000) as i64, limits);
                (encode(min.saturating_sub(loose).max(lowest)), encode(max.saturating_add(loose).min(highest)))
            }
        }
    }

    /// Any part of the statistics can be missing, and bounds don't have to be exact.
    fn statistics(&mut self, values: &[Option<i64>], ty: Type, physical: Physical) -> Option<Struct> {
        // Nobody knows how to compare these. We ignore their bounds, but DuckDB doesn't.
        if self.chance(4) || physical == Physical::Int96 && !self.exotic {
            return None;
        }
        let (all, old) = (self.chance(2), self.old_statistics);
        let [has_nulls, has_max, has_min] = [(); 3].map(|()| all || self.chance(2));
        let [has_old, has_max, has_min] = [old || self.chance(2), has_max && !old, has_min && !old];
        let nulls = self.changes.apply(Number::Nulls, values.iter().filter(|v| v.is_none()).count() as i64);
        let bounds = physical.bounds(values).map(|(min, max)| (self.bound(Number::Bound, min, physical), self.bound(Number::Bound, max, physical)));
        let encode = |value: i64| physical.encode(value);

        let mut statistics = Struct::new();
        let mut noted = String::new();
        // Older writers have compared them as if they had a sign, and nobody but us expects that.
        let old_bounds = if physical.is_unsigned() {
            let present = || values.iter().flatten().map(|value| (physical.stored(*value), *value));
            present().min().zip(present().max()).map(|((_, min), (_, max))| (min, max)).filter(|_| self.exotic)
        } else {
            bounds
        };
        if let Some((min, max)) = old_bounds.filter(|_| has_old) {
            // It was never clear how to compare bytes for these, so they can be the wrong way around. DuckDB and
            // DataFusion trust them anyway.
            let (min, max) = if physical.is_integer() || physical == Physical::Bit || !self.exotic { (min, max) } else { (max, min) };
            write!(noted, " old max {max}, old min {min},").unwrap();
            statistics = statistics.binary(1, &encode(max)).binary(2, &encode(min));
        }
        if has_nulls {
            write!(noted, " {nulls} nulls").unwrap();
            statistics = statistics.i64(3, nulls);
        }
        if let Some((min, max)) = bounds {
            let is_loose = self.chance(3);
            let (min, max) = self.bounds(min, max, is_loose, ty, physical);
            if has_max {
                write!(noted, " max {}", max.escape_ascii()).unwrap();
                statistics = statistics.binary(5, &max);
            }
            if has_min {
                write!(noted, " min {}", min.escape_ascii()).unwrap();
                statistics = statistics.binary(6, &min);
            }
            if self.chance(2) {
                statistics = statistics.bool(7, !is_loose).bool(8, !is_loose);
            }
        }
        note!(self, "      statistics:{noted}");
        Some(statistics)
    }

    /// Bounds for strings that are shorter than the smallest and largest one.
    fn shortened(&mut self, min: Vec<u8>, max: Vec<u8>) -> (Vec<u8>, Vec<u8>) {
        let len = self.random.below(20);
        let mut higher: Vec<char> = String::from_utf8(max.clone()).unwrap().chars().take(len).collect();
        // Without the rest, it's only a bound if its last character comes later.
        let higher = higher.pop().map(|last| higher.iter().chain([&char::from_u32(last as u32 + 1).unwrap()]).collect::<String>());
        let lower: String = String::from_utf8(min).unwrap().chars().take(len).collect();
        (lower.into_bytes(), higher.map_or(max, String::into_bytes))
    }

    /// A dictionary with these values in any order. Some of its entries may not be used.
    fn dictionary(&mut self, values: &[Option<i64>], column: &TestColumn) -> Dictionary {
        let mut entries: Vec<i64> = values.iter().flatten().copied().collect();
        entries.sort();
        entries.dedup();
        let unused = if self.chance(3) { *self.random.pick(&[1, 10, 300, 20_000]) } else { 0 };
        for _ in 0..self.random.below(unused + 1) {
            let is_new = entries.is_empty() || self.chance(2);
            entries.push(match column.ty {
                _ if !is_new => *self.random.pick(&entries),
                Type::Text | Type::Blob | Type::Json => self.random.below(column.texts.len()) as i64,
                Type::Interval(_) => self.random.below(1 << 40) as i64,
                ty => (self.random.next() as i64 % limits(ty).1).max(limits(ty).0),
            });
        }
        if self.random.below(4) > 0 {
            for i in 1..entries.len() {
                entries.swap(i, self.random.below(i + 1));
            }
        }
        let codes = entries.iter().enumerate().map(|(code, entry)| (*entry, code as u64)).collect();
        Dictionary { entries, codes }
    }
}

// ---- Pages ----

impl Writer<'_> {
    fn dictionary_page(&mut self, dictionary: &Dictionary, chunk: &Chunk) {
        note!(self, "      dictionary with {} values", dictionary.entries.len());
        let content = self.plain(chunk.physical, &dictionary.entries);
        let data = self.compress(&content, chunk.codec);
        let count = self.changes.apply(Number::DictionaryValues, dictionary.entries.len() as i64);
        let mut header = Struct::new().i32(1, count).i32(2, *self.random.pick(&[PLAIN, PLAIN_DICTIONARY]));
        if self.chance(2) {
            header = header.bool(3, dictionary.entries.is_sorted());
        }
        self.page(DICTIONARY_PAGE, 7, header, content.len(), &data);
    }

    /// Readers have to ignore pages of types that they don't know.
    fn skipped_page(&mut self) {
        // DuckDB and DataFusion reject unknown types, although the specification says that they can be skipped.
        // DuckDB also mistakes the content of index pages for the next page.
        let ty = if self.exotic { *self.random.pick(&[INDEX_PAGE, 4, 100]) } else { INDEX_PAGE };
        let content = if self.exotic { self.garbage(200) } else { vec![] };
        note!(self, "      page of type {ty} with {} bytes", content.len());
        self.page(ty, 6, Struct::new(), content.len(), &content);
    }

    fn data_page(&mut self, values: &[Option<i64>], entries: Range<usize>, chunk: &Chunk) {
        let present: Vec<i64> = values.iter().flatten().copied().collect();
        let nulls = values.len() - present.len();
        let codes = chunk.dictionary.as_ref().and_then(|d| present.iter().map(|v| d.codes.get(v).copied()).collect::<Option<Vec<_>>>());
        let mut encoding = *self.random.pick(&chunk.encodings);
        if encoding == RLE_DICTIONARY && codes.is_none() {
            // Some values aren't in the dictionary.
            encoding = *self.random.pick(chunk.physical.encodings(self.exotic));
        }
        // All values need the same size. DuckDB can only read this for floats.
        if encoding == PLAIN && self.exotic && ![BYTE_ARRAY, INT96, BOOLEAN].contains(&chunk.physical.number()) && self.chance(2) {
            encoding = BYTE_STREAM_SPLIT;
        }
        let mut detail = String::new();
        let content = match (encoding, codes) {
            // Strictly, these encodings start with something even if there are no values, which DuckDB insists on.
            _ if present.is_empty() && self.exotic && self.chance(2) => vec![],
            (PLAIN, _) => self.plain(chunk.physical, &present),
            (BYTE_STREAM_SPLIT, _) => {
                let plain = chunk.physical.plain(&present);
                let size = plain.len() / present.len().max(1);
                (0..size).flat_map(|byte| plain.iter().skip(byte).step_by(size)).copied().collect()
            }
            (RLE_DICTIONARY, Some(codes)) => self.codes(&codes, chunk.dictionary.as_ref().unwrap().entries.len(), &mut detail),
            (RLE, _) => {
                let runs = self.hybrid(&present.iter().map(|value| *value as u64).collect::<Vec<_>>(), 1);
                let len = self.changes.apply(Number::RunsLen, runs.len() as i64);
                [(len as u32).to_le_bytes().to_vec(), runs].concat()
            }
            (DELTA_BINARY_PACKED, _) => {
                let stored: Vec<i64> = present.iter().map(|value| chunk.physical.stored(*value)).collect();
                self.delta(&stored, chunk.physical == Physical::Int32, &mut detail)
            }
            _ => {
                let values: Vec<Vec<u8>> = present.iter().map(|value| chunk.physical.encode(*value)).collect();
                let values: Vec<&[u8]> = values.iter().map(Vec::as_slice).collect();
                if encoding == DELTA_BYTE_ARRAY { self.delta_bytes(&values, &mut detail) } else { self.delta_length(&values, &mut detail) }
            }
        };
        let Levels { levels, most } = &chunk.levels;
        let is_nested = most[0] > 0;
        let rows = if is_nested { levels[0][entries.clone()].iter().filter(|level| **level == 0).count() } else { values.len() };
        // Of each kind, unless there are none.
        let levels: Vec<Vec<u8>> = levels.iter().zip(most).filter(|(_, most)| **most > 0).map(|(levels, most)| {
            let mut levels = levels[entries.clone()].to_vec();
            if chunk.levels.most != [0, 1] {
                levels.iter_mut().for_each(|level| *level = self.changes.apply(Number::Level, *level as i64) as u64 & ((1 << bits(*most)) - 1));
            }
            self.hybrid(&levels, bits(*most))
        }).collect();
        if encoding == RLE_DICTIONARY && self.chance(2) {
            encoding = PLAIN_DICTIONARY;
        }

        let version = *self.random.pick(chunk.versions);
        let (count, encoding) = (self.changes.apply(Number::Values, values.len() as i64), self.changes.apply(Number::Encoding, encoding));
        if version == DATA_PAGE {
            note!(self, "      v1 page with {count} values, {nulls} nulls, encoding {encoding}{detail}");
            let mut with_levels = vec![];
            for levels in &levels {
                let len = self.changes.apply(Number::LevelsLen, levels.len() as i64) as u32;
                with_levels.extend(len.to_le_bytes());
                with_levels.extend(levels);
            }
            let content = [with_levels, content].concat();
            let data = self.compress(&content, chunk.codec);
            // parquet-java writes the old encoding if there are no levels.
            let unused = *self.random.pick(&[RLE, BIT_PACKED]);
            let [repetition, definition] = most.map(|most| self.changes.apply(Number::LevelEncoding, if most > 0 { RLE } else { unused }));
            let mut header = Struct::new().i32(1, count).i32(2, encoding).i32(3, definition).i32(4, repetition);
            if self.chance(4) {
                header = header.structure(5, Struct::new().i64(3, nulls as i64));
            }
            self.page(DATA_PAGE, 5, header, content.len(), &data);
        } else {
            let compressed = chunk.codec != Codec::None && self.random.below(4) > 0;
            note!(self, "      v2 page with {count} values, {nulls} nulls, encoding {encoding}{detail}{}", if compressed { ", compressed" } else { "" });
            // parquet-java doesn't write anything in this case, although an empty page also takes some bytes with all codecs.
            let is_left_out = content.is_empty() && self.chance(2);
            let data = self.compress(&content, if compressed && !is_left_out { chunk.codec } else { Codec::None });
            let mut len = |levels: Option<&Vec<u8>>| levels.map_or(0, |levels| self.changes.apply(Number::LevelsLen, levels.len() as i64));
            let (repetition, definition) = (len(levels.first().filter(|_| is_nested)), len(levels.last()));
            let mut header = Struct::new().i32(1, count).i32(2, nulls as i64).i32(3, rows as i64).i32(4, encoding).i32(5, definition).i32(6, repetition);
            // Pages are compressed unless they say otherwise. That means nothing in chunks without a codec.
            if compressed != (chunk.codec != Codec::None) || self.chance(2) {
                header = header.bool(7, self.changes.apply(Number::IsCompressed, compressed as i64) != 0);
            }
            if self.chance(4) {
                header = header.structure(8, Struct::new().i64(3, nulls as i64));
            }
            let levels = levels.concat();
            self.page(DATA_PAGE_V2, 8, header, levels.len() + content.len(), &[levels, data].concat());
        }
    }

    /// `field` is where the part of the header goes that only this type of page has.
    fn page(&mut self, ty: i64, field: i64, header: Struct, uncompressed_len: usize, data: &[u8]) {
        let ty = self.changes.apply(Number::PageType, ty);
        let (uncompressed_len, len) = (self.changes.apply(Number::UncompressedLen, uncompressed_len as i64), self.changes.apply(Number::CompressedLen, data.len() as i64));
        let page = Struct::new().i32(1, ty).i32(2, uncompressed_len).i32(3, len).structure(field, header);
        let page = self.extended(page).end();
        self.bytes.extend(page);
        self.bytes.extend(data);
    }

    fn compress(&mut self, data: &[u8], codec: Codec) -> Vec<u8> {
        let below = &mut |n| self.random.below(n);
        let mut data = match codec {
            Codec::None => return data.to_vec(),
            Codec::Snappy => ::random::snappy::compress(data, below),
            Codec::Zstd => ::random::zstd::compress(data, below),
        };
        if self.changes.is_active {
            let fields = if codec == Codec::Snappy { in_snappy(&data) } else { in_zstd(&data) };
            self.changes.apply_to(fields, &mut data);
        }
        data
    }

    /// Values of a page or a dictionary, one after the other.
    fn plain(&mut self, physical: Physical, values: &[i64]) -> Vec<u8> {
        let mut bytes = physical.plain(values);
        if physical.number() == BYTE_ARRAY && self.changes.is_active {
            let mut at = 0;
            for value in values {
                let len = physical.encode(*value).len();
                let new = self.changes.apply(Number::TextLen, len as i64) as u32;
                bytes[at..at + 4].copy_from_slice(&new.to_le_bytes());
                at += 4 + len;
            }
        }
        bytes
    }
}

// ---- Encodings ----

/// How many bits a number needs.
fn bits(number: u64) -> usize {
    64 - number.leading_zeros() as usize
}

/// Packs numbers without gaps, starting at the lowest bit of the first byte.
pub fn pack(values: &[u64], width: usize) -> Vec<u8> {
    let mut bytes = vec![];
    let (mut buffer, mut used) = (0u128, 0);
    for value in values {
        buffer |= (*value as u128) << used;
        used += width;
        while used >= 8 {
            bytes.push(buffer as u8);
            buffer >>= 8;
            used -= 8;
        }
    }
    bytes.extend((used > 0).then_some(buffer as u8));
    bytes
}

fn rle_run(value: u64, count: usize, width: usize) -> Vec<u8> {
    run((count as u64) << 1, value, width)
}

fn run(header: u64, value: u64, width: usize) -> Vec<u8> {
    [&varint(header), &value.to_le_bytes()[..width.div_ceil(8)]].concat()
}

impl Writer<'_> {
    /// Codes for a dictionary with this many entries.
    fn codes(&mut self, codes: &[u64], entries: usize, detail: &mut String) -> Vec<u8> {
        let needed = codes.iter().max().map_or(0, |code| bits(*code));
        // The width can be different in each page, and larger than necessary.
        let width = match self.random.below(6) {
            0..3 => bits(entries.saturating_sub(1) as u64),
            3 | 4 => needed,
            _ => needed + self.random.below(33 - needed),
        };
        write!(detail, ", {width} bits").unwrap();
        let most = if width == 0 { 0 } else { u64::MAX >> (64 - width) };
        let codes: Vec<u64> = codes.iter().map(|code| self.changes.apply(Number::Code, *code as i64) as u64 & most).collect();
        [vec![self.changes.apply(Number::Width, width as i64) as u8], self.hybrid(&codes, width)].concat()
    }

    /// A mix of runs and bit-packed groups.
    fn hybrid(&mut self, mut values: &[u64], width: usize) -> Vec<u8> {
        let (longest, repeated) = (*self.random.pick(&[1, 10, 50, 1000, usize::MAX]), self.random.below(5));
        let mut bytes = vec![];
        while !values.is_empty() {
            let wanted = 1 + self.random.below(longest);
            if self.random.below(4) < repeated {
                let same = values.iter().take_while(|v| **v == values[0]).count();
                let count = same.min(wanted);
                let (header, value) = (self.changes.apply(Number::Run, (count as i64) << 1), self.changes.apply(Number::RunValue, values[0] as i64));
                bytes.extend(run(header as u64, value as u64, width));
                values = &values[count..];
            } else {
                let groups = wanted.min(values.len()).div_ceil(8);
                let (now, later) = values.split_at(values.len().min(groups * 8));
                let mut packed = pack(&self.padded(now, groups * 8, width), width);
                if now.len() < groups * 8 && self.chance(3) {
                    // Some writers leave out what isn't needed of the last group, although they shouldn't.
                    packed.truncate((now.len() * width).div_ceil(8));
                }
                bytes.extend(varint(self.changes.apply(Number::Run, (groups as i64) << 1 | 1) as u64));
                bytes.extend(packed);
                values = later;
            }
        }
        bytes
    }

    fn delta(&mut self, values: &[i64], is_narrow: bool, detail: &mut String) -> Vec<u8> {
        let block: usize = 128 * self.random.pick(&[1, 1, 2, 3, 10]);
        let counts: Vec<usize> = (1..=block / 32).filter(|n| (block / 32).is_multiple_of(*n)).collect();
        let miniblocks = *self.random.pick(&counts);
        // Differences of 32-bit integers should wrap around, but DuckDB writes them with up to 33 bits.
        let wraps = is_narrow && self.chance(2);
        let widest = if wraps { 32 } else { 64 };
        write!(detail, ", blocks of {block} values in {miniblocks}{}", if wraps { ", wrapping" } else { "" }).unwrap();

        let header = [(Number::BlockLen, block), (Number::Miniblocks, miniblocks), (Number::DeltaCount, values.len())];
        let mut bytes: Vec<u8> = header.iter().flat_map(|(number, value)| varint(self.changes.apply(*number, *value as i64) as u64)).collect();
        bytes.extend(zigzag(self.changes.apply(Number::First, values.first().copied().unwrap_or(0))));
        let difference = |w: &[i64]| if wraps { (w[1] as i32).wrapping_sub(w[0] as i32) as i64 } else { w[1].wrapping_sub(w[0]) };
        let differences: Vec<i64> = values.windows(2).map(difference).collect();
        for differences in differences.chunks(block) {
            let min = *differences.iter().min().unwrap();
            let (mut widths, mut data) = (vec![], vec![]);
            for miniblock in differences.chunks(block / miniblocks) {
                let miniblock: Vec<u64> = miniblock.iter().map(|d| d.wrapping_sub(min) as u64).collect();
                let needed = bits(*miniblock.iter().max().unwrap());
                let width = if self.chance(4) { needed + self.random.below(widest + 1 - needed) } else { needed };
                widths.push(self.changes.apply(Number::DeltaWidth, width as i64) as u8);
                data.extend(pack(&self.padded(&miniblock, block / miniblocks, width), width));
            }
            // The widths of miniblocks that aren't there can be anything.
            widths.resize_with(miniblocks, || self.random.next() as u8);
            let min = self.changes.apply(Number::LeastDelta, min);
            bytes.extend([zigzag(min), widths, data].concat());
        }
        bytes
    }

    /// All lengths, and then the bytes.
    fn delta_length(&mut self, values: &[&[u8]], detail: &mut String) -> Vec<u8> {
        let lengths: Vec<i64> = values.iter().map(|value| self.changes.apply(Number::TextLen, value.len() as i64)).collect();
        [self.delta(&lengths, true, detail), values.concat()].concat()
    }

    /// How many bytes each value has in common with the one before, and then the others.
    fn delta_bytes(&mut self, values: &[&[u8]], detail: &mut String) -> Vec<u8> {
        // Writers don't have to use everything that they could.
        let most = *self.random.pick(&[0, 5, 1000, usize::MAX]);
        let before = [&[][..]].into_iter().chain(values.iter().copied());
        let common = |(before, value): (&[u8], &&[u8])| before.iter().zip(*value).take_while(|(a, b)| a == b).count().min(most);
        let mut common: Vec<usize> = before.zip(values).map(common).collect();
        if self.chance(2) {
            common.iter_mut().for_each(|len| *len = self.random.below(*len + 1));
        }
        let rest: Vec<&[u8]> = values.iter().zip(&common).map(|(value, common)| &value[*common..]).collect();
        let common: Vec<i64> = common.iter().map(|len| self.changes.apply(Number::SharedLen, *len as i64)).collect();
        [self.delta(&common, true, detail), self.delta_length(&rest, detail)].concat()
    }

    /// Adds random numbers, which readers have to ignore.
    fn padded(&mut self, values: &[u64], len: usize, width: usize) -> Vec<u64> {
        let mut values = values.to_vec();
        values.resize_with(len, || if width == 0 { 0 } else { self.random.next() >> (64 - width) });
        values
    }
}

// ---- Random choices ----

impl Writer<'_> {
    /// True once in `n` times.
    fn chance(&mut self, n: usize) -> bool {
        self.random.below(n) == 0
    }

    fn garbage(&mut self, most: usize) -> Vec<u8> {
        (0..self.random.below(most + 1)).map(|_| self.random.next() as u8).collect()
    }

    /// Splits rows into up to `most` pieces, or a few more. Some are empty.
    fn split(&mut self, rows: Range<usize>, most: usize) -> Vec<Range<usize>> {
        let size = *self.random.pick(&[1, 10, 100, 2048, 5000, 100_000]);
        let mut pieces = vec![];
        let mut start = rows.start;
        while start < rows.end {
            let len = match self.random.below(8) {
                0 => 0,
                1 => size,
                _ => self.random.below(size + 1),
            };
            let end = if pieces.len() + 1 < most { rows.end.min(start + len) } else { rows.end };
            pieces.push(start..end);
            start = end;
        }
        if self.chance(8) {
            pieces.push(start..start);
        }
        pieces
    }

    /// The format reserves a field in every struct for extensions, which readers have to skip.
    fn extended(&mut self, fields: Struct) -> Struct {
        if self.chance(8) { fields.binary(32767, b"extension") } else { fields }
    }
}

// ---- Thrift's compact protocol ----

const BYTE: u8 = 3;
const I32: u8 = 5;
const I64: u8 = 6;
const BINARY: u8 = 8;
const LIST: u8 = 9;
const STRUCT: u8 = 12;

pub fn varint(mut value: u64) -> Vec<u8> {
    let mut bytes = vec![];
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
    bytes
}

pub fn zigzag(value: i64) -> Vec<u8> {
    varint((value << 1 ^ value >> 63) as u64)
}

fn binary(bytes: &[u8]) -> Vec<u8> {
    [varint(bytes.len() as u64), bytes.to_vec()].concat()
}

fn list(len: usize, kind: u8, items: Vec<Vec<u8>>) -> Vec<u8> {
    let header = if len < 15 { vec![(len as u8) << 4 | kind] } else { [vec![0xf0 | kind], varint(len as u64)].concat() };
    [header, items.concat()].concat()
}

/// A struct whose fields are added in the order of their numbers.
pub struct Struct {
    bytes: Vec<u8>,
    last: i64,
}

impl Struct {
    pub fn new() -> Self {
        Struct { bytes: vec![], last: 0 }
    }

    pub fn field(mut self, id: i64, kind: u8, value: &[u8]) -> Self {
        let step = id - self.last;
        if step < 16 {
            self.bytes.push((step as u8) << 4 | kind);
        } else {
            self.bytes.push(kind);
            self.bytes.extend(zigzag(id));
        }
        self.bytes.extend(value);
        self.last = id;
        self
    }

    pub fn i32(self, id: i64, value: i64) -> Self {
        self.field(id, I32, &zigzag(value))
    }

    pub fn i64(self, id: i64, value: i64) -> Self {
        self.field(id, I64, &zigzag(value))
    }

    pub fn byte(self, id: i64, value: u8) -> Self {
        self.field(id, BYTE, &[value])
    }

    /// Its value is part of the type.
    pub fn bool(self, id: i64, value: bool) -> Self {
        self.field(id, if value { 1 } else { 2 }, &[])
    }

    pub fn binary(self, id: i64, bytes: &[u8]) -> Self {
        self.field(id, BINARY, &binary(bytes))
    }

    pub fn structure(self, id: i64, fields: Struct) -> Self {
        self.field(id, STRUCT, &fields.end())
    }

    pub fn structs(self, id: i64, items: Vec<Struct>) -> Self {
        self.list(id, STRUCT, items.into_iter().map(Struct::end).collect())
    }

    pub fn list(self, id: i64, kind: u8, items: Vec<Vec<u8>>) -> Self {
        self.field(id, LIST, &list(items.len(), kind, items))
    }

    pub fn end(mut self) -> Vec<u8> {
        self.bytes.push(0);
        self.bytes
    }
}
