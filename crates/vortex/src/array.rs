//! Arrays, which are what a segment has: a tree of encodings, for example a dictionary whose codes are packed.
//!
//! ```text
//! buffer │ buffer │ ... │ the tree as a FlatBuffer │ its length (u32)
//! ```
//!
//! An array is [opened](Array::open) once. That checks everything about its structure, so that a broken file is noticed early, and decodes whatever is needed to find single values, such as where each
//! run ends. After that, any of its values can be [decoded](Array::decode).
//!
//! This is the simple way to read them, one value at a time. It's what generated code is compared with, and what reads everything that has none.

use crate::{
    flat::{Table, Vector, array, u32_at},
    packed::{Packed, Patches},
    proto::{Message, Scalar, decimal},
    texts::{Codes, Pairs, Plain, Views},
    types::{DType, Kind, Meaning, Number, Shape, Step},
    values::{Content, ELEMENT, Elements, Room, Values},
};
use extension::{Error, broken, fail, require};
use std::{cell::OnceCell, collections::BTreeSet, sync::Arc};

/// How a segment describes an array.
pub struct Node<'a> {
    pub encoding: &'a str,
    metadata: &'a [u8],
    children: Vec<Node<'a>>,
    buffers: Vec<&'a [u8]>,
}

/// How deep arrays and layouts can be nested. The official writer stops after a few.
pub const MOST_NESTED: usize = 64;

/// At least how many bytes a table has: where its description is, and the reference to it. If the same ones are used over and over, a few bytes can stand for any number of them. So there's a limit
/// for how many that are, going by the bytes, and a few more, because writers can also do that where it's fine.
pub const SMALLEST_TABLE: usize = 8;

impl<'a> Node<'a> {
    /// `names` are those of all encodings in the file. The tree can also be outside of the segment.
    pub fn parse(segment: &'a [u8], tree: Option<&'a [u8]>, names: &'a [String]) -> Self {
        let tree = tree.unwrap_or_else(|| {
            let end = segment.len().checked_sub(4).unwrap_or_else(|| broken("a part of it is empty"));
            let len = u32_at(segment, end) as usize;
            require(len <= end, "the description of a part is longer than the part");
            &segment[end - len..end]
        });
        let table = Table::root(tree);
        let buffers = Node::buffers(segment, table.vector(1));
        let Some(root) = table.table(0) else { broken("a part of it has no description") };
        Node::of(root, &buffers, names, 0, &mut (2 * tree.len() / SMALLEST_TABLE + 16))
    }

    fn buffers(segment: &'a [u8], places: Vector) -> Vec<&'a [u8]> {
        let mut at = 0;
        let mut next = |number: usize| {
            // How many bytes come before it (u16), its alignment (u8), how it's compressed (u8), and its length (u32).
            let place: [u8; 8] = places.value(number);
            require(place[3] == 0, "a part of it is compressed in a way that can't be read yet");
            let start = at + u16::from_le_bytes([place[0], place[1]]) as usize;
            at = start + u32::from_le_bytes(array(&place, 4)) as usize;
            segment.get(start..at).unwrap_or_else(|| broken("a part of it is shorter than the file says"))
        };
        (0..places.len).map(&mut next).collect()
    }

    fn of(table: Table<'a>, all: &[&'a [u8]], names: &'a [String], depth: usize, left: &mut usize) -> Self {
        require(depth < MOST_NESTED, "its encodings are nested too deep");
        *left = left.checked_sub(1).unwrap_or_else(|| broken("it has far more encodings than there are bytes for"));
        let Some(encoding) = names.get(table.u16(0) as usize) else { broken("it has an encoding without a name") };
        let numbers = table.vector(3);
        let buffers = (0..numbers.len).map(|i| *all.get(numbers.u16(i) as usize).unwrap_or_else(|| broken("a buffer in it isn't there"))).collect();
        Node { encoding, metadata: table.bytes(1), children: table.vector(2).tables().map(|child| Node::of(child, all, names, depth + 1, left)).collect(), buffers }
    }

    /// The names of its encodings.
    pub fn encodings(&self, into: &mut BTreeSet<&'a str>) {
        into.insert(self.encoding);
        self.children.iter().for_each(|child| child.encodings(into));
    }

    fn child(&self, number: usize) -> &Node<'a> {
        self.children.get(number).unwrap_or_else(|| broken("a part of an encoding is missing"))
    }

    fn buffer(&self, number: usize) -> &'a [u8] {
        self.buffers.get(number).unwrap_or_else(|| broken("a buffer of an encoding is missing"))
    }
}

/// An array that can be decoded.
pub struct Array<'a> {
    pub len: usize,
    pub ty: DType,
    /// Which part of it is needed, if it has structs.
    path: Vec<Step>,
    pub encoding: Encoding<'a>,
}

type Child<'a> = Box<Array<'a>>;

/// Which values aren't null, if any are.
type Valid<'a> = Option<Child<'a>>;

/// Numbers that never get smaller, such as places. They're only decoded once somebody needs them.
pub struct Ascending<'a> {
    pub array: Child<'a>,
    /// The last one can't be smaller, if there is one.
    pub least_end: usize,
    all: OnceCell<Vec<usize>>,
    room: Room<'a>,
}

impl<'a> Ascending<'a> {
    pub fn new(array: Child<'a>, least_end: usize, room: Room<'a>) -> Self {
        Ascending { array, least_end, all: OnceCell::new(), room }
    }

    pub fn all(&self) -> &[usize] {
        self.all.get_or_init(|| {
            let all = self.array.all_sizes(&self.room);
            require(all.is_sorted(), "places in it aren't in order");
            require(self.least_end == 0 || all.last().is_some_and(|end| *end >= self.least_end), "the runs in it end before the last row");
            all
        })
    }
}

pub enum Encoding<'a> {
    /// All of them are null.
    Nulls,
    Plain { number: Number, bytes: &'a [u8], valid: Valid<'a> },
    Bits { bytes: &'a [u8], offset: usize, valid: Valid<'a> },
    /// Booleans with a byte each.
    Bytes { bytes: &'a [u8], valid: Valid<'a> },
    Decimals { size: usize, bytes: &'a [u8], valid: Valid<'a> },
    Constant(Values<'a>),
    Sequence { first: i128, step: i128 },
    Packed { packed: Packed<'a>, patches: Option<Patches<'a>>, valid: Valid<'a> },
    /// A number that's added to all others.
    Added { number: i128, to: Child<'a> },
    /// 0, -1, 1, -2 and so on as 0, 1, 2, 3.
    ZigZag(Child<'a>),
    /// The same values, only with another type.
    Same(Child<'a>),
    /// Whole numbers that are multiplied with these to get a float.
    Scaled { by: [f64; 2], numbers: Child<'a>, patches: Option<Patches<'a>> },
    /// Floats whose first bits are only a few different ones, and whose others are packed.
    Halves { first: Vec<i128>, codes: Child<'a>, rest: Child<'a>, rest_bits: usize, patches: Option<Patches<'a>> },
    /// Days, seconds and the rest of a moment.
    Moments { in_a_second: i128, parts: Box<[Array<'a>; 3]> },
    Dictionary { codes: Child<'a>, values: Child<'a> },
    /// Where each run ends, counted from `offset` rows before the first one.
    Runs { ends: Ascending<'a>, offset: usize, values: Child<'a> },
    /// Each block of 1,024 values has a dictionary of its own. These are where they start.
    BlockRuns { starts: Vec<usize>, offset: usize, indices: Child<'a>, values: Child<'a> },
    /// One value for all rows without another one.
    Sparse { fill: Values<'a>, patches: Patches<'a> },
    Texts { texts: Plain<'a>, valid: Valid<'a> },
    Views { views: Views<'a>, valid: Valid<'a> },
    Codes { codes: Codes<'a>, lengths: Child<'a>, valid: Valid<'a> },
    Pairs { pairs: Pairs<'a>, lengths: Child<'a>, valid: Valid<'a> },
    Lists { starts: Vec<usize>, elements: Child<'a>, valid: Valid<'a> },
    /// The same, but in any order, and with anything between them.
    ListViews { starts: Child<'a>, lengths: Child<'a>, elements: Child<'a>, valid: Valid<'a> },
    FixedLists { len: usize, elements: Child<'a>, valid: Valid<'a> },
    /// A field of a struct, or nothing if it's only about whether it's there.
    Struct { field: Option<Child<'a>>, valid: Valid<'a> },
    Masked { values: Child<'a>, valid: Valid<'a> },
    Chunked { starts: Vec<usize>, chunks: Vec<Array<'a>> },
}

/// Opens the children of an encoding.
struct Opening<'n, 'a, 'r> {
    node: &'n Node<'a>,
    len: usize,
    path: &'n [Step],
    room: &'r Room<'a>,
}

impl<'a> Opening<'_, 'a, '_> {
    fn child(&self, number: usize, ty: &DType, len: usize) -> Child<'a> {
        Box::new(Array::open(self.node.child(number), ty, len, self.path, self.room))
    }

    /// One with something else than the values, such as codes.
    fn numbers(&self, number: usize, ty: Number, len: usize) -> Child<'a> {
        require(!ty.is_float(), "an encoding in it has floats where there should be whole numbers");
        Box::new(Array::open(self.node.child(number), &ty.ty(), len, &[], self.room))
    }

    /// All numbers of a child, which are places or lengths.
    fn all(&self, number: usize, ty: Number, len: usize) -> Vec<usize> {
        self.numbers(number, ty, len).all_sizes(self.room)
    }

    /// The same if they never get smaller.
    fn ascending(&self, number: usize, ty: Number, len: usize) -> Vec<usize> {
        let all = self.all(number, ty, len);
        require(all.is_sorted(), "places in it aren't in order");
        all
    }

    /// The same for later.
    fn ascending_later(&self, number: usize, ty: Number, len: usize, least_end: usize) -> Ascending<'a> {
        Ascending::new(self.numbers(number, ty, len), least_end, self.room.another())
    }

    /// Whether there are nulls says a child after all others, if there is one.
    fn valid(&self, number: usize) -> Valid<'a> {
        require(self.node.children.len() <= number + 1, "an encoding in it has too many parts");
        (self.node.children.len() > number).then(|| Box::new(Array::open(self.node.child(number), &DType::new(Kind::Boolean), self.len, &[], self.room)))
    }

    /// Children from this number on: positions, values, and maybe where the positions of each block start, which nobody needs here. Returns the number of the next child as well.
    fn patches(&self, message: Option<Message>, from: usize, ty: &DType) -> (Option<Patches<'a>>, usize) {
        let Some(message) = message else { return (None, from) };
        let count = message.size(1);
        let positions = self.ascending_later(from, message.number_type(3), count, 0);
        let patches = Patches { positions, offset: message.size(2), values: self.child(from + 1, ty, count) };
        (Some(patches), from + 2 + message.optional(5).is_some() as usize)
    }
}

impl<'a> Array<'a> {
    #[cfg(test)]
    pub fn new(len: usize, ty: DType, encoding: Encoding<'a>) -> Self {
        Array { len, ty, path: vec![], encoding }
    }

    /// `path` is the part of its type that somebody wants.
    pub fn open(node: &Node<'a>, ty: &DType, len: usize, path: &[Step], room: &Room<'a>) -> Self {
        let message = |of: &Node<'a>| Message::parse(of.metadata);
        let (on, stored) = (Opening { node, len, path, room }, ty.stored());
        let exact = |bytes: &'a [u8], size: usize| {
            require(Some(bytes.len()) == len.checked_mul(size), "a buffer in it has another length than its values");
            bytes
        };
        let encoding = match node.encoding {
            "vortex.null" => Encoding::Nulls,
            "vortex.primitive" => Encoding::Plain { number: ty.number(), bytes: exact(node.buffer(0), ty.number().bytes()), valid: on.valid(0) },
            "vortex.bool" => {
                let (bytes, offset) = (node.buffer(0), message(node).size(1));
                require(stored.kind == Kind::Boolean && offset < 8 && (len + offset).div_ceil(8) <= bytes.len(), "a buffer in it is too short for its booleans");
                Encoding::Bits { bytes, offset, valid: on.valid(0) }
            }
            "vortex.bytebool" => {
                require(stored.kind == Kind::Boolean, "it has booleans where there should be something else");
                Encoding::Bytes { bytes: exact(node.buffer(0), 1), valid: on.valid(0) }
            }
            "vortex.decimal" => {
                require(matches!(stored.kind, Kind::Decimal { .. }), "it has decimals where there should be something else");
                let size = message(node).number(1);
                require(size <= 5, "it has decimals of an unknown size");
                Encoding::Decimals { size: 1 << size, bytes: exact(node.buffer(0), 1 << size), valid: on.valid(0) }
            }
            "vortex.constant" => Encoding::Constant(Values::single(&Scalar::parse(node.buffer(0), ty), ty, path)),
            "vortex.sequence" => {
                require(!ty.number().is_float(), "it has a sequence of floats");
                let message = message(node);
                // The step has a sign, also if the numbers don't.
                let of = |number: u64| match Scalar::parse(message.bytes(number).unwrap_or_default(), &DType::new(Kind::Number(Number::I64))) {
                    Scalar::Number(number) => number,
                    _ => broken("a sequence in it has no start or no step"),
                };
                let first = Message::parse(message.bytes(1).unwrap_or_default()).optional(4).map_or_else(|| of(1), |first| first as i128);
                let step = Message::parse(message.bytes(2).unwrap_or_default()).optional(4).map_or_else(|| of(2), |step| step as i128);
                Encoding::Sequence { first, step }
            }
            "fastlanes.bitpacked" => {
                let message = message(node);
                let packed = Packed::new(node.buffer(0), ty.number(), message.size(1), message.size(2), len);
                let (patches, next) = on.patches(message.message(3), 0, ty);
                Encoding::Packed { packed, patches, valid: on.valid(next) }
            }
            "fastlanes.for" => {
                let Scalar::Number(number) = Scalar::parse(node.metadata, ty) else { broken("an encoding in it adds nothing to its numbers") };
                require(!ty.number().is_float(), "it adds a number to floats");
                Encoding::Added { number, to: on.child(0, ty, len) }
            }
            "vortex.zigzag" => {
                let unsigned = match ty.number() {
                    Number::I8 => Number::U8,
                    Number::I16 => Number::U16,
                    Number::I32 => Number::U32,
                    Number::I64 => Number::U64,
                    _ => broken("it has numbers without a sign where there should be some with one"),
                };
                Encoding::ZigZag(on.numbers(0, unsigned, len))
            }
            "vortex.ext" => {
                let Kind::Extension(of) = &ty.kind else { broken("it has values of another type than their column") };
                Encoding::Same(on.child(0, &of.storage, len))
            }
            "vortex.decimal_byte_parts" => {
                let message = message(node);
                require(matches!(stored.kind, Kind::Decimal { .. }), "it has decimals where there should be something else");
                require(message.number(2) == 0, "it has decimals in several parts, which can't be read yet");
                Encoding::Same(on.numbers(0, message.number_type(1), len))
            }
            "vortex.alp" => {
                let (message, number) = (message(node), ty.number());
                let whole = match number {
                    Number::F32 => Number::I32,
                    Number::F64 => Number::I64,
                    _ => broken("it has floats where there should be something else"),
                };
                let by = [message.size(2), message.size(1)];
                let [Some(up), Some(down)] = [POWERS.get(by[0]), NEGATIVE_POWERS.get(by[1])] else { broken("it has floats with too many digits") };
                let most = if number == Number::F32 { 10 } else { 23 };
                require(by.iter().all(|by| *by <= most), "it has floats with too many digits");
                let (patches, _) = on.patches(message.message(3), 1, ty);
                Encoding::Scaled { by: [*up, *down], numbers: on.numbers(0, whole, len), patches }
            }
            "vortex.alprd" => {
                let message = message(node);
                let rest = match ty.number() {
                    Number::F32 => Number::U32,
                    Number::F64 => Number::U64,
                    _ => broken("it has floats where there should be something else"),
                };
                let (codes, rest_bits) = (message.number_type(4), message.size(1));
                require(rest_bits < rest.bits(), "it has floats with too many bits");
                let mut first: Vec<i128> = message.numbers(3).into_iter().map(|first| Number::U16.checked(first as i128)).collect();
                require(message.size(2) <= first.len(), "a dictionary in it is shorter than the file says");
                first.truncate(message.size(2));
                let (patches, _) = on.patches(message.message(5), 2, &codes.ty());
                Encoding::Halves { first, codes: on.numbers(0, codes, len), rest: on.numbers(1, rest, len), rest_bits, patches }
            }
            "vortex.datetimeparts" => {
                let Kind::Extension(of) = &ty.kind else { broken("it has moments where there should be something else") };
                let Meaning::Timestamp { unit, .. } = of.meaning else { broken("it has moments where there should be something else") };
                let message = message(node);
                let parts = [0, 1, 2].map(|part| *on.numbers(part, message.number_type(part as u64 + 1), len));
                Encoding::Moments { in_a_second: unit.in_a_second(), parts: Box::new(parts) }
            }
            "vortex.dict" => {
                let message = message(node);
                Encoding::Dictionary { codes: on.numbers(0, message.number_type(2), len), values: on.child(1, ty, message.size(1)) }
            }
            "vortex.runend" => {
                let message = message(node);
                let (count, offset) = (message.size(2), message.size(3));
                let least_end = if len == 0 { 0 } else { len.checked_add(offset).unwrap_or_else(|| broken("a size in it is far too large")) };
                let ends = on.ascending_later(0, message.number_type(1), count, least_end);
                Encoding::Runs { ends, offset, values: on.child(1, ty, count) }
            }
            "fastlanes.rle" => {
                let message = message(node);
                let (offset, count, blocks) = (message.size(6), message.size(2), message.size(4));
                require(offset < 1024 && len + offset <= count && count.div_ceil(1024) <= blocks, "the runs in it end before the last row");
                let starts = on.ascending(2, message.number_type(5), blocks);
                Encoding::BlockRuns { starts, offset, indices: on.numbers(1, message.number_type(3), count), values: on.child(0, ty, message.size(1)) }
            }
            "vortex.sparse" => {
                let (Some(patches), _) = on.patches(message(node).message(1), 0, ty) else { broken("a part of an encoding is missing") };
                Encoding::Sparse { fill: Values::single(&Scalar::parse(node.buffer(0), ty), ty, path), patches }
            }
            "vortex.varbin" => {
                let starts = on.ascending(0, message(node).number_type(1), len + 1);
                Encoding::Texts { texts: Plain::new(starts, node.buffer(0)), valid: on.valid(1) }
            }
            "vortex.varbinview" => {
                let Some((views, buffers)) = node.buffers.split_last() else { broken("a buffer of an encoding is missing") };
                Encoding::Views { views: Views { views: exact(views, 16), buffers: buffers.to_vec() }, valid: on.valid(0) }
            }
            "vortex.fsst" => {
                let message = message(node);
                let (symbols, symbol_lengths) = (node.buffer(0), node.buffer(1));
                if let Some(bytes) = node.buffers.get(2) {
                    let starts = on.ascending(1, message.number_type(2), len + 1);
                    Encoding::Codes { codes: Codes::new(symbols, symbol_lengths, Plain::new(starts, bytes)), lengths: on.numbers(0, message.number_type(1), len), valid: on.valid(2) }
                } else {
                    // Older files have the codes in an array of their own, which has the nulls.
                    let of = node.child(0);
                    require(of.encoding == "vortex.varbin", "the codes of its texts have an encoding that can't be read yet");
                    let inner = Opening { node: of, ..on };
                    let starts = inner.ascending(0, Message::parse(of.metadata).number_type(1), len + 1);
                    Encoding::Codes { codes: Codes::new(symbols, symbol_lengths, Plain::new(starts, of.buffer(0))), lengths: on.numbers(1, message.number_type(1), len), valid: inner.valid(1) }
                }
            }
            "vortex.onpair" => {
                let message = message(node);
                let (tokens, count) = (message.size(3), message.size(4));
                require(tokens <= 1 << 16, "a dictionary in it is too large");
                let tokens = Plain::new(on.ascending(0, message.number_type(5), tokens + 1), node.buffer(0));
                let starts = on.ascending(2, message.number_type(7), len + 1);
                Encoding::Pairs { pairs: Pairs::new(tokens, starts, on.numbers(1, message.number_type(6), count)), lengths: on.numbers(3, message.number_type(1), len), valid: on.valid(4) }
            }
            "vortex.list" => {
                let (message, (of, _)) = (message(node), list(stored, path));
                let (starts, count) = (on.ascending(1, message.number_type(2), len + 1), message.size(1));
                require(starts[len] <= count, "the lists in it have more values than there are");
                Encoding::Lists { starts, elements: on.child(0, of, count), valid: on.valid(2) }
            }
            "vortex.listview" => {
                let (message, (of, _)) = (message(node), list(stored, path));
                Encoding::ListViews { starts: on.numbers(1, message.number_type(2), len), lengths: on.numbers(2, message.number_type(3), len), elements: on.child(0, of, message.size(1)), valid: on.valid(3) }
            }
            "vortex.fixed_size_list" => {
                let Kind::FixedList(of, size) = &stored.kind else { broken("it has lists where there should be something else") };
                let count = len.checked_mul(*size).unwrap_or_else(|| broken("a size in it is far too large"));
                Encoding::FixedLists { len: *size, elements: on.child(0, of, count), valid: on.valid(1) }
            }
            "vortex.map" => {
                let Kind::Map(entry) = &stored.kind else { broken("it has a map where there should be something else") };
                Encoding::Same(on.child(0, &DType::new(Kind::List(entry.clone())), len))
            }
            "vortex.struct" => {
                let Kind::Struct(fields) = &stored.kind else { broken("it has a struct where there should be something else") };
                // Here, nulls come first.
                let skipped = node.children.len().checked_sub(fields.len()).filter(|skipped| *skipped < 2).unwrap_or_else(|| broken("a struct in it has more fields than its type, or fewer"));
                let valid = (skipped == 1).then(|| Box::new(Array::open(node.child(0), &DType::new(Kind::Boolean), len, &[], room)));
                let field = match path {
                    [Step::Field(number), path @ ..] => Some(Box::new(Array::open(node.child(skipped + number), &fields[*number].1, len, path, room))),
                    _ => None,
                };
                Encoding::Struct { field, valid }
            }
            "vortex.masked" => Encoding::Masked { values: on.child(0, ty, len), valid: on.valid(1) },
            "vortex.chunked" => {
                let count = node.children.len();
                let starts = on.ascending(0, Number::U64, count);
                require(starts[0] == 0 && starts[count - 1] == len, "the pieces of an array in it don't have as many values as the array");
                let chunks = starts.windows(2).enumerate().map(|(i, ends)| *on.child(i + 1, ty, ends[1] - ends[0])).collect();
                Encoding::Chunked { starts, chunks }
            }
            other => unsupported(other),
        };
        Array { len, ty: ty.clone(), path: path.to_vec(), encoding }
    }

    /// All values that an array has, each of them only once or a few times, without looking at its rows. `None` if that's not how it's stored.
    pub fn different(node: &Node<'a>, ty: &DType, path: &[Step], room: &Room<'a>) -> Option<Self> {
        let message = || Message::parse(node.metadata);
        let open = |node: &Node<'a>, len: usize| Some(Array::open(node, ty, len, path, room));
        match node.encoding {
            "vortex.constant" => open(node, 1),
            "vortex.dict" => open(node.child(1), message().size(1)),
            "vortex.runend" => open(node.child(1), message().size(2)),
            "vortex.masked" => Array::different(node.child(0), ty, path, room),
            _ => None,
        }
    }

    /// The values of some rows, in any order.
    pub fn decode(&self, rows: &[usize], room: &Room<'a>) -> Values<'a> {
        require(rows.iter().all(|row| *row < self.len), "it refers to something that isn't there");
        let numbers = |of: &dyn Fn(usize) -> i128| Values::numbers(rows.iter().map(|row| of(*row)).collect());
        let nulls = |values: Values<'a>, valid: &Valid<'a>| values.and_valid(valid.as_ref().map(|valid| valid.decode(rows, room).as_numbers().iter().map(|valid| *valid != 0).collect()));
        let number = || self.ty.number();
        match &self.encoding {
            Encoding::Nulls => Values::nulls(rows.len(), &self.ty, &self.path),
            Encoding::Plain { number, bytes, valid } => nulls(numbers(&|row| number.wrapped(little(bytes, row, number.bytes()) as i128)), valid),
            Encoding::Bits { bytes, offset, valid } => nulls(numbers(&|row| (bytes[(row + offset) / 8] >> ((row + offset) % 8) & 1) as i128), valid),
            Encoding::Bytes { bytes, valid } => nulls(numbers(&|row| (bytes[row] != 0) as i128), valid),
            Encoding::Decimals { size, bytes, valid } => {
                let valid = nulls(Values::numbers(vec![0; rows.len()]), valid);
                // What's in place of nulls can have too many digits.
                let numbers = rows.iter().enumerate().map(|(i, row)| if valid.is_valid(i) { decimal(&bytes[row * size..][..*size]) } else { 0 }).collect();
                Values { content: Content::Numbers(numbers), valid: valid.valid }
            }
            Encoding::Constant(value) => value.pick(&vec![Some(0); rows.len()]),
            Encoding::Sequence { first, step } => numbers(&|row| number().checked(first + step * row as i128)),
            Encoding::Packed { packed, patches, valid } => patched(nulls(numbers(&|row| number().wrapped(packed.value(row) as i128)), valid), patches, rows, room),
            Encoding::Added { number: added, to } => to.decode(rows, room).with_numbers(|value| number().wrapped(value + added)),
            Encoding::ZigZag(of) => of.decode(rows, room).with_numbers(|value| value >> 1 ^ -(value & 1)),
            Encoding::Same(of) => of.decode(rows, room),
            Encoding::Scaled { by: [up, down], numbers, patches } => {
                let is_short = number() == Number::F32;
                let values = numbers.decode(rows, room).with_numbers(|value| if is_short { (value as f32 * *up as f32 * *down as f32).to_bits() as i128 } else { (value as f64 * up * down).to_bits() as i128 });
                patched(values, patches, rows, room)
            }
            Encoding::Halves { first, codes, rest, rest_bits, patches } => {
                let codes = codes.decode(rows, room);
                // Whatever has other first bits has them among the patches, and any code.
                let high = Values { content: Content::Numbers(codes.as_numbers().iter().map(|code| first.get(*code as usize).copied().unwrap_or(-1)).collect()), valid: codes.valid.clone() };
                let (high, rest) = (patched(high, patches, rows, room), rest.decode(rows, room));
                let both = |(i, (high, rest)): (usize, (&i128, &i128))| {
                    require(*high >= 0 || !codes.is_valid(i), "a code in it isn't in its dictionary");
                    number().wrapped(high << rest_bits | rest)
                };
                Values { content: Content::Numbers(high.as_numbers().iter().zip(rest.as_numbers()).enumerate().map(both).collect()), valid: codes.valid }
            }
            Encoding::Moments { in_a_second, parts } => {
                let [days, seconds, rest] = [0, 1, 2].map(|part| parts[part].decode(rows, room));
                let (seconds, rest) = (seconds.as_numbers(), rest.as_numbers());
                let moments = days.as_numbers().iter().enumerate().map(|(i, day)| if days.is_valid(i) { Number::I64.checked((day * 86_400 + seconds[i]) * in_a_second + rest[i]) } else { 0 }).collect();
                Values { content: Content::Numbers(moments), valid: days.valid }
            }
            Encoding::Dictionary { codes, values } => values.decode_some(&codes.decode(rows, room).as_places(), room),
            Encoding::Runs { ends, offset, values } => values.decode_some(&rows.iter().map(|row| Some(ends.all().partition_point(|end| *end <= row + offset))).collect::<Vec<_>>(), room),
            Encoding::BlockRuns { starts, offset, indices, values } => {
                let rows: Vec<usize> = rows.iter().map(|row| row + offset).collect();
                let indices = indices.decode(&rows, room);
                let of = |(i, index): (usize, &i128)| {
                    indices.is_valid(i).then(|| {
                        let block = rows[i] / 1024;
                        let end = starts.get(block + 1).map_or(values.len, |end| end - starts[0]);
                        let place = starts[block] - starts[0] + usize::try_from(*index).unwrap_or(usize::MAX / 2);
                        require(place < end, "a code in it isn't in its dictionary");
                        place
                    })
                };
                values.decode_some(&indices.as_numbers().iter().enumerate().map(of).collect::<Vec<_>>(), room)
            }
            Encoding::Sparse { fill, patches } => patched(fill.pick(&vec![Some(0); rows.len()]), &Some(patches), rows, room),
            Encoding::Texts { texts, valid } => nulls(texts.decode(rows), valid),
            Encoding::Views { views, valid } => {
                let valid = nulls(Values::numbers(vec![0; rows.len()]), valid);
                Values { content: views.decode(rows, |i| valid.is_valid(i)), valid: valid.valid }
            }
            Encoding::Codes { codes, lengths, valid } => {
                let valid = nulls(lengths.decode(rows, room), valid);
                Values { content: codes.decode(rows, &valid, room), valid: valid.valid }
            }
            Encoding::Pairs { pairs, lengths, valid } => {
                let valid = nulls(lengths.decode(rows, room), valid);
                Values { content: pairs.decode(rows, &valid, room), valid: valid.valid }
            }
            Encoding::Lists { starts, elements, valid } => nulls(self.lists(rows.iter().map(|row| starts[*row]..starts[row + 1]), elements, room), valid),
            Encoding::ListViews { starts, lengths, elements, valid } => {
                let valid = nulls(Values::numbers(vec![0; rows.len()]), valid);
                let [starts, lengths] = [starts, lengths].map(|of| of.decode(rows, room));
                let list = |i: usize| {
                    if !valid.is_valid(i) {
                        return 0..0;
                    }
                    let [start, len] = [&starts, &lengths].map(|of| usize::try_from(of.as_numbers()[i]).unwrap_or_else(|_| broken("a size in it is negative")));
                    start..start.checked_add(len).filter(|end| *end <= elements.len).unwrap_or_else(|| broken("the lists in it have more values than there are"))
                };
                self.lists((0..rows.len()).map(list), elements, room).and_valid(valid.valid)
            }
            Encoding::FixedLists { len, elements, valid } => nulls(self.lists(rows.iter().map(|row| row * len..(row + 1) * len), elements, room), valid),
            Encoding::Struct { field, valid } => nulls(field.as_ref().map_or_else(|| Values::numbers(vec![1; rows.len()]), |field| field.decode(rows, room)), valid),
            Encoding::Masked { values, valid } => nulls(values.decode(rows, room), valid),
            Encoding::Chunked { starts, chunks } => pieces(rows, starts, &self.ty, &self.path, |number, rows| chunks[number].decode(rows, room)),
        }
    }

    fn decode_some(&self, places: &[Option<usize>], room: &Room<'a>) -> Values<'a> {
        some_of(places, |rows| self.decode(rows, room))
    }

    /// Lists with values that are at these places among all of them.
    fn lists(&self, lists: impl Iterator<Item = std::ops::Range<usize>> + Clone, elements: &Array<'a>, room: &Room<'a>) -> Values<'a> {
        let count = lists.clone().fold(0usize, |count, list| count.saturating_add(list.len()));
        let own = room.another();
        own.take(count, ELEMENT);
        let (mut places, mut ranges) = (Vec::with_capacity(count), vec![]);
        for list in lists {
            ranges.push(places.len()..places.len() + list.len());
            places.extend(list);
        }
        Values { content: Content::Lists(ranges, Arc::new(Elements { values: elements.decode(&places, room), room: Some(own) })), valid: None }
    }

    /// All of its values as sizes or places, none of which can be null or negative.
    fn all_sizes(&self, room: &Room<'a>) -> Vec<usize> {
        room.take(self.len, size_of::<usize>());
        let mut all = Vec::with_capacity(self.len);
        for start in (0..self.len).step_by(STEP) {
            let rows: Vec<usize> = (start..self.len.min(start + STEP)).collect();
            let values = self.decode(&rows, room);
            require(values.valid.is_none(), "a size in it is missing");
            all.extend(values.as_numbers().iter().map(|size| usize::try_from(*size).unwrap_or_else(|_| broken("a size in it is negative"))));
        }
        all
    }
}

/// The values at these places, some of which can be the same, or null. Each one is only decoded once.
pub fn some_of<'a>(places: &[Option<usize>], decode: impl FnOnce(&[usize]) -> Values<'a>) -> Values<'a> {
    let mut different: Vec<usize> = places.iter().flatten().copied().collect();
    different.sort_unstable();
    different.dedup();
    let of = |place: &Option<usize>| place.map(|place| different.partition_point(|other| *other < place));
    decode(&different).pick(&places.iter().map(of).collect::<Vec<_>>())
}

/// How many values are decoded at once if all are needed.
const STEP: usize = 4096;

/// Replaces the values that have another one.
fn patched<'a>(values: Values<'a>, patches: &Option<impl std::borrow::Borrow<Patches<'a>>>, rows: &[usize], room: &Room<'a>) -> Values<'a> {
    let Some(patches) = patches else { return values };
    let patches: &Patches<'a> = patches.borrow();
    let count = values.len();
    let (mut places, mut wanted): (Vec<Option<usize>>, _) = ((0..count).map(Some).collect(), vec![]);
    for (i, row) in rows.iter().enumerate() {
        if let Some(patch) = patches.find(*row) {
            places[i] = Some(count + wanted.len());
            wanted.push(patch);
        }
    }
    if wanted.is_empty() {
        return values;
    }
    let (ty, path) = (&patches.values.ty, &patches.values.path);
    let others = patches.values.decode(&wanted, room);
    Values::all(vec![values, others], ty, path).pick(&places)
}

/// The values of rows that are in several pieces, given where each of these starts, and where the last one ends.
pub fn pieces<'a>(rows: &[usize], starts: &[usize], ty: &DType, path: &[Step], mut decode: impl FnMut(usize, &[usize]) -> Values<'a>) -> Values<'a> {
    // Which piece each row is in. Empty ones have none.
    let piece = |row: usize| starts.partition_point(|start| *start <= row) - 1;
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|i| rows[*i]);
    let mut parts = vec![];
    for group in order.chunk_by(|a, b| piece(rows[*a]) == piece(rows[*b])) {
        let number = piece(rows[group[0]]);
        parts.push(decode(number, &group.iter().map(|i| rows[*i] - starts[number]).collect::<Vec<_>>()));
    }
    let mut places = vec![None; rows.len()];
    order.iter().enumerate().for_each(|(place, i)| places[*i] = Some(place));
    Values::all(parts, ty, path).pick(&places)
}

/// The type of the values of a list, and the path to the wanted part of them.
fn list<'t>(ty: &'t DType, path: &'t [Step]) -> (&'t DType, &'t [Step]) {
    if let (Kind::List(_) | Kind::FixedList(..), Shape::List(of, path)) = (&ty.kind, ty.shape(path)) { (of, path) } else { broken("it has lists where there should be something else") }
}

/// A number of a few bytes, the least significant one first.
fn little(bytes: &[u8], number: usize, size: usize) -> u64 {
    let mut all = [0; 8];
    all[..size].copy_from_slice(&bytes[number * size..][..size]);
    u64::from_le_bytes(all)
}

/// Stops because of an encoding that can't be read.
pub fn unsupported(name: &str) -> ! {
    let help = match name {
        "vortex.pco" | "vortex.zstd" | "vortex.zstd_buffers" => "Files that were written without the \"compact\" option don't have it",
        "vortex.variant" | "vortex.parquet.variant" => "It's for values of any type",
        _ => "It isn't one of those that every version of Vortex can read. A file that was written without `preview`, `unstable` or other additions doesn't have it",
    };
    fail(Error::Unreadable(format!("it's stored as `{name:.60}`, which can't be read yet. {help}")))
}

/// These are exactly the numbers that the official library multiplies with. 1 divided by a power would sometimes be another float.
const POWERS: [f64; 24] = [1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22, 1e23];
const NEGATIVE_POWERS: [f64; 24] = [1e0, 1e-1, 1e-2, 1e-3, 1e-4, 1e-5, 1e-6, 1e-7, 1e-8, 1e-9, 1e-10, 1e-11, 1e-12, 1e-13, 1e-14, 1e-15, 1e-16, 1e-17, 1e-18, 1e-19, 1e-20, 1e-21, 1e-22, 1e-23];
