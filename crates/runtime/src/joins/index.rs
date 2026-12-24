//! Finds the number of a key in a stored table. There are three ways to do that, and which one it is gets decided once all rows are
//! there:
//!
//! - If every number from the smallest key to the largest one exists, it only has to be subtracted.
//! - If there aren't too many other numbers in between, a bitmap says which ones exist, and how many come before every 64 of them.
//! - Everything else is a hash table. A slot takes 8 bytes: a part of the hash, and the number of the key. So most lookups only have
//!   to compare a single key.

use super::{
    JoinOptions,
    building::{Building, List, prefix_sums},
    filter::{Choice, KeyFilter, KeyFilters},
};
use crate::{Result, kernels::key_finder, limit::Reservation, sink::BATCH};
use compiler::{BUCKET, KeyFindFn, KeyFinder, KeyRows, KeyShape, KeyState, ROWS_PER_STEP, Text};
use std::{
    ops::Range,
    ptr::{null, null_mut},
    sync::{
        OnceLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Instant,
};

/// Which kinds of tables there are. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tables {
    /// Whatever is the fastest.
    Adaptive,
    Bitmaps,
    Hashes,
}

/// With more numbers than this from the smallest to the largest key, for each key, a hash table is faster than a bitmap.
const GAPS: usize = 100;
/// Unless there are so few numbers that a bitmap is in the cache anyway.
const SMALL_RANGE: usize = 1 << 20;
/// The most for tests.
const LARGEST_RANGE: usize = 1 << 26;

pub struct Index<'a> {
    /// How many different keys there are.
    pub keys: usize,
    finder: Finder<'a>,
    /// What the kernels need to know about the table.
    state: KeyState,
    /// What the state has pointers to.
    _words: Vec<[u64; 2]>,
    _slots: Vec<u64>,
    _stored: Vec<i64>,
    _reservations: Vec<Reservation<'a>>,
}

/// The kernels for a table.
enum Finder<'a> {
    Numbers(KeyFindFn),
    Hashes { width: usize, hash: KeyFindFn, slots: KeyFindFn, filter: KeyFilter<'a>, passed_slots: OnceLock<KeyFindFn>, shape: KeyShape },
}

// Nobody changes what the pointers are to.
unsafe impl Send for Index<'_> {}
unsafe impl Sync for Index<'_> {}

/// Memory for a batch of keys, for each thread.
#[derive(Default)]
pub struct Found {
    hashes: Vec<u64>,
    /// The number in the table for each key that was found. Others have any number.
    pub matches: Vec<u32>,
    /// Which keys were found.
    pub keys: Vec<u32>,
    choice: Choice,
}

const NO_KEYS: KeyState = KeyState {
    keys: null(),
    hashes: null_mut(),
    matches: null_mut(),
    found: null_mut(),
    min: 0,
    range: 0,
    words: null(),
    slots: null(),
    mask: 0,
    stored: null(),
    passed: 0,
};

/// The number of the key for each row of a table. `None` if all keys are different, and have the number of their row.
type Numbers<'m> = Option<List<'m, u32>>;

impl<'m> Index<'m> {
    /// The strings of the keys have to stay for as long as this is used.
    pub fn new(building: &Building<'_, 'm>, key: &KeyRows, &JoinOptions { tables, filters, hash_mask, .. }: &JoinOptions) -> Result<(Self, Numbers<'m>)> {
        let shape = KeyShape { width: key.width, texts: key.texts.clone(), hash_mask };
        if key.width == 1 && key.texts.is_empty() && building.rows > 0 && tables != Tables::Hashes {
            let ranges = building.chunks.iter().map(|(_, chunk)| chunk.range);
            let (min, max) = ranges.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))).expect("there are rows");
            let numbers = (max as i128 - min as i128 + 1) as u128;
            let most = |keys: usize| if tables == Tables::Bitmaps { LARGEST_RANGE } else { SMALL_RANGE.max(GAPS.saturating_mul(keys)) };
            if numbers <= most(building.rows) as u128
                && let Some(index) = Index::bitmap(building, min, numbers as usize, most)?
            {
                return Ok(index);
            }
        }
        Index::hash_table(building, shape, filters)
    }

    /// `None` if there are more numbers than there may be for so many different keys.
    fn bitmap(building: &Building<'_, 'm>, min: i64, range: usize, most: impl Fn(usize) -> usize) -> Result<Option<(Self, Numbers<'m>)>> {
        // Each thread has bits of its own, unless that takes much more memory than the rows.
        let len = range.div_ceil(64);
        let threads = building.threads.min((2 * building.rows).max(SMALL_RANGE / 64) / len).max(1);
        let groups = building.groups(threads);
        let bits = groups.iter().map(|_| building.zeros::<u64>(len)).collect::<Result<Vec<_>>>()?;
        building.in_parallel(building.rows, groups.iter().zip(&bits), |(chunks, bits)| {
            let bits = unsafe { bits.part(0..len) };
            for key in chunks.iter().flat_map(|(_, chunk)| &chunk.keys) {
                let bit = key.wrapping_sub(min) as usize;
                bits[bit / 64] |= 1 << (bit % 64);
            }
        })?;
        // One more has no bits, for keys that are smaller or larger than all of these.
        let words = building.list::<[u64; 2]>(len + 1)?;
        unsafe { words.set(len, [0; 2]) };
        let counts = building.each_range(len, |_, range| {
            let mut count = 0;
            for at in range {
                let all = bits.iter().fold(0, |all, bits| all | unsafe { bits.get(at) });
                unsafe { words.set(at, [all, count as u64]) };
                count += all.count_ones() as usize;
            }
            count
        })?;
        let (before, keys) = prefix_sums(&counts);
        if range > most(keys) {
            return Ok(None);
        }
        building.each_range(len, |number, range| {
            let words = unsafe { words.part(range) };
            words.iter_mut().for_each(|[_, count]| *count = count.wrapping_add(before[number] as u64).wrapping_sub(1));
        })?;

        let (words, reservation) = unsafe { words.finish() };
        let has_all = keys == range;
        let finder = if has_all { KeyFinder::Range } else { KeyFinder::Bitmap };
        let state = KeyState { min, range: range as u64, words: words.as_ptr(), ..NO_KEYS };
        let index = Index {
            keys,
            finder: Finder::Numbers(key_finder(finder)),
            state,
            _words: if has_all { vec![] } else { words },
            _slots: vec![],
            _stored: vec![],
            _reservations: if has_all { vec![] } else { vec![reservation] },
        };
        let numbers = building.list(building.rows)?;
        building.each_chunk(|first, chunk| {
            let mut found = Found::default();
            for (number, keys) in chunk.keys.chunks(BATCH).enumerate() {
                let first = first + number * BATCH;
                let numbers = unsafe { numbers.part(first..first + keys.len()) };
                if has_all {
                    numbers.iter_mut().zip(keys).for_each(|(number, key)| *number = key.wrapping_sub(min) as u32);
                } else {
                    unsafe { index.find(keys, keys.len(), &mut found) };
                    numbers.copy_from_slice(&found.matches[..keys.len()]);
                }
            }
        })?;
        Ok(Some((index, Some(numbers))))
    }

    /// All threads fill the same table. Whoever is the first one to change an empty slot has it.
    fn hash_table(building: &Building<'_, 'm>, shape: KeyShape, filters: KeyFilters) -> Result<(Self, Numbers<'m>)> {
        let (rows, width) = (building.rows, shape.width);
        let stored = building.list::<i64>(rows * width)?;
        building.each_chunk(|first, chunk| {
            let to = unsafe { stored.part(first * width..(first + chunk.rows) * width) };
            to.copy_from_slice(&chunk.keys);
        })?;
        let slots = building.zeros::<u64>((rows * 2).next_power_of_two().max(BUCKET))?;
        let mask = slots.len() as u64 - 1;
        let numbers = building.list::<u32>(rows)?;
        let hash = key_finder(KeyFinder::Hash(shape.clone()));
        let adding = Adding { shape: &shape, stored: &stored, slots: unsafe { &*(slots.part(0..slots.len()) as *mut [u64] as *const [AtomicU64]) }, numbers: &numbers };
        let repeated = building.each_chunk(|first, chunk| {
            let mut hashes = vec![0; BATCH];
            let mut repeated = 0;
            for start in (0..chunk.rows).step_by(BATCH) {
                let (row, count) = (first + start, BATCH.min(chunk.rows - start));
                let keys = unsafe { stored.as_ptr().add(row * width) };
                let mut state = KeyState { keys, hashes: hashes.as_mut_ptr(), slots: slots.as_ptr(), mask, ..NO_KEYS };
                unsafe { hash(&mut state, count) };
                repeated += match width {
                    1 => adding.add::<1>(row, &hashes[..count]),
                    2 => adding.add::<2>(row, &hashes[..count]),
                    _ => adding.add::<0>(row, &hashes[..count]),
                };
            }
            repeated
        })?;
        let keys = rows - repeated.iter().sum::<usize>();
        let (stored, numbers) = if keys == rows { (stored, None) } else { (renumber(building, width, &stored, &slots, &numbers, keys)?, Some(numbers)) };

        let ((slots, slots_memory), (stored, stored_memory)) = unsafe { (slots.finish(), stored.finish()) };
        let index = Index {
            keys,
            finder: Finder::Hashes {
                width,
                hash,
                slots: key_finder(KeyFinder::Slots(shape.clone())),
                filter: KeyFilter::new(keys, filters, building.memory),
                passed_slots: OnceLock::new(),
                shape,
            },
            state: KeyState { slots: slots.as_ptr(), mask, stored: stored.as_ptr(), ..NO_KEYS },
            _words: vec![],
            _slots: slots,
            _stored: stored,
            _reservations: vec![slots_memory, stored_memory],
        };
        Ok((index, numbers))
    }

    /// Looks up the first keys, but not more than a batch. Returns how many of them were found.
    ///
    /// # Safety
    /// The strings of the keys have to be there.
    pub unsafe fn find(&self, keys: &[i64], count: usize, found: &mut Found) -> usize {
        assert!(count <= BATCH);
        if count == 0 {
            return 0;
        }
        found.hashes.resize(BATCH, 0);
        found.matches.resize(BATCH + ROWS_PER_STEP, 0);
        found.keys.resize(BATCH + ROWS_PER_STEP, 0);
        let mut state = KeyState {
            keys: keys.as_ptr(),
            hashes: found.hashes.as_mut_ptr(),
            matches: found.matches.as_mut_ptr(),
            found: found.keys.as_mut_ptr(),
            ..self.state
        };
        let Finder::Hashes { hash, slots, filter, passed_slots, shape, .. } = &self.finder else {
            let Finder::Numbers(finder) = self.finder else { unreachable!("there are only two kinds") };
            return unsafe { finder(&mut state, count) as usize };
        };
        let words = filter.get(&found.choice, |keys, words, add| unsafe { self.hash_stored(keys, words, add) });
        let start = Instant::now();
        let len = match words {
            None => unsafe {
                hash(&mut state, count);
                slots(&mut state, count)
            },
            Some(words) => unsafe {
                (state.slots, state.mask) = (words.as_ptr().cast(), words.len() as u64 - 1);
                hash(&mut state, count);
                state.passed = key_finder(KeyFinder::Filter)(&mut state, count);
                (state.slots, state.mask) = (self.state.slots, self.state.mask);
                let slots = passed_slots.get_or_init(|| key_finder(KeyFinder::PassedSlots(shape.clone())));
                slots(&mut state, count)
            },
        };
        filter.measure(&mut found.choice, start, count, len as usize);
        len as usize
    }

    /// Passes on the hashes of some keys in the table, and gets their words of the filter into the cache.
    ///
    /// # Safety
    /// The strings of the keys have to be there.
    unsafe fn hash_stored(&self, keys: Range<usize>, words: &[AtomicU64], add: &mut dyn FnMut(&[u64])) {
        let Finder::Hashes { width, hash, .. } = &self.finder else { unreachable!("only hash tables have a filter") };
        let mut hashes = [0; BATCH];
        for first in keys.clone().step_by(BATCH) {
            let count = BATCH.min(keys.end - first);
            let stored = unsafe { self.state.stored.add(first * width) };
            let mut state = KeyState { keys: stored, hashes: hashes.as_mut_ptr(), slots: words.as_ptr().cast(), mask: words.len() as u64 - 1, ..NO_KEYS };
            unsafe { hash(&mut state, count) };
            add(&hashes[..count]);
        }
    }
}

/// Adds keys to a hash table, on several threads.
struct Adding<'a, 'm> {
    shape: &'a KeyShape,
    stored: &'a List<'m, i64>,
    slots: &'a [AtomicU64],
    numbers: &'a List<'m, u32>,
}

impl Adding<'_, '_> {
    /// Adds the keys of some rows to the hash table, and writes down which row has the same key as each of them, and is in the table.
    /// Returns how many have the key of another row. `WIDTH` is how many numbers a key has, or 0 if it's some other number.
    fn add<const WIDTH: usize>(&self, first: usize, hashes: &[u64]) -> usize {
        let width = if WIDTH == 0 { self.shape.width } else { WIDTH };
        let key = |row: usize| unsafe { std::slice::from_raw_parts(self.stored.as_ptr().add(row * width), width) };
        let is_same = |a: usize, b: usize| key(a) == key(b) || !self.shape.texts.is_empty() && unsafe { is_same_text(key(a), key(b), &self.shape.texts) };
        let mask = self.slots.len() - 1;
        let mut repeated = 0;
        for (i, hash) in hashes.iter().enumerate() {
            let row = first + i;
            let mut at = *hash as usize & mask & !(BUCKET - 1);
            let owner = loop {
                let mut slot = self.slots[at].load(Relaxed);
                if slot == 0 {
                    match self.slots[at].compare_exchange(0, *hash >> 32 << 32 | (row as u64 + 1), Relaxed, Relaxed) {
                        Ok(_) => break row,
                        Err(other) => slot = other,
                    }
                }
                let owner = slot as u32 as usize - 1;
                if slot >> 32 == *hash >> 32 && is_same(owner, row) {
                    repeated += 1;
                    break owner;
                }
                at = (at + 1) & mask;
            };
            unsafe { self.numbers.set(row, owner as u32) };
        }
        repeated
    }
}

/// Whether two keys with different numbers still are the same, because these are the addresses of the same strings.
///
/// # Safety
/// The strings have to be there.
unsafe fn is_same_text(a: &[i64], b: &[i64], texts: &[usize]) -> bool {
    let text = |key: &[i64], at: usize| Text { first: key[at] as u64, rest: key[at + 1] as u64 };
    (0..a.len()).all(|at| {
        let is_address = at > 0 && texts.contains(&(at - 1)) && a[at - 1] == b[at - 1] && text(a, at - 1).has_address();
        a[at] == b[at] || is_address && unsafe { text(a, at - 1).bytes() == text(b, at - 1).bytes() }
    })
}

/// If some rows have the same key, only one of them has it in the table. This numbers the different keys, in the order of these rows.
/// At first, `numbers` says which one of them each row belongs to. Returns the keys by their number.
fn renumber<'m>(building: &Building<'_, 'm>, width: usize, stored: &List<'m, i64>, slots: &List<u64>, numbers: &List<u32>, keys: usize) -> Result<List<'m, i64>> {
    let has_key = |row: usize| unsafe { numbers.get(row) } as usize == row;
    let counts = building.each_range(building.rows, |_, rows| rows.filter(|row| has_key(*row)).count())?;
    let (before, _) = prefix_sums(&counts);
    let (new, only) = (building.list::<u32>(building.rows)?, building.list::<i64>(keys * width)?);
    building.each_range(building.rows, |part, rows| {
        for (i, row) in rows.filter(|row| has_key(*row)).enumerate() {
            let number = before[part] + i;
            unsafe {
                new.set(row, number as u32);
                only.part(number * width..(number + 1) * width).copy_from_slice(stored.read(row * width..(row + 1) * width));
            }
        }
    })?;
    building.each_range(building.rows, |_, rows| {
        unsafe { numbers.part(rows) }.iter_mut().for_each(|number| *number = unsafe { new.get(*number as usize) });
    })?;
    building.each_range(slots.len(), |_, range| {
        for slot in unsafe { slots.part(range) }.iter_mut().filter(|slot| **slot != 0) {
            *slot = *slot >> 32 << 32 | (unsafe { new.get(*slot as u32 as usize - 1) } as u64 + 1);
        }
    })?;
    Ok(only)
}
