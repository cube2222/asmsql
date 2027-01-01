//! Columns with lists that have a fast way: those whose values have one.
//!
//! The values of several lists are written next to each other, as in any other column. Then they become lists, which look like [texts](extension::Type::List). For numbers, a kernel does that, the same one as
//! for Parquet:
//!
//! ```text
//! values of rows 7 to 9:   1 2 3 4 5 6     where they are:   0..3  3..3  3..6     lists:   [1, 2, 3]  []  [4, 5, 6]
//! ```
//!
//! Which values belong to a list only depends on its row, so a query that needs few of them only reads these.

use crate::{
    array::{Array, Encoding},
    bits::Bits,
    kernels::{Ranges, Stored, TOGETHER, as_bytes},
    numbers::{Column, Space, Target},
    packed::BLOCK,
    text_columns::{Buffers, Given, MOST_KEPT, Rows, Sources, TextColumn, TextSpace, WantedTexts, with_bytes},
    types::{DType, Kind, Shape, Step},
    values::Room,
};
use extension::{BATCH, Bytes, ColumnType, ListPart, TEXT_SLACK, Type, broken, require};
use ::kernels::generate::lists::{END_WIDTH, HAS_NULLS, NEW_LIST_SLACK, START, entry_width, ranges_size};
use std::ops::Range;

/// Some rows of a column with lists.
pub struct ListColumn {
    pub len: usize,
    places: Places,
    /// How many values all of them have together.
    count: usize,
    of: Type,
    values: ValueColumn,
    pub valid: Bits,
}

/// Which values each list has.
enum Places {
    /// So many each.
    Fixed(usize),
    /// Where each one starts, and where the last one ends.
    Starts(Vec<usize>),
    /// These can be in any order, and several lists can have the same values.
    Views { starts: Column, lengths: Column },
}

enum ValueColumn {
    Numbers(Column),
    Texts(TextColumn),
    Lists(Box<ListColumn>),
}

/// Room for the lists of a batch.
#[derive(Default)]
pub struct ListSpace {
    pub lists: Vec<Bytes>,
    buffers: Buffers,
    places: Vec<Range<usize>>,
    starts: Space<i64>,
    lengths: Space<i64>,
    ranges: Ranges,
    /// How many numbers of [vectors](ListColumn::write_vectors) there are.
    numbers: usize,
    /// Whether these have 64 bits.
    is_wide: bool,
    values: ValueSpace,
}

/// Room for the values of several lists.
#[derive(Default)]
struct ValueSpace {
    int32: Space<i32>,
    int64: Space<i64>,
    /// For how many bytes of numbers memory is counted, beyond those of a batch.
    counted: usize,
    /// A bit for each value, in whole words.
    valid: Vec<u64>,
    texts: TextSpace,
    lists: Option<Box<ListSpace>>,
}

const TOO_LONG: &str = "a list in it is too long";

impl ListColumn {
    /// `None` if there's no fast way. What the lists have is a type of the file, and the path from there to what's needed of it.
    pub fn of(array: &Array, (of, path): (&DType, &[Step]), as_type: Type, given: Given) -> Option<Self> {
        let Given { segment, room, .. } = given;
        let valid = |valid| Bits::of_valid(valid, segment, room);
        let inner = |array: &Array| ListColumn::of(array, (of, path), as_type, given);
        let lists = |places: Places, values: &Array, of_all| Some(ListColumn { len: array.len, places, count: values.len, of: as_type, values: ValueColumn::of(values, (of, path), as_type, given)?, valid: valid(of_all)? });
        let sizes = |array: &Array| Column::of(array, Target::Places, segment, room).filter(|column| column.valid.is_all());
        match &array.encoding {
            Encoding::Same(of) => inner(of),
            Encoding::Masked { values, valid: of_all } => Some(inner(values)?.and_valid(valid(of_all)?)),
            Encoding::Struct { field: Some(field), valid: of_all } => Some(inner(field)?.and_valid(valid(of_all)?)),
            Encoding::FixedLists { len, elements, valid } => lists(Places::Fixed(*len), elements, valid),
            Encoding::Lists { starts, elements, valid } => {
                room.take(starts.len(), size_of::<usize>());
                lists(Places::Starts(starts.clone()), elements, valid)
            }
            Encoding::ListViews { starts, lengths, elements, valid } => lists(Places::Views { starts: sizes(starts)?, lengths: sizes(lengths)? }, elements, valid),
            _ => None,
        }
    }

    fn and_valid(self, valid: Bits) -> Self {
        ListColumn { valid: self.valid.and(valid), ..self }
    }

    /// Adds the lists of some rows, at most [`BATCH`], or others that are the same for whoever only needs this part of them. There can be anything in place of nulls.
    pub fn write(&self, segment: &[u8], rows: &Rows, part: ListPart, space: &mut ListSpace, room: &Room) {
        self.find(segment, rows, space);
        let ListSpace { lists, buffers, places, ranges, values, .. } = space;
        let most = (u32::MAX as usize - START) / (entry_width(self.of) + 1);
        for place in &mut *places {
            require(place.len() <= most.min(i32::MAX as usize), TOO_LONG);
            match part {
                ListPart::All | ListPart::Count => {}
                ListPart::First(count) => place.end = place.end.min(place.start + count),
                ListPart::Last(count) => place.start = place.start.max(place.end.saturating_sub(count)),
            }
        }
        if part == ListPart::Count {
            // Nobody looks at the values, so there aren't any.
            lists.extend(places.iter().map(|place| Bytes { first: (place.len() as u64) << 32 | START as u64, rest: 0 }));
            return;
        }
        match &self.values {
            ValueColumn::Numbers(column) if self.of.stored() == ColumnType::Int32 => self.add_numbers(segment, column, places, &mut values.int32, (&mut values.counted, &mut values.valid, ranges), (buffers, lists), room),
            ValueColumn::Numbers(column) => self.add_numbers(segment, column, places, &mut values.int64, (&mut values.counted, &mut values.valid, ranges), (buffers, lists), room),
            ValueColumn::Texts(column) => {
                let sources = Sources { segment, of_entries: segment };
                let texts = &mut values.texts;
                texts.keep_copies();
                for (group, all) in groups(places) {
                    texts.clear();
                    let valid = each_part(&all, &column.valid, segment, &mut values.valid, |rows| column.write(sources, &Rows { all: rows, some: None }, texts, room));
                    add_texts((&texts.texts, valid), texts.buffers(), (group, all.start), (buffers, lists), room);
                }
            }
            ValueColumn::Lists(column) => {
                let inner = values.lists.get_or_insert_default();
                for (group, all) in groups(places) {
                    inner.clear();
                    let valid = each_part(&all, &column.valid, segment, &mut values.valid, |rows| column.write(segment, &Rows { all: rows, some: None }, ListPart::All, inner, room));
                    add_texts((&inner.lists, valid), inner.buffers.used(), (group, all.start), (buffers, lists), room);
                }
            }
        }
    }

    /// Whether the values are numbers, which can be used [without making lists](Self::write_vectors).
    pub fn has_numbers(&self) -> bool {
        matches!(self.values, ValueColumn::Numbers(_))
    }

    /// The same for lists of which only the [numbers](extension::ListQuestion::Numbers) are needed. They stay where they are unpacked, and get their addresses [at the end](ListSpace::place_vectors).
    pub fn write_vectors(&self, segment: &[u8], rows: &Rows, space: &mut ListSpace, room: &Room) {
        self.find(segment, rows, space);
        let ListSpace { lists, places, numbers, is_wide, values, .. } = space;
        *is_wide = self.of.stored() == ColumnType::Int64;
        let ValueColumn::Numbers(column) = &self.values else { unreachable!("only numbers are vectors") };
        let counted = (&mut values.counted, &mut values.valid);
        if *is_wide { add_vectors(segment, column, places, (&mut values.int64, numbers), counted, lists, room) } else { add_vectors(segment, column, places, (&mut values.int32, numbers), counted, lists, room) }
    }

    /// Finds out which values the lists of some rows have.
    fn find(&self, segment: &[u8], rows: &Rows, ListSpace { places, starts, lengths, .. }: &mut ListSpace) {
        let first = rows.all.start;
        places.clear();
        match &self.places {
            Places::Fixed(len) => rows.each(|row| places.push((first + row) * len..(first + row + 1) * len)),
            Places::Starts(starts) => rows.each(|row| places.push(starts[first + row]..starts[first + row + 1])),
            Places::Views { starts: of_starts, lengths: of_lengths } => {
                rows.write(of_starts, segment, starts);
                rows.write(of_lengths, segment, lengths);
                let mut number = 0;
                rows.each(|row| {
                    let [start, len] = [&starts, &lengths].map(|of| of.numbers()[number] as usize);
                    number += 1;
                    places.push(match start.checked_add(len) {
                        Some(end) if end <= self.count => start..end,
                        // What's there for nulls can be anything.
                        _ if !self.valid.is_set(segment, first + row) => 0..0,
                        _ => broken("the lists in it have more values than there are"),
                    });
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn add_numbers<T: Stored>(&self, segment: &[u8], column: &Column, places: &[Range<usize>], values: &mut Space<T>, (counted, valid, ranges): (&mut usize, &mut Vec<u64>, &mut Ranges), (buffers, lists): (&mut Buffers, &mut Vec<Bytes>), room: &Room) {
        let size = |places: &[Range<usize>]| {
            let count = places.iter().fold(0usize, |count, place| count.saturating_add(place.len()));
            // Before anything is calculated with a size that only the file says.
            count.checked_mul(size_of::<T>()).filter(|bytes| *bytes < usize::MAX / 2).unwrap_or_else(|| broken(TOO_LONG));
            ranges_size(self.of, places.len(), count, 0)
        };
        let number = buffers.next(size(places), room);
        let mut strings = &mut buffers.all_mut(number)[..];
        for (group, all) in groups(places) {
            let bytes = all.len() * size_of::<T>();
            if bytes > *counted && all.len() > BATCH {
                room.take(bytes - *counted, 1);
                *counted = bytes;
            }
            values.make_room(all.len());
            let valid = each_part(&all, &column.valid, segment, valid, |rows| {
                let at = rows.start - all.start;
                column.write(segment, rows, values, at);
            });
            if let Some(valid) = valid {
                let numbers = values.numbers_mut()[..all.len()].chunks_mut(64);
                numbers.zip(valid).filter(|(_, valid)| **valid != u64::MAX).for_each(|(numbers, valid)| {
                    numbers.iter_mut().enumerate().filter(|(i, _)| valid >> i & 1 == 0).for_each(|(_, number)| *number = T::default());
                });
            }
            ranges.clear();
            group.iter().for_each(|place| ranges.push(place.start - all.start..place.end - all.start));
            ranges.make_lists(self.of, values.numbers(), valid, strings, lists);
            // The next ones can overwrite what comes after the last list.
            strings = &mut strings[size(group) - NEW_LIST_SLACK..];
        }
    }
}

impl ValueColumn {
    fn of(array: &Array, (of, path): (&DType, &[Step]), as_type: Type, given: Given) -> Option<Self> {
        // The conditions of a query aren't about what's in a list.
        let given = Given { wanted: WantedTexts { can_match: &|_| true, lengths: None, patterns: 0 }, ..given };
        Some(match (of.shape(path), as_type) {
            (Shape::List(of, path), Type::List(as_type)) => ValueColumn::Lists(Box::new(ListColumn::of(array, (of, path), *as_type, given)?)),
            (Shape::There, _) => ValueColumn::Numbers(Column::of_structs(array, given.segment, given.room)?),
            (Shape::Single(of), _) if as_type.stored() != ColumnType::Text => ValueColumn::Numbers(Column::of(array, Target::Batch(of, as_type), given.segment, given.room)?),
            (Shape::Single(DType { kind: Kind::Text | Kind::Binary, .. }), _) => ValueColumn::Texts(TextColumn::of(array, given)?),
            _ => return None,
        })
    }
}

/// Unpacks the numbers of some lists after those that are there already, and adds for each list how many bytes it has, and with which number it starts.
fn add_vectors<T: Stored>(segment: &[u8], column: &Column, places: &[Range<usize>], (values, at): (&mut Space<T>, &mut usize), (counted, valid): (&mut usize, &mut Vec<u64>), lists: &mut Vec<Bytes>, room: &Room) {
    let count = places.iter().fold(*at, |count, place| count.saturating_add(place.len()));
    let bytes = count.checked_mul(size_of::<T>()).unwrap_or_else(|| broken(TOO_LONG));
    if bytes > *counted && count > BATCH {
        room.take(bytes - *counted, 1);
        *counted = bytes;
    }
    values.make_room(count);
    // Those that follow each other are unpacked as one.
    for group in places.chunk_by(|a, b| a.end == b.start) {
        let all = group[0].start..group[group.len() - 1].end;
        let valid = each_part(&all, &column.valid, segment, valid, |rows| column.write(segment, rows.clone(), values, *at + rows.start - all.start));
        for place in group {
            let has_null = valid.is_some_and(|valid| place.clone().any(|value| valid[(value - all.start) / 64] >> ((value - all.start) % 64) & 1 == 0));
            let len = place.len() * size_of::<T>() + has_null as usize;
            require(len <= u32::MAX as usize, TOO_LONG);
            lists.push(Bytes { first: len as u64, rest: (*at + place.start - all.start) as u64 });
        }
        *at += all.len();
    }
}

/// Lists whose values are written together, and which values that are: as many as there's [room](TOGETHER) for, or a longer one on its own.
fn groups(mut places: &[Range<usize>]) -> impl Iterator<Item = (&[Range<usize>], Range<usize>)> {
    std::iter::from_fn(move || {
        let mut all = places.first()?.clone();
        let more = places[1..].iter().take_while(|place| {
            let end = all.end.max(place.end);
            let fits = place.start >= all.start && end - all.start <= TOGETHER;
            if fits {
                all.end = end;
            }
            fits
        });
        let (group, rest) = places.split_at(1 + more.count());
        places = rest;
        Some((group, all))
    })
}

/// Calls this for so many values at once as a column can write. Returns which ones of all of them aren't null, if any of them is.
fn each_part<'v>(all: &Range<usize>, valid: &Bits, segment: &[u8], words: &'v mut Vec<u64>, mut write: impl FnMut(Range<usize>)) -> Option<&'v [u64]> {
    let has_nulls = !valid.is_all();
    if has_nulls {
        words.clear();
        // Kernels read a word more.
        words.resize(all.len() / 64 + 2, u64::MAX);
    }
    let mut start = all.start;
    while start < all.end {
        // The next ones start with a block.
        let rows = start..all.end.min(start / BLOCK * BLOCK + BATCH);
        if has_nulls {
            valid.write(segment, rows.clone(), words, start - all.start);
        }
        start = rows.end;
        write(rows);
    }
    has_nulls.then_some(&words[..])
}

/// Adds lists of texts, or of other lists. `first` is the number of the first value.
fn add_texts((texts, valid): (&[Bytes], Option<&[u64]>), of_texts: &[Vec<u8>], (places, first): (&[Range<usize>], usize), (buffers, lists): (&mut Buffers, &mut Vec<Bytes>), room: &Room) {
    let is_valid = |number: usize| valid.is_none_or(|valid| valid[number / 64] >> (number % 64) & 1 == 1);
    let text = |number: usize| if is_valid(number) { texts[number] } else { Bytes::default() };
    let places = || places.iter().map(|place| place.start - first..place.end - first);
    let bytes = places().map(|place| place.map(|number| text(number).len()).sum::<usize>()).sum();
    let values = places().map(|place| place.len()).sum();
    let size = ranges_size(Type::Text, places().len(), values, bytes) + TEXT_SLACK;
    let number = buffers.next(size, room);
    let (mut out, from) = (&mut buffers.all_mut(number)[..], of_texts.iter().map(|buffer| &buffer[..]).collect::<Vec<_>>());
    for place in places() {
        let has_nulls = !place.clone().all(is_valid);
        out[..START].copy_from_slice(&(place.len() as u32 | if has_nulls { HAS_NULLS } else { 0 }).to_le_bytes());
        let of_bits = START + END_WIDTH * place.len();
        let mut end = of_bits;
        if has_nulls {
            end += place.len().div_ceil(8);
            out[of_bits..end].fill(0);
            place.clone().enumerate().filter(|(_, number)| is_valid(*number)).for_each(|(i, _)| out[of_bits + i / 8] |= 1 << (i % 8));
        }
        for (i, number) in place.enumerate() {
            let text = text(number);
            with_bytes(&text, &from, |text| out[end..end + text.len()].copy_from_slice(text));
            end += text.len();
            out[START + END_WIDTH * i..][..END_WIDTH].copy_from_slice(&u32::try_from(end).unwrap_or_else(|_| broken(TOO_LONG)).to_le_bytes());
        }
        require(end <= i32::MAX as usize, TOO_LONG);
        lists.push(Bytes::new(&out[..end]));
        out = &mut out[end..];
    }
}

impl ListSpace {
    /// For other rows. What was written before can't be used anymore.
    pub fn clear(&mut self) {
        self.lists.clear();
        self.buffers.clear();
        self.numbers = 0;
    }

    /// Gives vectors their addresses, once all of them are there, because nothing moves anymore.
    pub fn place_vectors(&mut self) {
        let ListSpace { lists, values, is_wide, .. } = self;
        let (bytes, width) = if *is_wide { (as_bytes(values.int64.numbers_mut()), 8) } else { (as_bytes(values.int32.numbers_mut()), 4) };
        lists.iter_mut().for_each(|vector| *vector = Bytes::new(&bytes[vector.rest as usize * width..][..vector.first as usize]));
    }

    /// For whoever needs it next, who has to count the memory again.
    pub fn pass_on(&mut self) {
        self.clear();
        self.buffers.pass_on();
        let ValueSpace { int32, int64, counted, valid, texts, lists } = &mut self.values;
        if *counted > MOST_KEPT {
            (*int32, *int64, *valid) = Default::default();
        }
        *counted = 0;
        texts.pass_on();
        lists.iter_mut().for_each(|lists| lists.pass_on());
    }
}
