//! Turns decoded values into [batches](extension::ColumnBatch), the way that generated code reads them.

use crate::{
    bits::Bits,
    kernels::Stored as AsNumber,
    list_columns::ListSpace,
    numbers::Space,
    scan::Batches,
    text_columns::{Rows, Sources, TextSpace, are_few, short_enough},
    types::{DType, Kind, Meaning, Number, Shape, Step, Unit},
    values::{Content, Decoded, Elements, Room, Values},
};
use extension::{BATCH, Bytes, ColumnBatch, ColumnType, ListPart, ListQuestion, NumberDictionary, ROWS_PER_STEP, Result, TEXT_SLACK, TextValues, Texts, Type, broken, require};
use ::kernels::generate::lists::count_of;
use std::{cell::RefCell, collections::HashMap, ops::Range, ptr::null, sync::Arc};

/// Some rows that follow each other, of which any column can be read. What was read is valid as long as this exists, and the entries of dictionaries as long as all [batches](Batches).
pub struct Batch<'b, 'a> {
    from: &'b Batches<'a>,
    rows: Range<usize>,
    /// Columns whose [vectors](Self::answer) somebody has asked for already, for which rows, and where they are among what's stored. Several functions can need the same ones.
    vectors: Vec<(usize, Option<Vec<u32>>, usize)>,
}

/// Room for columns that no batch needs at the moment, so that nothing is allocated for each of them. It can be passed on to later [batches](Batches).
#[derive(Default)]
pub struct Spaces {
    int32: RefCell<Vec<Space<i32>>>,
    int64: RefCell<Vec<Space<i64>>>,
    words: RefCell<Vec<Vec<u64>>>,
    texts: RefCell<Vec<TextSpace>>,
    lists: RefCell<Vec<ListSpace>>,
}

impl Spaces {
    /// For something that only needs texts for a moment.
    pub(crate) fn for_texts<T>(&self, then: impl FnOnce(&mut TextSpace) -> T) -> T {
        let mut space = self.texts.borrow_mut().pop().unwrap_or_default();
        let result = then(&mut space);
        self.texts.borrow_mut().push(space);
        result
    }

    pub(crate) fn pass_on(&mut self) {
        self.texts.get_mut().iter_mut().for_each(TextSpace::pass_on);
        self.lists.get_mut().iter_mut().for_each(ListSpace::pass_on);
    }
}

impl Drop for Batch<'_, '_> {
    fn drop(&mut self) {
        let spaces = &self.from.spaces;
        for Stored { values, valid, .. } in self.from.stored.borrow_mut().drain(..) {
            match values {
                Numbers::Int32(space) => spaces.int32.borrow_mut().push(space),
                Numbers::Int64(space) => spaces.int64.borrow_mut().push(space),
                Numbers::Texts(space) => spaces.texts.borrow_mut().push(space),
                Numbers::Lists(space) => spaces.lists.borrow_mut().push(space),
                Numbers::Decoded(_) => {}
            }
            spaces.words.borrow_mut().extend(valid);
        }
    }
}

/// Values the way generated code wants them, with everything that they refer to.
pub(crate) struct Stored<'a> {
    values: Numbers,
    /// A bit for each value, in whole words.
    valid: Option<Vec<u64>>,
    /// What the texts were decoded to, or the bytes of the lists. Others are in the file.
    _bytes: Vec<Arc<Decoded<'a>>>,
}

enum Numbers {
    Int32(Space<i32>),
    Int64(Space<i64>),
    Texts(TextSpace),
    Lists(ListSpace),
    /// Texts that had no fast way, or something else that's stored like them.
    Decoded(Vec<Bytes>),
}

impl<'b, 'a> Batch<'b, 'a> {
    pub(crate) fn new(from: &'b Batches<'a>, rows: Range<usize>) -> Self {
        Batch { from, rows, vectors: vec![] }
    }

    /// Which rows of the file these are.
    pub fn rows(&self) -> Range<usize> {
        self.rows.clone()
    }

    /// A column in all of these rows, by its place among those that were asked for, or only in some of them. These have to be in order, and are counted from the first one. `None` if reading all of them
    /// is as fast as only these.
    pub fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<extension::Values>> {
        assert!(rows.is_none_or(|rows| rows.is_sorted() && rows.last().is_none_or(|row| (*row as usize) < self.rows.len())), "a batch only has its own rows");
        let found = match self.from.stored_as(column) {
            ColumnType::Int32 => self.numbers_in(column, rows, &self.from.spaces.int32, Numbers::Int32)?,
            ColumnType::Int64 => self.numbers_in(column, rows, &self.from.spaces.int64, Numbers::Int64)?,
            ColumnType::Text => match self.from.part_of_lists(column) {
                Some(part) => self.lists_in(column, Some(part), rows)?,
                None => self.texts_in(column, rows)?,
            },
        };
        let stored = match found {
            Found::Rows(values, valid) => Stored { values, valid, _bytes: vec![] },
            Found::Codes(texts) => return Ok(Some(extension::Values::Texts(texts))),
            Found::BetterAll => return Ok(None),
            Found::NoFastWay => {
                let memory = self.from.memory();
                let rows: Vec<usize> = rows.map_or(self.rows.clone().collect(), |rows| rows.iter().map(|row| self.rows.start + *row as usize).collect());
                self.from.decode(column, &rows, |values, ty, path, as_type| Stored::new(values, ty, path, as_type, &Room::new(memory)))?
            }
        };
        Ok(Some(extension::Values::Rows(self.keep(stored))))
    }

    /// The dictionary of a column with numbers, if it's the same one for all rows. Its entries stay where they are for as long as the batches.
    pub fn dictionary(&mut self, column: usize) -> Result<Option<NumberDictionary>> {
        if self.from.stored_as(column) == ColumnType::Text {
            return Ok(None);
        }
        let (mut entries, mut is_same) = (None, true);
        let is_fast = self.from.pieces(column, self.rows.clone(), |piece, _, _| {
            let Some(of_piece) = piece.numbers().entries().filter(|_| is_same) else { return is_same = false };
            is_same = Arc::ptr_eq(entries.get_or_insert_with(|| of_piece.clone()), of_piece);
            self.from.keep_dictionary(piece);
        })?;
        Ok(entries.filter(|_| is_fast && is_same).and_then(|entries| entries.dictionary()))
    }

    /// A column with a [dictionary](Self::dictionary), with one of these numbers for each entry in place of its value, and 0 for nulls. Or its codes, and then it also says which rows are null.
    pub fn read_as(&mut self, column: usize, rows: Option<&[u32]>, numbers: Option<&[u32]>) -> Result<ColumnBatch> {
        let mut space = self.from.spaces.int32.borrow_mut().pop().unwrap_or_default();
        let mut valid = None;
        self.from.pieces(column, self.rows.clone(), |piece, of_piece, at| {
            let (column, segment) = (piece.numbers(), self.from.segment(piece.segment));
            if let Some(numbers) = numbers {
                return column.write_as(segment, of_piece, numbers, &mut space, at);
            }
            column.write_codes(segment, of_piece.clone(), &mut space, at);
            self.add_valid(&column.valid, segment, of_piece, at, &mut valid);
        })?;
        let mut count = self.rows.len();
        if let Some(rows) = rows {
            Rows { all: 0..count, some: Some(rows) }.pick(space.numbers_mut());
            (valid, count) = (only_some(valid, rows), rows.len());
        }
        if let Some(valid) = &valid {
            let all = space.numbers_mut()[..count].chunks_mut(64).zip(valid).filter(|(_, valid)| **valid != u64::MAX);
            all.for_each(|(codes, valid)| codes.iter_mut().enumerate().for_each(|(i, code)| *code &= -((valid >> i & 1) as i32)));
        }
        Ok(self.keep(Stored { values: Numbers::Int32(space), valid, _bytes: vec![] }))
    }

    /// Which rows match a pattern of a column with texts, see [`extension::ReadBatch::matching`].
    pub fn matching(&mut self, column: usize, number: usize, rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        let pattern = (number, self.from.pattern(column, number));
        // Decoding the texts of these is faster than looking at the codes of all of them.
        let few = rows.map(|rows| rows.len()).filter(|rows| rows * SEARCHED < self.rows.len());
        let spaces = &self.from.spaces;
        let mut space = spaces.int32.borrow_mut().pop().unwrap_or_default();
        let (mut valid, mut is_done) = (None, true);
        let is_fast = self.from.pieces(column, self.rows.clone(), |piece, of_piece, at| {
            let sources = Sources { segment: self.from.segment(piece.segment), of_entries: self.from.segment(piece.of_entries) };
            let out = &mut space.numbers_mut()[at..at + of_piece.len()];
            is_done = is_done && spaces.for_texts(|texts| piece.texts().find_matches(sources, of_piece.clone(), pattern, few, texts, &self.from.room, out));
            if is_done {
                self.add_valid(&piece.texts().valid, sources.segment, of_piece, at, &mut valid);
            }
        })?;
        if !is_fast || !is_done {
            spaces.int32.borrow_mut().push(space);
            return Ok(None);
        }
        if let Some(rows) = rows {
            Rows { all: 0..self.rows.len(), some: Some(rows) }.pick(space.numbers_mut());
            valid = only_some(valid, rows);
        }
        Ok(Some(self.keep(Stored { values: Numbers::Int32(space), valid, _bytes: vec![] })))
    }

    fn keep(&self, stored: Stored<'a>) -> ColumnBatch {
        let batch = stored.batch();
        self.from.stored.borrow_mut().push(stored);
        batch
    }

    fn numbers_in<T: AsNumber>(&self, column: usize, rows: Option<&[u32]>, spaces: &RefCell<Vec<Space<T>>>, of: impl Fn(Space<T>) -> Numbers) -> Result<Found> {
        let mut space = spaces.borrow_mut().pop().unwrap_or_default();
        let (mut valid, mut is_done) = (None, rows.is_none());
        let is_fast = self.from.pieces(column, self.rows.clone(), |piece, of_piece, at| {
            let (column, segment) = (piece.numbers(), self.from.segment(piece.segment));
            match rows {
                None => column.write(segment, of_piece.clone(), &mut space, at),
                Some(rows) => {
                    is_done = are_few(rows.len(), self.rows.len()) && of_piece.len() == self.rows.len() && column.write_some(segment, of_piece.start, rows, &mut space);
                    if !is_done {
                        return;
                    }
                }
            }
            self.add_valid(&column.valid, segment, of_piece, at, &mut valid);
        })?;
        if is_fast && is_done {
            return Ok(Found::Rows(of(space), if let Some(rows) = rows { only_some(valid, rows) } else { valid }));
        }
        spaces.borrow_mut().push(space);
        Ok(if is_fast { Found::BetterAll } else { Found::NoFastWay })
    }

    fn texts_in(&self, column: usize, rows: Option<&[u32]>) -> Result<Found> {
        let spaces = &self.from.spaces;
        let mut space = spaces.texts.borrow_mut().pop().unwrap_or_default();
        space.clear();
        let (mut valid, mut codes, mut is_better_all) = (None, None, false);
        let is_fast = self.from.pieces(column, self.rows.clone(), |piece, of_piece, at| {
            let (texts, segment, of_entries) = (piece.texts(), self.from.segment(piece.segment), self.from.segment(piece.of_entries));
            let one_by_one = rows.zip(texts.entries()).is_some_and(|(rows, entries)| entries.one_by_one(rows.len()));
            // Whatever is compressed is worth leaving out, unless it's only a few rows.
            is_better_all |= !one_by_one && rows.is_some_and(|rows| if texts.has_codes() { !are_few(rows.len(), self.rows.len()) } else { rows.len() * 2 > self.rows.len() });
            if is_better_all {
                return;
            }
            self.add_valid(&texts.valid, segment, of_piece.clone(), at, &mut valid);
            let is_whole = of_piece.len() == self.rows.len();
            let some = rows.map(|rows| in_piece(rows, at, of_piece.len()));
            let (wanted, sources) = (Rows { all: of_piece, some: some.as_deref() }, Sources { segment, of_entries });
            if one_by_one {
                texts.write_few(sources, &wanted, &mut space, &self.from.room);
                return;
            }
            // Codes of several dictionaries can't be in the same batch.
            if is_whole {
                let mut space = spaces.int32.borrow_mut().pop().unwrap_or_default();
                if let Some(entries) = texts.codes(segment, &wanted, &mut space) {
                    codes = Some((space, entries.dictionary(of_entries)));
                    self.from.keep_dictionary(piece);
                    return;
                }
                spaces.int32.borrow_mut().push(space);
            }
            texts.write(sources, &wanted, &mut space, &self.from.room);
        })?;
        if !is_fast || is_better_all {
            spaces.texts.borrow_mut().push(space);
            return Ok(if is_fast { Found::BetterAll } else { Found::NoFastWay });
        }
        if let Some(rows) = rows {
            valid = only_some(valid, rows);
        }
        let count = rows.map_or(self.rows.len(), |rows| rows.len());
        let Some((mut codes, dictionary)) = codes else {
            finish(&mut space.texts, valid.as_deref());
            return Ok(Found::Rows(Numbers::Texts(space), valid));
        };
        spaces.texts.borrow_mut().push(space);
        let numbers = codes.numbers_mut();
        let mut found = count;
        if let Some(valid) = &valid {
            // Nulls leave no gaps.
            found = 0;
            for row in 0..count {
                numbers[found] = numbers[row];
                found += is_set(valid, row) as usize;
            }
        }
        numbers[found..found + ROWS_PER_STEP - 1].fill(0);
        let ColumnBatch { values, valid } = self.keep(Stored { values: Numbers::Int32(codes), valid, _bytes: vec![] });
        Ok(Found::Codes(Texts { values: TextValues::Codes(values.cast(), dictionary), count: found, rows: count, valid }))
    }

    /// Whether [`Self::answer`] can be asked about a column.
    pub fn has_vectors(&self, column: usize) -> Result<bool> {
        let mut has_numbers = ListQuestion::are_about_vectors(self.from.questions(column));
        Ok(has_numbers && self.from.pieces(column, self.rows.clone(), |piece, _, _| has_numbers &= piece.lists().has_numbers())? && has_numbers)
    }

    /// The answer to one of the questions about the lists in a column, for all rows or some of them: their [numbers](ListQuestion::Numbers), or how many these are.
    pub fn answer(&mut self, column: usize, question: usize, rows: Option<&[u32]>) -> Result<ColumnBatch> {
        let part = (self.from.questions(column)[question] == ListQuestion::Length).then_some(ListPart::Count);
        if part.is_none() {
            if let Some((_, known, number)) = self.vectors.iter().find(|(of, known, _)| *of == column && (known.is_none() || known.as_deref() == rows)) {
                let all = self.from.stored.borrow();
                let Stored { values: Numbers::Lists(lists), valid, .. } = &all[*number] else { unreachable!("vectors are stored as lists") };
                let (Some(rows), None) = (rows, known) else { return Ok(all[*number].batch()) };
                let mut some: Vec<Bytes> = rows.iter().map(|row| lists.lists[*row as usize]).collect();
                some.resize(rows.len().next_multiple_of(ROWS_PER_STEP), Bytes::default());
                let stored = Stored { values: Numbers::Decoded(some), valid: only_some(valid.clone(), rows), _bytes: vec![] };
                drop(all);
                return Ok(self.keep(stored));
            }
            self.vectors.push((column, rows.map(<[u32]>::to_vec), self.from.stored.borrow().len()));
        }
        let Found::Rows(values, valid) = self.lists_in(column, part, rows)? else { unreachable!("somebody has asked before whether they have a fast way") };
        let stored = match values {
            Numbers::Lists(lists) if part.is_some() => {
                let lengths = Numbers::Int32(in_space(lists.lists.iter().map(|list| count_of(list) as i64)));
                self.from.spaces.lists.borrow_mut().push(lists);
                Stored { values: lengths, valid, _bytes: vec![] }
            }
            values => Stored { values, valid, _bytes: vec![] },
        };
        Ok(self.keep(stored))
    }

    /// Without a part, it's only their numbers.
    fn lists_in(&self, column: usize, part: Option<ListPart>, rows: Option<&[u32]>) -> Result<Found> {
        let spaces = &self.from.spaces;
        let (mut space, mut valid) = (spaces.lists.borrow_mut().pop().unwrap_or_default(), None);
        space.clear();
        let is_fast = self.from.pieces(column, self.rows.clone(), |piece, of_piece, at| {
            let (lists, segment) = (piece.lists(), self.from.segment(piece.segment));
            self.add_valid(&lists.valid, segment, of_piece.clone(), at, &mut valid);
            let some = rows.map(|rows| in_piece(rows, at, of_piece.len()));
            let wanted = Rows { all: of_piece, some: some.as_deref() };
            match part {
                Some(part) => lists.write(segment, &wanted, part, &mut space, &self.from.room),
                None => lists.write_vectors(segment, &wanted, &mut space, &self.from.room),
            }
        })?;
        if !is_fast {
            spaces.lists.borrow_mut().push(space);
            return Ok(Found::NoFastWay);
        }
        if part.is_none() {
            space.place_vectors();
        }
        if let Some(rows) = rows {
            valid = only_some(valid, rows);
        }
        finish(&mut space.lists, valid.as_deref());
        Ok(Found::Rows(Numbers::Lists(space), valid))
    }

    /// Adds which rows of a piece aren't null, if any of the batch are.
    fn add_valid(&self, bits: &Bits, segment: &[u8], rows: Range<usize>, at: usize, valid: &mut Option<Vec<u64>>) {
        if valid.is_none() && bits.is_all() {
            return;
        }
        let words = valid.get_or_insert_with(|| {
            let mut words = self.from.spaces.words.borrow_mut().pop().unwrap_or_default();
            words.clear();
            words.resize(BATCH / 64 + 1, u64::MAX);
            words
        });
        bits.write(segment, rows, words, at);
    }
}

/// If fewer than one row in so many is needed, their texts are decoded instead of searching the codes of all rows.
const SEARCHED: usize = 8;

/// What was found of a column.
enum Found {
    /// A value for each row, and a bit for those that aren't null.
    Rows(Numbers, Option<Vec<u64>>),
    Codes(Texts),
    /// Only some rows were asked for, but it's as fast to read all of them.
    BetterAll,
    /// Only the simple decoder can read it.
    NoFastWay,
}

/// Those of some rows that are in a piece, counted from its first one, given how many come before it.
fn in_piece(rows: &[u32], before: usize, len: usize) -> Vec<u32> {
    let [first, end] = [before, before + len].map(|row| rows.partition_point(|of| (*of as usize) < row));
    rows[first..end].iter().map(|row| row - before as u32).collect()
}

fn is_set(valid: &[u64], row: usize) -> bool {
    valid[row / 64] >> (row % 64) & 1 == 1
}

/// Texts or lists the way generated code wants them: with empty ones in place of nulls and after the last one.
fn finish(texts: &mut Vec<Bytes>, valid: Option<&[u64]>) {
    if let Some(valid) = valid {
        texts.iter_mut().enumerate().filter(|(row, _)| !is_set(valid, *row)).for_each(|(_, text)| *text = Bytes::default());
    }
    texts.resize(texts.len().next_multiple_of(ROWS_PER_STEP), Bytes::default());
}

/// The bits of some rows, given those of all.
fn only_some(valid: Option<Vec<u64>>, rows: &[u32]) -> Option<Vec<u64>> {
    valid.map(|valid| rows.chunks(64).map(|rows| rows.iter().rev().fold(0, |bits, row| bits << 1 | valid[*row as usize / 64] >> (row % 64) & 1)).collect())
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
                Numbers::Decoded(texts)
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
            Numbers::Texts(space) => space.texts.as_ptr().cast(),
            Numbers::Lists(space) => space.lists.as_ptr().cast(),
            Numbers::Decoded(texts) => texts.as_ptr().cast(),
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
