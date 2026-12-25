//! Finds the number of a key in a stored table. There are several ways to do that, and which one it is gets decided once all rows are
//! there:
//!
//! - If every number from the smallest key to the largest one exists, it only has to be subtracted.
//! - If there aren't too many other numbers in between, a bitmap says which ones exist, and how many come before every 64 of them.
//! - All other keys that are a single number go to a hash table that has these numbers.
//! - Everything else goes to a hash table with a part of the hash, and the number of the key. So most lookups only have to compare a
//!   single key.

use super::{
    JoinOptions,
    building::{Building, List, prefix_sums},
    filter::{Choice, KeyFilter},
};
use crate::{Result, kernels::key_finder, limit::Reservation, sink::BATCH};
use compiler::{KEYS_IN_BUCKET, KeyBucket, KeyFindFn, KeyFinder, KeyRows, KeyShape, KeyState, ROWS_PER_STEP};
use std::{
    ptr::{null, null_mut},
    sync::{OnceLock, atomic::AtomicU64},
    time::Instant,
};

/// Which kinds of tables there are. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Tables {
    /// Whatever is the fastest.
    Adaptive,
    /// Those with bitmaps wherever that's possible.
    Bitmaps,
    /// Hash tables, with the keys themselves if possible.
    Keys,
    /// Hash tables with a part of the hash.
    Hashes,
}

/// With more numbers than this from the smallest to the largest key, for each key, a hash table is faster than a bitmap.
const GAPS: usize = 100;
/// Unless there are so few numbers that a bitmap is in the cache anyway.
const SMALL_RANGE: usize = 1 << 20;
/// Lookups in larger tables, in bytes, take longer.
const CACHE: usize = 2 << 20;
/// The most for tests.
const LARGEST_RANGE: usize = 1 << 26;

pub struct Index<'a> {
    /// How many different keys there are.
    pub keys: usize,
    pub(super) finder: Finder<'a>,
    /// What the kernels need to know about the table.
    pub(super) state: KeyState,
    /// What the state has pointers to. Only some of it is used by each kind of table.
    pub(super) words: Vec<[u64; 2]>,
    pub(super) slots: Vec<u64>,
    pub(super) buckets: Vec<KeyBucket>,
    pub(super) stored: Vec<i64>,
    pub(super) _reservations: Vec<Reservation<'a>>,
}

/// The kernels for a table.
pub(super) enum Finder<'a> {
    Numbers(KeyFindFn),
    Hashes { hash: KeyFindFn, find: KeyFindFn, passed: KeyFinder, find_passed: OnceLock<KeyFindFn>, filter: KeyFilter<'a> },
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

pub(super) const NO_KEYS: KeyState = KeyState {
    keys: null(),
    hashes: null_mut(),
    matches: null_mut(),
    found: null_mut(),
    min: 0,
    range: 0,
    words: null(),
    slots: null(),
    mask: 0,
    none: 0,
    stored: null(),
    passed: 0,
};

/// The number of the key for each row of a table. `None` if all keys are different, and have the number of their row.
pub(super) type Numbers<'m> = Option<List<'m, u32>>;

impl<'m> Index<'m> {
    /// The strings of the keys have to stay for as long as this is used.
    pub fn new(building: &Building<'_, 'm>, key: &KeyRows, &JoinOptions { tables, filters, hash_mask, .. }: &JoinOptions) -> Result<(Self, Numbers<'m>)> {
        let shape = KeyShape { width: key.width, texts: key.texts.clone(), hash_mask };
        if key.width != 1 || building.rows == 0 || tables == Tables::Hashes {
            return Index::hash_table(building, shape, filters);
        }
        let (min, max) = building.key_range(0).expect("there are rows");
        let numbers = (max as i128 - min as i128 + 1) as u128;
        let most = |keys: usize| match tables {
            Tables::Adaptive => SMALL_RANGE.max(GAPS.saturating_mul(keys)),
            Tables::Bitmaps => LARGEST_RANGE,
            Tables::Keys | Tables::Hashes => 0,
        };
        if numbers <= most(building.rows) as u128
            && let Some(index) = Index::bitmap(building, min, numbers as usize, most)?
        {
            return Ok(index);
        }
        Index::key_table(building, (min, max), shape, filters)
    }

    /// `None` if there are more numbers than there may be for so many different keys.
    fn bitmap(building: &Building<'_, 'm>, min: i64, range: usize, most: impl Fn(usize) -> usize) -> Result<Option<(Self, Numbers<'m>)>> {
        // Each thread has bits of its own, unless that takes much more memory than the rows.
        let len = range.div_ceil(64);
        let threads = building.threads.min((2 * building.rows).max(SMALL_RANGE / 64) / len).max(1);
        let groups = building.groups(threads);
        let bits = groups.iter().map(|_| building.list::<u64>(len)).collect::<Result<Vec<_>>>()?;
        building.in_parallel(building.rows, groups.iter().zip(&bits), |(chunks, bits)| {
            let bits = unsafe { bits.part(0..len) };
            bits.fill(0);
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
            words: if has_all { vec![] } else { words },
            slots: vec![],
            buckets: vec![],
            stored: vec![],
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

    /// Roughly how many nanoseconds it takes to look up a key.
    pub fn guess(&self) -> f64 {
        let size = size_of_val(&self.words[..]) + size_of_val(&self.slots[..]) + size_of_val(&self.buckets[..]);
        let is_cached = size <= CACHE;
        match self.finder {
            Finder::Numbers(_) => if is_cached { 1.5 } else { 4.0 },
            Finder::Hashes { .. } => if is_cached { 3.0 } else { 8.0 },
        }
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
        let (hash, find, passed, find_passed, filter) = match &self.finder {
            Finder::Numbers(find) => return unsafe { find(&mut state, count) as usize },
            Finder::Hashes { hash, find, passed, find_passed, filter } => (hash, find, passed, find_passed, filter),
        };
        let words = filter.get(&found.choice, |part, parts, words, add| unsafe { self.hash_stored(part, parts, words, add) });
        let start = Instant::now();
        let len = match words {
            None => unsafe {
                hash(&mut state, count);
                find(&mut state, count)
            },
            Some(words) => unsafe {
                (state.slots, state.mask) = (words.as_ptr().cast(), words.len() as u64 - 1);
                hash(&mut state, count);
                state.passed = key_finder(KeyFinder::Filter)(&mut state, count);
                (state.slots, state.mask) = (self.state.slots, self.state.mask);
                find_passed.get_or_init(|| key_finder(passed.clone()))(&mut state, count)
            },
        };
        filter.measure(&mut found.choice, start, count, len as usize);
        len as usize
    }

    /// Passes on the hashes of one of several parts of the keys in the table, and gets their words of the filter into the cache.
    ///
    /// # Safety
    /// The strings of the keys have to be there.
    unsafe fn hash_stored(&self, part: usize, parts: usize, words: &[AtomicU64], add: &mut dyn FnMut(&[u64])) {
        let Finder::Hashes { hash, .. } = &self.finder else { unreachable!("only hash tables have a filter") };
        let mut hashes = [0; BATCH];
        let mut add = |keys: *const i64, count: usize| {
            let mut state = KeyState { keys, hashes: hashes.as_mut_ptr(), slots: words.as_ptr().cast(), mask: words.len() as u64 - 1, ..NO_KEYS };
            unsafe { hash(&mut state, count) };
            add(&hashes[..count]);
        };
        if self.buckets.is_empty() {
            let width = self.stored.len() / self.keys;
            part_of(&self.stored, part, parts, width).chunks(BATCH * width).for_each(|keys| add(keys.as_ptr(), keys.len() / width));
            return;
        }
        let mut keys: Vec<i64> = Vec::with_capacity(BATCH);
        for buckets in part_of(&self.buckets, part, parts, 1).chunks(BATCH / KEYS_IN_BUCKET) {
            keys.clear();
            keys.extend(buckets.iter().flat_map(|bucket| bucket.keys).filter(|key| *key != 0).map(|key| key as i64 ^ self.state.none));
            if !keys.is_empty() {
                add(keys.as_ptr(), keys.len());
            }
        }
    }
}

/// One of several parts of a list, whose sizes are multiples of `size`.
fn part_of<T>(list: &[T], part: usize, parts: usize, size: usize) -> &[T] {
    let start = |part: usize| list.len() / size * part / parts * size;
    &list[start(part)..start(part + 1)]
}
