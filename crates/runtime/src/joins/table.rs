//! A table that was stored, and a hash table to find its rows by their key.
//!
//! Rows with the same key are next to each other. A slot of the hash table takes 8 bytes: a part of the hash, and the first row
//! with that key. So most lookups only have to compare a single key.

use super::{store::{Kept, Rows, Values}, too_many_rows};
use crate::{
    Error, Result, Type,
    limit::{QueryMemory, Reservation},
    schedule::Cancel,
    text::Texts,
};
use compiler::{Bounds, Column, ColumnBatch, ColumnType, End, KeyRows, KeyValues, ROWS_PER_STEP, TEXT_SLACK, Text, TextRange, float_order};
use std::{arch::asm, ptr::null};

pub struct StoredTable<'a> {
    pub rows: usize,
    /// How many different keys there are, and the most rows with the same one.
    different: usize,
    pub most_matches: usize,
    /// The columns that are needed later, by their number in the table, and the first matching row in other tables.
    pub columns: Vec<(usize, StoredColumn)>,
    pub matches: Vec<(usize, StoredColumn)>,
    /// All zeros if it's empty. Otherwise, the high half is a part of the hash, and the low half the first row.
    slots: Vec<u64>,
    shift: u32,
    hash_mask: u64,
    /// The numbers of each key, one row after the other.
    keys: Vec<i64>,
    width: usize,
    texts: Vec<usize>,
    /// Where the rows with the same key end, by the first one of them. Empty if all keys are different.
    ends: Vec<u32>,
    /// What keys and columns have the addresses of.
    _texts: Vec<Texts<'a>>,
    _reservations: Vec<Reservation<'a>>,
}

// Nothing adds texts anymore, and only that uses pointers.
unsafe impl Sync for StoredTable<'_> {}

/// The values of a column in all rows.
pub struct StoredColumn {
    values: Vec<u8>,
    valid: Option<Vec<u8>>,
    /// Those of a [`Column`]. For floats, that's about their order.
    pub bounds: Bounds,
}

impl StoredColumn {
    pub fn all(&self) -> ColumnBatch {
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ref().map_or(null(), |valid| valid.as_ptr()) }
    }
}

/// How many bytes the values of a column take, with room for what kernels read after them.
pub fn size_of_values(rows: usize, ty: ColumnType) -> usize {
    rows.next_multiple_of(ROWS_PER_STEP) * ty.width() + TEXT_SLACK
}

/// With up to this many rows, others get to know all keys, to find out which row groups they need.
const FEW_KEYS: usize = 10_000;

/// The first digits of pi.
const SEED: u64 = 0x243f_6a88_85a3_08d3;
const MULTIPLIER: u64 = 0x1319_8a2e_0370_7345;

fn mix(hash: u64, number: u64) -> u64 {
    let product = (hash ^ number) as u128 * MULTIPLIER as u128;
    product as u64 ^ (product >> 64) as u64
}

/// # Safety
/// The strings of the key have to be there.
unsafe fn hash(key: &[i64], texts: &[usize]) -> u64 {
    if texts.is_empty() {
        return mix(key.iter().fold(SEED, |hash, number| mix(hash, *number as u64)), SEED);
    }
    let mut hash = key.iter().enumerate().fold(SEED, |hash, (at, number)| {
        // The second number of a long string is an address.
        let is_address = at > 0 && texts.contains(&(at - 1)) && text_at(key, at - 1).has_address();
        if is_address { hash } else { mix(hash, *number as u64) }
    });
    for &at in texts {
        let text = text_at(key, at);
        if text.has_address() {
            let word = |bytes: &[u8]| bytes.iter().fold(0, |word, byte| word << 8 | *byte as u64);
            hash = unsafe { text.bytes() }.chunks(8).fold(hash, |hash, bytes| mix(hash, word(bytes)));
        }
    }
    // The last bits of small numbers would otherwise only depend on a few others.
    mix(hash, SEED)
}

fn text_at(key: &[i64], at: usize) -> Text {
    Text { first: key[at] as u64, rest: key[at + 1] as u64 }
}

/// # Safety
/// The strings of both have to be there.
unsafe fn is_same(a: &[i64], b: &[i64], texts: &[usize]) -> bool {
    a == b
        || !texts.is_empty() && (0..a.len()).all(|at| {
            let is_rest = at > 0 && texts.contains(&(at - 1));
            let is_text = is_rest && a[at - 1] == b[at - 1] && text_at(a, at - 1).has_address();
            a[at] == b[at] || is_text && unsafe { text_at(a, at - 1).bytes() == text_at(b, at - 1).bytes() }
        })
}

fn prefetch<T>(at: *const T) {
    unsafe { asm!("prfm pldl1keep, [{}]", in(reg) at, options(readonly, nostack, preserves_flags)) }
}

/// The high half of a slot. It's never 0.
fn tag(hash: u64) -> u64 {
    hash << 32 | 1 << 32
}

fn stop_if(cancel: &Cancel) -> Result<()> {
    if cancel.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
}

impl<'a> StoredTable<'a> {
    /// Puts together what all threads have.
    pub fn new(parts: Vec<Rows<'a>>, key: &KeyRows, hash_mask: u64, memory: &'a QueryMemory, cancel: &Cancel) -> Result<Self> {
        let rows = parts.iter().map(|part| part.count).sum::<usize>();
        if rows > u32::MAX as usize {
            return Err(too_many_rows());
        }
        let slot_count = (rows * 2).next_power_of_two().max(16);
        let mut reservations = vec![memory.reserve(slot_count * 8 + rows * key.width * 8)?];
        let mut keys: Vec<i64> = Vec::with_capacity(rows * key.width);
        for part in &parts {
            keys.extend(part.keys.bytes.as_chunks::<8>().0.iter().map(|bytes| i64::from_le_bytes(*bytes)));
        }
        let mut table = StoredTable {
            rows,
            different: 0,
            most_matches: 0,
            columns: vec![],
            matches: vec![],
            slots: vec![0; slot_count],
            shift: 64 - slot_count.ilog2(),
            hash_mask,
            keys,
            width: key.width,
            texts: key.texts.clone(),
            ends: vec![],
            _texts: vec![],
            _reservations: vec![],
        };
        let places = table.add_keys(memory, &mut reservations, cancel)?;
        for column in 0..parts.first().map_or(0, |part| part.columns.len()) {
            stop_if(cancel)?;
            let values: Vec<&Values> = parts.iter().map(|part| &part.columns[column]).collect();
            let kept = values[0].kept;
            let size = size_of_values(rows, kept.stored()) + rows.div_ceil(64) * 8;
            reservations.push(memory.reserve(size)?);
            let values = gather(&values, rows, places.as_deref());
            match kept {
                Kept::Column(number, _) => table.columns.push((number, values)),
                Kept::Match(other) => table.matches.push((other, values)),
            }
        }
        table._texts = parts.into_iter().map(|part| part.texts).collect();
        table._reservations = reservations;
        Ok(table)
    }

    fn key(&self, row: usize) -> &[i64] {
        &self.keys[row * self.width..][..self.width]
    }

    /// Fills the hash table. If some keys are the same, the rows get new places, which this returns for each of them. Keys stay in
    /// the order in which they come first.
    fn add_keys(&mut self, memory: &'a QueryMemory, reservations: &mut Vec<Reservation<'a>>, cancel: &Cancel) -> Result<Option<Vec<u32>>> {
        let hashes: Vec<u64> = (0..self.rows).map(|row| unsafe { hash(self.key(row), &self.texts) } & self.hash_mask).collect();
        // First, slots have the number of the key instead of its first row.
        let (mut firsts, mut counts, mut of): (Vec<u32>, Vec<u32>, Vec<u32>) = (vec![], vec![], Vec::with_capacity(self.rows));
        const AHEAD: usize = 16;
        for (row, hash) in hashes.iter().enumerate() {
            if row % (1 << 16) == 0 {
                stop_if(cancel)?;
            }
            if let Some(next) = hashes.get(row + AHEAD) {
                prefetch(&self.slots[self.first_slot(*next)]);
            }
            let mut at = self.first_slot(*hash);
            let number = loop {
                let slot = self.slots[at];
                if slot == 0 {
                    self.slots[at] = tag(*hash) | firsts.len() as u64;
                    firsts.push(row as u32);
                    counts.push(0);
                    break firsts.len() - 1;
                }
                let number = slot as u32 as usize;
                if slot >> 32 == tag(*hash) >> 32 && unsafe { is_same(self.key(row), self.key(firsts[number] as usize), &self.texts) } {
                    break number;
                }
                at = (at + 1) & (self.slots.len() - 1);
            };
            counts[number] += 1;
            of.push(number as u32);
        }
        (self.different, self.most_matches) = (firsts.len(), counts.iter().copied().max().unwrap_or(0) as usize);
        if self.different == self.rows {
            return Ok(None);
        }

        reservations.push(memory.reserve(self.rows * 4)?);
        self.ends = vec![0; self.rows];
        let mut end = 0;
        let mut starts: Vec<u32> = counts.iter().map(|count| {
            let start = end;
            end += count;
            self.ends[start as usize] = end;
            start
        }).collect();
        for slot in self.slots.iter_mut().filter(|slot| **slot != 0) {
            *slot = *slot >> 32 << 32 | starts[*slot as u32 as usize] as u64;
        }
        let place = |number: &u32| {
            let next = &mut starts[*number as usize];
            *next += 1;
            *next - 1
        };
        let places: Vec<u32> = of.iter().map(place).collect();
        let mut keys = vec![0; self.keys.len()];
        for (key, place) in self.keys.chunks_exact(self.width).zip(&places) {
            keys[*place as usize * self.width..][..self.width].copy_from_slice(key);
        }
        self.keys = keys;
        Ok(Some(places))
    }

    fn first_slot(&self, hash: u64) -> usize {
        (hash >> self.shift) as usize
    }

    /// Calls `found` with the number of each key that some rows have, and the first of these rows.
    ///
    /// # Safety
    /// The strings of the keys have to be there.
    pub unsafe fn look_up(&self, keys: &[i64], hashes: &mut Vec<u64>, mut found: impl FnMut(usize, u32)) {
        hashes.clear();
        hashes.extend(keys.chunks_exact(self.width).map(|key| {
            let hash = unsafe { hash(key, &self.texts) } & self.hash_mask;
            prefetch(&self.slots[self.first_slot(hash)]);
            hash
        }));
        for (number, (key, hash)) in keys.chunks_exact(self.width).zip(&*hashes).enumerate() {
            let mut at = self.first_slot(*hash);
            loop {
                let slot = self.slots[at];
                if slot == 0 {
                    break;
                }
                if slot >> 32 == tag(*hash) >> 32 && unsafe { is_same(key, self.key(slot as u32 as usize), &self.texts) } {
                    found(number, slot as u32);
                    break;
                }
                at = (at + 1) & (self.slots.len() - 1);
            }
        }
    }

    /// What's known about the values at a place in the keys, where either a number or a string starts.
    pub fn key_values(&self, at: usize) -> Option<KeyValues> {
        let numbers = || self.keys.iter().skip(at).step_by(self.width).copied();
        let are_few = self.rows <= FEW_KEYS;
        if self.texts.contains(&at) {
            let texts = || self.keys.chunks_exact(self.width).map(|key| text_at(key, at));
            // The strings stay for as long as the table.
            let bytes = |text: Text| unsafe { text.bytes() }.to_vec();
            let (min, max) = are_few.then(|| Some((texts().map(bytes).min()?, texts().map(bytes).max()?))).flatten()?;
            return Some(KeyValues::Texts(TextRange { from: Some(End::new(&min, true)), to: Some(End::new(&max, true)) }));
        }
        let (min, max) = numbers().fold(None, |range: Option<(i64, i64)>, number| {
            let (min, max) = range.unwrap_or((number, number));
            Some((min.min(number), max.max(number)))
        })?;
        let all = are_few.then(|| {
            let mut all: Vec<i64> = numbers().collect();
            all.sort_unstable();
            all.dedup();
            all.into()
        });
        Some(KeyValues::Numbers { min, max, all })
    }

    pub fn is_unique(&self) -> bool {
        self.ends.is_empty()
    }

    /// Where the rows end that have the same key as this one, which is the first of them.
    pub fn end(&self, first: u32) -> u32 {
        if self.is_unique() { first + 1 } else { self.ends[first as usize] }
    }

    /// How many rows a key has on average.
    pub fn matches_per_key(&self) -> f64 {
        self.rows as f64 / self.different.max(1) as f64
    }

    pub fn column(&self, number: usize) -> &StoredColumn {
        let column = self.columns.iter().find(|(other, _)| *other == number);
        &column.expect("knowing more about the columns never makes the query need others").1
    }

    /// Whether it makes a difference for the rest of the query which rows match, and not only that there are some.
    pub fn is_needed(&self) -> bool {
        !self.columns.is_empty() || !self.matches.is_empty() || !self.is_unique()
    }
}

/// Puts the values of all threads together, in their new places if there are any.
fn gather(parts: &[&Values], rows: usize, places: Option<&[u32]>) -> StoredColumn {
    let (kept, ty) = (parts[0].kept, parts[0].kept.stored());
    let mut values: Vec<u8> = Vec::with_capacity(size_of_values(rows, ty));
    match places {
        None => parts.iter().for_each(|part| values.extend_from_slice(&part.values.bytes)),
        Some(places) => {
            values.resize(rows * ty.width(), 0);
            let from = parts.iter().map(|part| &part.values.bytes[..]);
            match ty {
                ColumnType::Int32 => scatter::<4>(from, places, &mut values),
                ColumnType::Int64 => scatter::<8>(from, places, &mut values),
                ColumnType::Text => scatter::<16>(from, places, &mut values),
            }
        }
    }
    let has_nulls = parts.iter().any(|part| part.present.bytes.contains(&0));
    let valid = has_nulls.then(|| {
        let mut valid = vec![0u8; rows.div_ceil(64) * 8];
        let present = parts.iter().flat_map(|part| {
            let count = part.values.bytes.len() / ty.width();
            (0..count).map(|row| part.present.bytes.is_empty() || part.present.bytes[row] == 1)
        });
        for (row, is_present) in present.enumerate() {
            let place = places.map_or(row, |places| places[row] as usize);
            valid[place / 8] |= (is_present as u8) << (place % 8);
        }
        valid
    });
    let bounds = bounds(kept, &values, valid.as_deref());
    values.resize(size_of_values(rows, ty), 0);
    StoredColumn { values, valid, bounds }
}

/// The smallest and largest value, and whether some are null.
fn bounds(kept: Kept, values: &[u8], valid: Option<&[u8]>) -> Bounds {
    let nullable = valid.is_some();
    let ty = match kept {
        Kept::Match(_) => return Bounds::ANY,
        Kept::Column(_, Type::Text) => {
            let (min, max) = Column::widest(Type::Text);
            return Bounds { min, max, nullable };
        }
        Kept::Column(_, ty) => ty,
    };
    let number = |bytes: &[u8]| match ty.stored() {
        ColumnType::Int32 => i32::from_le_bytes(bytes.try_into().unwrap()) as i64,
        _ => i64::from_le_bytes(bytes.try_into().unwrap()),
    };
    let is_present = |row: usize| valid.is_none_or(|valid| valid[row / 8] >> (row % 8) & 1 == 1);
    let present = values.chunks_exact(ty.stored().width()).enumerate().filter(|(row, _)| is_present(*row)).map(|(_, bytes)| number(bytes));
    let numbers = present.map(|number| if ty.is_float() { float_order(number, ty.stored()) } else { number });
    let range = numbers.fold(None, |range: Option<(i64, i64)>, number| {
        let (min, max) = range.unwrap_or((number, number));
        Some((min.min(number), max.max(number)))
    });
    // Without any values, all bounds are right.
    let (min, max) = range.unwrap_or((0, 0));
    Bounds { min, max, nullable }
}

fn scatter<'a, const WIDTH: usize>(from: impl Iterator<Item = &'a [u8]>, places: &[u32], to: &mut [u8]) {
    let to = to.as_chunks_mut::<WIDTH>().0;
    from.flat_map(|part| part.as_chunks::<WIDTH>().0).zip(places).for_each(|(value, place)| to[*place as usize] = *value);
}
