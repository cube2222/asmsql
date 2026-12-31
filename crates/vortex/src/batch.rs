//! Turns decoded values into [batches](extension::ColumnBatch), the way that generated code reads them.

use crate::{
    kernels::Stored as AsNumber,
    numbers::Space,
    scan::Batches,
    types::{DType, Kind, Meaning, Number, Shape, Step, Unit},
    values::{Content, Decoded, Elements, Room, Values},
};
use extension::{BATCH, Bytes, ColumnBatch, ColumnType, ROWS_PER_STEP, Result, TEXT_SLACK, Type, broken, require};
use std::{cell::RefCell, collections::HashMap, ops::Range, ptr::null, sync::Arc};

/// Some rows that follow each other, of which any column can be read. What was read is valid as long as this exists.
pub struct Batch<'b, 'a> {
    from: &'b Batches<'a>,
    rows: Range<usize>,
}

/// What batches need, so that nothing is allocated for each of them.
#[derive(Default)]
pub struct Spaces<'a> {
    /// The columns of the current batch.
    stored: RefCell<Vec<Stored<'a>>>,
    /// Room that no column needs at the moment.
    int32: RefCell<Vec<Space<i32>>>,
    int64: RefCell<Vec<Space<i64>>>,
    words: RefCell<Vec<Vec<u64>>>,
}

impl Drop for Batch<'_, '_> {
    fn drop(&mut self) {
        let spaces = &self.from.spaces;
        for Stored { values, valid, .. } in spaces.stored.borrow_mut().drain(..) {
            match values {
                Numbers::Int32(space) => spaces.int32.borrow_mut().push(space),
                Numbers::Int64(space) => spaces.int64.borrow_mut().push(space),
                Numbers::Text(_) => {}
            }
            spaces.words.borrow_mut().extend(valid);
        }
    }
}

/// Values the way generated code wants them, with everything that they refer to.
struct Stored<'a> {
    values: Numbers,
    /// A bit for each value, in whole words.
    valid: Option<Vec<u64>>,
    /// What the texts were decoded to, or the bytes of the lists. Others are in the file.
    _bytes: Vec<Arc<Decoded<'a>>>,
}

enum Numbers {
    Int32(Space<i32>),
    Int64(Space<i64>),
    Text(Vec<Bytes>),
}

impl<'b, 'a> Batch<'b, 'a> {
    pub(crate) fn new(from: &'b Batches<'a>, rows: Range<usize>) -> Self {
        Batch { from, rows }
    }

    /// Which rows of the file these are.
    pub fn rows(&self) -> Range<usize> {
        self.rows.clone()
    }

    /// A column in all of these rows, by its place among those that were asked for.
    pub fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        if let Some(batch) = self.numbers(column, None)? {
            return Ok(batch);
        }
        let rows: Vec<usize> = self.rows.clone().collect();
        self.read(column, &rows)
    }

    /// Only in some of them, counted from the first one.
    pub fn some(&mut self, column: usize, rows: &[u32]) -> Result<ColumnBatch> {
        assert!(rows.iter().all(|row| (*row as usize) < self.rows.len()), "a batch only has its own rows");
        if let Some(batch) = self.numbers(column, Some(rows))? {
            return Ok(batch);
        }
        let rows: Vec<usize> = rows.iter().map(|row| self.rows.start + *row as usize).collect();
        self.read(column, &rows)
    }

    /// Numbers that have a fast way.
    fn numbers(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        let stored = match self.from.stored(column) {
            ColumnType::Int32 => self.numbers_in(column, rows, &self.from.spaces.int32)?.map(|(space, valid)| (Numbers::Int32(space), valid)),
            ColumnType::Int64 => self.numbers_in(column, rows, &self.from.spaces.int64)?.map(|(space, valid)| (Numbers::Int64(space), valid)),
            ColumnType::Text => None,
        };
        Ok(stored.map(|(values, valid)| self.keep(Stored { values, valid, _bytes: vec![] })))
    }

    fn keep(&self, stored: Stored<'a>) -> ColumnBatch {
        let batch = stored.batch();
        self.from.spaces.stored.borrow_mut().push(stored);
        batch
    }

    fn numbers_in<T: AsNumber>(&self, column: usize, rows: Option<&[u32]>, spaces: &RefCell<Vec<Space<T>>>) -> Result<Option<(Space<T>, Option<Vec<u64>>)>> {
        let mut space = spaces.borrow_mut().pop().unwrap_or_default();
        let mut valid = None;
        // Up to about a 20th of the rows, unpacking each of them on its own is faster than all of them together.
        let few = rows.filter(|rows| rows.len() * 20 <= self.rows.len());
        let mut only_these = false;
        let is_fast = self.from.pieces(column, self.rows.clone(), |piece, rows, at| {
            let (column, segment) = (&piece.column, self.from.segment(piece.segment));
            only_these = few.is_some_and(|few| rows.len() == self.rows.len() && column.write_some(segment, rows.start, few, &mut space));
            if !only_these {
                column.write(segment, rows.clone(), &mut space, at);
            }
            if valid.is_some() || !column.valid.is_all() {
                let words = valid.get_or_insert_with(|| {
                    let mut words = self.from.spaces.words.borrow_mut().pop().unwrap_or_default();
                    words.clear();
                    words.resize(BATCH / 64 + 1, u64::MAX);
                    words
                });
                column.valid.write(segment, rows, words, at);
            }
        })?;
        if let (true, Some(rows)) = (is_fast, rows) {
            if !only_these {
                let mut only = spaces.borrow_mut().pop().unwrap_or_default();
                only.numbers_mut().iter_mut().zip(rows).for_each(|(number, row)| *number = space.numbers()[*row as usize]);
                spaces.borrow_mut().push(std::mem::replace(&mut space, only));
            }
            valid = valid.map(|valid| rows.chunks(64).map(|rows| rows.iter().rev().fold(0, |bits, row| bits << 1 | valid[*row as usize / 64] >> (row % 64) & 1)).collect());
        }
        Ok(is_fast.then_some((space, valid)))
    }

    fn read(&mut self, column: usize, rows: &[usize]) -> Result<ColumnBatch> {
        let memory = self.from.memory();
        let stored = self.from.decode(column, rows, |values, ty, path, as_type| Stored::new(values, ty, path, as_type, &Room::new(memory)))?;
        Ok(self.keep(stored))
    }
}

impl<'a> Stored<'a> {
    fn new(values: Values<'a>, ty: &DType, path: &[Step], as_type: Type, room: &Room<'a>) -> Self {
        let count = values.len();
        let valid = values.valid.clone().map(|valid| valid.chunks(64).map(|valid| valid.iter().rev().fold(0, |bits, valid| bits << 1 | *valid as u64)).collect());
        let places: Vec<Option<usize>> = (0..count).map(|i| values.is_valid(i).then_some(i)).collect();
        // Generated code can go a bit further than the last row.
        let padded = count.next_multiple_of(ROWS_PER_STEP);
        let mut bytes = vec![];
        let values = match as_type.stored() {
            ColumnType::Text => {
                let mut texts = to_texts(values, ty, path, as_type, room, &mut bytes);
                texts.resize(padded, Bytes::default());
                Numbers::Text(texts)
            }
            stored => {
                let is_there = matches!(ty.shape(path), Shape::There);
                let ty = if let Shape::Single(ty) = ty.shape(path) { ty } else { ty };
                let numbers = values.as_numbers();
                let numbers = places.iter().map(|place| place.map_or(0, |place| if is_there { 1 } else { in_batch(numbers[place], ty, as_type) }));
                if stored == ColumnType::Int32 { Numbers::Int32(in_space(numbers)) } else { Numbers::Int64(in_space(numbers)) }
            }
        };
        Stored { values, valid, _bytes: bytes }
    }

    fn batch(&self) -> ColumnBatch {
        let values = match &self.values {
            Numbers::Int32(space) => space.numbers().as_ptr().cast(),
            Numbers::Int64(space) => space.numbers().as_ptr().cast(),
            Numbers::Text(texts) => texts.as_ptr().cast(),
        };
        ColumnBatch { values, valid: self.valid.as_ref().map_or(null(), |valid| valid.as_ptr().cast()) }
    }
}

fn in_space<T: AsNumber>(numbers: impl Iterator<Item = i64>) -> Space<T> {
    let mut space = Space::default();
    space.numbers_mut().iter_mut().zip(numbers).for_each(|(to, number)| *to = T::from_i64(number));
    space
}

/// What a number of the file means, in our unit. `None` if it's too far away.
pub fn number(value: i128, ty: &DType, as_type: Type) -> Option<i128> {
    let unit = |unit: Unit| match unit {
        // These have types of their own.
        Unit::Nanoseconds | Unit::Microseconds => value,
        Unit::Milliseconds => value * 1000,
        Unit::Seconds => value * 1_000_000,
        Unit::Days => broken("a time in it has days as its unit"),
    };
    let value = match &ty.kind {
        Kind::Number(Number::F16) => half(value as u16).to_bits() as i32 as i128,
        Kind::Number(Number::F32) => value as i32 as i128,
        Kind::Number(Number::F64) => value as i64 as i128,
        Kind::Number(Number::U64) => value + i64::MIN as i128,
        Kind::Extension(of) => match of.meaning {
            Meaning::Date(Unit::Milliseconds) => value.div_euclid(86_400_000),
            Meaning::Date(_) => value,
            Meaning::Time(of) | Meaning::Timestamp { unit: of, .. } => unit(of),
            Meaning::Uuid | Meaning::Unknown => return None,
        },
        _ => value,
    };
    let stored = if as_type.can_be_large() { return Some(value) } else { as_type.stored() };
    (stored.min() as i128..=stored.max() as i128).contains(&value).then_some(value)
}

/// The same for a batch, where everything else relies on the limits of its type.
pub fn in_batch(value: i128, ty: &DType, as_type: Type) -> i64 {
    fitting(value, ty, as_type).unwrap_or_else(|| broken(OUTSIDE))
}

pub const OUTSIDE: &str = "a value in it is outside of what its type allows";

/// `None` if a value of the file is outside of what our type allows.
pub fn fitting(value: i128, ty: &DType, as_type: Type) -> Option<i64> {
    let value = number(value, ty, as_type).and_then(|value| i64::try_from(value).ok())?;
    let limits = as_type.limits();
    let is_limited = matches!(as_type, Type::Boolean | Type::Time | Type::TimeNs | Type::Decimal { .. });
    (!is_limited || (limits.min..=limits.max).contains(&value)).then_some(value)
}

/// A float with 16 bits.
fn half(bits: u16) -> f32 {
    let (exponent, fraction) = (bits >> 10 & 31, (bits & 1023) as f32);
    let size = match exponent {
        0 => fraction * 2f32.powi(-24),
        31 => return f32::from_bits((bits as u32 & 0x8000) << 16 | 0x7f80_0000 | (bits as u32 & 1023) << 13),
        _ => (1.0 + fraction / 1024.0) * 2f32.powi(exponent as i32 - 15),
    };
    if bits & 0x8000 != 0 { -size } else { size }
}

/// Texts, and everything that looks like one: lists, UUIDs, and decimals with up to 38 digits.
fn to_texts<'a>(values: Values<'a>, ty: &DType, path: &[Step], as_type: Type, room: &Room<'a>, bytes: &mut Vec<Arc<Decoded<'a>>>) -> Vec<Bytes> {
    let count = values.len();
    let mut all = Decoded::new(room.another());
    let (mut places, mut same) = (vec![0..0; count], HashMap::new());
    match (&values.content, as_type) {
        // An encoding for texts can also be in a column of lists, and then its bytes would be counts and places that nobody has checked.
        (Content::Texts(texts), _) if is_text(&ty.shape(path)) => {
            // They are used where they are. What was decoded has to stay there.
            let result = texts.iter().enumerate().map(|(i, text)| if values.is_valid(i) { Bytes::new(short_enough(text.bytes())) } else { Bytes::default() }).collect();
            bytes.extend(texts.iter().filter_map(|text| text.decoded()));
            bytes.dedup_by(|a, b| Arc::ptr_eq(a, b));
            return result;
        }
        (Content::Numbers(numbers), Type::LargeDecimal { digits, .. }) => {
            for i in (0..count).filter(|i| values.is_valid(*i)) {
                let start = all.bytes.len();
                require(numbers[i].unsigned_abs() < 10u128.pow(digits as u32), "a decimal in it has more digits than its type");
                all.push(&large_decimal(numbers[i]));
                places[i] = start..all.bytes.len();
            }
        }
        (Content::Lists(lists, elements), _) => {
            for (i, list) in lists.iter().enumerate().filter(|(i, _)| values.is_valid(*i)) {
                // Many rows can have the same one.
                places[i] = same.entry(list.clone()).or_insert_with(|| {
                    let start = all.bytes.len();
                    match (ty.shape(path), as_type) {
                        (Shape::Single(_), _) => all.push(&uuid(&elements.values, list.clone())),
                        (Shape::List(of, path), Type::List(of_type)) => write_list(&elements.values, list.clone(), of, path, *of_type, &mut all),
                        _ => broken("it has lists where there should be something else"),
                    }
                    start..all.bytes.len()
                }).clone();
            }
        }
        _ => broken("it has something else where there should be texts"),
    }
    all.push(&[0; TEXT_SLACK]);
    let all = Arc::new(all);
    let result = places.into_iter().map(|place| Bytes::new(short_enough(&all.bytes[place]))).collect();
    bytes.push(all);
    result
}

fn is_text(shape: &Shape) -> bool {
    matches!(shape, Shape::Single(DType { kind: Kind::Text | Kind::Binary, .. }))
}

fn short_enough(text: &[u8]) -> &[u8] {
    require(text.len() <= i32::MAX as usize, "a text or a list in it has more than 2 GB");
    text
}

/// See [`Type::LargeDecimal`].
fn large_decimal(value: i128) -> Vec<u8> {
    const SIGN: i128 = 1 << 95;
    let short = (value + SIGN).to_be_bytes();
    if short[..4] == [0; 4] && !matches!(short[4], 0 | 255) {
        return short[4..].to_vec();
    }
    [&[if value < 0 { 0 } else { u8::MAX }][..], &(value as u128 ^ 1 << 127).to_be_bytes()].concat()
}

/// As text, such as `550e8400-e29b-41d4-a716-446655440000`.
fn uuid(bytes: &Values, place: Range<usize>) -> Vec<u8> {
    require(place.len() == 16 && place.clone().all(|i| bytes.is_valid(i)), "a UUID in it isn't complete");
    let mut text = String::new();
    for (i, byte) in bytes.as_numbers()[place].iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text += &format!("{byte:02x}");
    }
    text.into_bytes()
}

/// Adds the bytes of a list, see [`Type::List`].
fn write_list(values: &Values, place: Range<usize>, ty: &DType, path: &[Step], as_type: Type, to: &mut Decoded) {
    let (start, count) = (to.bytes.len(), place.len());
    let has_nulls = place.clone().any(|i| !values.is_valid(i));
    require(count <= i32::MAX as usize, "a list in it has more than 2 billion values");
    to.push(&(count as u32 | (has_nulls as u32) << 31).to_le_bytes());
    let stored = as_type.stored();
    let shape = ty.shape(path);
    let of = |i: usize| match (&shape, &values.content) {
        _ if !values.is_valid(i) => 0,
        (Shape::There, _) => 1,
        (Shape::Single(ty), Content::Numbers(numbers)) => without_sign(in_batch(numbers[i], ty, as_type), as_type),
        _ => broken("it has something else where there should be numbers"),
    };
    let entries = to.bytes.len();
    for i in place.clone() {
        match stored {
            ColumnType::Int32 => to.push(&(of(i) as i32).to_le_bytes()),
            ColumnType::Int64 => to.push(&of(i).to_le_bytes()),
            // It's known once the bytes are there.
            ColumnType::Text => to.push(&[0; 4]),
        }
    }
    if has_nulls {
        let place: Vec<usize> = place.clone().collect();
        place.chunks(8).for_each(|places| to.push(&[places.iter().rev().fold(0, |bits, i| bits << 1 | values.is_valid(*i) as u8)]));
    }
    if stored == ColumnType::Text {
        for (number, i) in place.enumerate() {
            match (&values.content, &shape) {
                _ if !values.is_valid(i) => {}
                (Content::Texts(texts), shape) if is_text(shape) => to.push(texts[i].bytes()),
                (Content::Lists(lists, elements), Shape::Single(_)) => to.push(&uuid(&elements.values, lists[i].clone())),
                (Content::Lists(lists, elements), Shape::List(of, path)) => {
                    let Type::List(of_type) = as_type else { broken("it has lists where there should be something else") };
                    let Elements { values, .. } = &**elements;
                    write_list(values, lists[i].clone(), of, path, *of_type, to);
                }
                _ => broken("it has something else where there should be texts"),
            }
            let end = to.bytes.len() - start;
            require(end <= i32::MAX as usize, "a text or a list in it has more than 2 GB");
            to.bytes[entries + 4 * number..][..4].copy_from_slice(&(end as u32).to_le_bytes());
        }
    }
}

/// In lists, there's only one zero, and only one `NaN`.
fn without_sign(bits: i64, ty: Type) -> i64 {
    match ty {
        Type::Float32 if f32::from_bits(bits as u32) == 0.0 || f32::from_bits(bits as u32).is_nan() => bits & i32::MAX as i64,
        Type::Float64 if f64::from_bits(bits as u64) == 0.0 || f64::from_bits(bits as u64).is_nan() => bits & i64::MAX,
        _ => bits,
    }
}
