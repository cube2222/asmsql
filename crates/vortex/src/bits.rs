//! Which rows aren't null, as a bit for each.

use crate::{
    array::{Array, Encoding},
    numbers::{Column, place},
    values::Room,
};
use std::{ops::Range, sync::Arc};

/// A bit for each row of an array, in the simplest form that says so.
#[derive(Clone)]
pub enum Bits {
    All(bool),
    /// In the bytes of the segment, after some others.
    InFile { place: Range<usize>, offset: usize },
    /// Only those that are set in both.
    Both(Box<[Bits; 2]>),
    /// The same one for each run, given where these end, counted from `offset` rows before the first one.
    Runs { ends: Arc<Vec<i64>>, offset: usize, each: Vec<bool> },
    /// Others at these places.
    Except { of: Box<Bits>, places: Arc<Vec<i64>>, each: Vec<bool> },
    /// Without some at the start.
    After { of: Box<Bits>, skipped: usize },
    /// Several ones, given where each of them starts, and where the last one ends.
    Pieces { starts: Vec<usize>, pieces: Vec<Bits> },
    /// The ones that belong to an entry of a dictionary.
    OfEntries { codes: Arc<Column>, each: Arc<Vec<bool>> },
}

impl Bits {
    /// `None` if there's no fast way.
    pub fn of(array: &Array, segment: &[u8], room: &Room) -> Option<Self> {
        let both = |of: Bits, valid: &Option<Box<Array>>| valid.is_none().then_some(of);
        match &array.encoding {
            Encoding::Constant(value) => Some(Bits::All(value.valid.is_none() && value.as_numbers()[0] != 0)),
            Encoding::Bits { bytes, offset, valid } => both(Bits::InFile { place: place(bytes, segment), offset: *offset }, valid),
            Encoding::Runs { ends, offset, values } => {
                let each = Bits::of(values, segment, room)?.all(segment, values.len, room);
                Some(Bits::Runs { ends: Column::ends(ends, segment, room)?, offset: *offset, each })
            }
            Encoding::Sparse { fill, patches } => {
                let of = Bits::All(fill.valid.is_none() && fill.as_numbers()[0] != 0);
                let each = Bits::of(&patches.values, segment, room)?.all(segment, patches.values.len, room);
                Some(Bits::Except { of: Box::new(of), places: Arc::new(Column::places(patches, segment, room)?), each })
            }
            _ => None,
        }
    }

    /// Those that aren't null, given a child about that.
    pub fn of_valid(valid: &Option<Box<Array>>, segment: &[u8], room: &Room) -> Option<Self> {
        valid.as_ref().map_or(Some(Bits::All(true)), |valid| Bits::of(valid, segment, room))
    }

    pub fn and(self, other: Bits) -> Bits {
        match (self, other) {
            (Bits::All(true), other) | (other, Bits::All(true)) => other,
            (Bits::All(false), _) | (_, Bits::All(false)) => Bits::All(false),
            (first, second) => Bits::Both(Box::new([first, second])),
        }
    }

    /// Some rows that all have the same bit.
    pub fn is_all(&self) -> bool {
        matches!(self, Bits::All(true))
    }

    /// The one of a single row.
    pub fn is_set(&self, segment: &[u8], row: usize) -> bool {
        let mut words = [0; 2];
        self.write(segment, row..row + 1, &mut words, 0);
        words[0] & 1 == 1
    }

    pub fn all(&self, segment: &[u8], len: usize, room: &Room) -> Vec<bool> {
        room.take(len, 1);
        let mut words = vec![0; len.div_ceil(64) + 1];
        self.write(segment, 0..len, &mut words, 0);
        (0..len).map(|i| words[i / 64] >> (i % 64) & 1 == 1).collect()
    }

    /// Writes the bits of some rows from this one on. Those before it stay, and there can be anything after them.
    pub fn write(&self, segment: &[u8], rows: Range<usize>, words: &mut [u64], at: usize) {
        match self {
            Bits::All(is_set) => fill(words, at..at + rows.len(), *is_set),
            Bits::InFile { place, offset } => {
                let bytes = &segment[place.clone()];
                let from = rows.start + offset;
                for i in (0..rows.len()).step_by(64) {
                    put(words, at + i, bits_from(bytes, from + i));
                }
            }
            Bits::Both(both) => {
                let mut second = vec![0; words.len()];
                both[0].write(segment, rows.clone(), words, at);
                both[1].write(segment, rows.clone(), &mut second, at);
                // The ones before them don't change.
                fill(&mut second, 0..at, true);
                words.iter_mut().zip(second).for_each(|(word, second)| *word &= second);
            }
            Bits::Runs { ends, offset, each } => {
                // Most runs have a value, and they can be short, so only the others are written one by one.
                fill(words, at..at + rows.len(), true);
                let (mut row, mut run) = (rows.start, ends.partition_point(|end| *end as usize <= rows.start + offset));
                while row < rows.end {
                    let end = (ends[run] as usize - offset).min(rows.end);
                    if !each[run] {
                        fill(words, at + row - rows.start..at + end - rows.start, false);
                    }
                    (row, run) = (end, run + 1);
                }
            }
            Bits::Except { of, places, each } => {
                of.write(segment, rows.clone(), words, at);
                let start = places.partition_point(|place| *place < rows.start as i64);
                for (place, is_set) in places[start..].iter().zip(&each[start..]).take_while(|(place, _)| **place < rows.end as i64) {
                    let i = at + *place as usize - rows.start;
                    words[i / 64] = words[i / 64] & !(1 << (i % 64)) | (*is_set as u64) << (i % 64);
                }
            }
            Bits::After { of, skipped } => of.write(segment, rows.start + skipped..rows.end + skipped, words, at),
            Bits::Pieces { starts, pieces } => {
                let (mut row, mut number) = (rows.start, starts.partition_point(|start| *start <= rows.start) - 1);
                while row < rows.end {
                    let end = starts[number + 1].min(rows.end);
                    pieces[number].write(segment, row - starts[number]..end - starts[number], words, at + row - rows.start);
                    (row, number) = (end, number + 1);
                }
            }
            Bits::OfEntries { codes, each } => {
                let codes: Vec<i64> = codes.some(segment, rows);
                for (i, codes) in codes.chunks(64).enumerate() {
                    put(words, at + 64 * i, codes.iter().rev().fold(0, |bits, code| bits << 1 | each.get(*code as usize).copied().unwrap_or(false) as u64));
                }
            }
        }
    }
}

/// 64 bits from this one on, and 0 for those that aren't there.
fn bits_from(bytes: &[u8], bit: usize) -> u64 {
    let mut all = [0; 16];
    let bytes = &bytes[(bit / 8).min(bytes.len())..];
    let count = bytes.len().min(9);
    all[..count].copy_from_slice(&bytes[..count]);
    (u128::from_le_bytes(all) >> (bit % 8)) as u64
}

/// Replaces all bits from this one on in its word and the next one.
fn put(words: &mut [u64], at: usize, bits: u64) {
    let (word, shift) = (at / 64, at % 64);
    words[word] = words[word] & ((1 << shift) - 1) | bits << shift;
    if shift > 0 && word + 1 < words.len() {
        words[word + 1] = bits >> (64 - shift);
    }
}

fn fill(words: &mut [u64], range: Range<usize>, is_set: bool) {
    let mut at = range.start;
    while at < range.end {
        let (shift, count) = (at % 64, (64 - at % 64).min(range.end - at));
        let mask = u64::MAX >> (64 - count) << shift;
        if is_set { words[at / 64] |= mask } else { words[at / 64] &= !mask }
        at += count;
    }
}
