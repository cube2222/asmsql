//! Finds the number of a key in a stored table. There are several ways to do that, and which one it is gets decided once all rows are
//! there:
//!
//! - If every number from the smallest key to the largest one exists, it only has to be subtracted.
//! - If there aren't too many other numbers in between, a bitmap says which ones exist, and how many come before every 64 of them.
//! - All other keys that are a single number go to a hash table that has these numbers.
//! - If a key has several numbers, and one of them already says what the others are, only that one has to be found. See `parts.rs`.
//! - Everything else goes to a hash table with a part of the hash, and the number of the key. So most lookups only have to compare a
//!   single key.

use super::{
    JoinOptions,
    building::{Building, List, prefix_sums},
    filter::KeyFilter,
    parts::Part,
    places::Places,
};
use crate::{Result, choice::Choice, kernels::key_finder, limit::Reservation, sink::BATCH};
use compiler::{KEYS_IN_BUCKET, KeyBucket, KeyFindFn, KeyFinder, KeyShape, KeyState, ROWS_PER_STEP};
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
    Part(Part),
    Hashes { hash: KeyFindFn, find: KeyFindFn, passed: KeyFinder, find_passed: OnceLock<KeyFindFn>, filter: KeyFilter<'a> },
}

// Nobody changes what the pointers are to.
unsafe impl Send for Index<'_> {}
unsafe impl Sync for Index<'_> {}

/// Memory for a batch of keys, for each thread.
pub struct Found {
    hashes: Vec<u64>,
    /// The number in the table for each key that was found. Others have any number.
    pub matches: Vec<u32>,
    /// Which keys were found.
    pub keys: Vec<u32>,
    choice: Choice,
    /// Of each key, the part that is looked up.
    parts: Vec<i64>,
    /// For keys that could be [on disk](super::on_disk).
    pub other_hashes: Vec<u64>,
    pub possible: Vec<(u32, u16)>,
}

impl Found {
    /// For a batch whose matches are known. There's one more than the number of each, or 0 if there's none. Returns how many there are.
    ///
    /// # Safety
    /// There has to be something for up to 8 more rows.
    pub unsafe fn keep_known(&mut self, matches: *const u32, count: usize) -> usize {
        if count == 0 {
            return 0;
        }
        self.matches.resize(BATCH + ROWS_PER_STEP, 0);
        self.keys.resize(BATCH + ROWS_PER_STEP, 0);
        let mut state = KeyState { stored: matches.cast(), matches: self.matches.as_mut_ptr(), found: self.keys.as_mut_ptr(), ..NO_KEYS };
        let kept = unsafe { key_finder(KeyFinder::Known)(&mut state, count) as usize };
        // Rows that don't exist can have a match as well.
        let others = self.keys[..kept].iter().rev().take_while(|row| **row as usize >= count).count();
        kept - others
    }
}

impl Default for Found {
    fn default() -> Self {
        Found { hashes: vec![], matches: vec![], keys: vec![], choice: KeyFilter::choice(), parts: vec![], other_hashes: vec![], possible: vec![] }
    }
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

impl<'m> Index<'m> {
    /// The strings of the keys have to stay for as long as this is used.
    pub fn new(building: &Building<'_, 'm>, width: usize, texts: &[usize], &JoinOptions { tables, filters, hash_mask, .. }: &JoinOptions) -> Result<(Self, Places<'m>)> {
        let shape = KeyShape { width, texts: texts.to_vec(), hash_mask };
        if building.rows == 0 || tables == Tables::Hashes {
            return Index::hash_table(building, shape, filters);
        }
        let most = |keys: usize| match tables {
            Tables::Adaptive => SMALL_RANGE.max(GAPS.saturating_mul(keys)),
            Tables::Bitmaps => LARGEST_RANGE,
            Tables::Keys | Tables::Hashes => 0,
        };
        // The smallest number, and how many there are up to the largest one, unless that's too many.
        let range = |at: usize| {
            let (min, max) = building.key_range(at).expect("there are rows");
            usize::try_from(max as i128 - min as i128 + 1).ok().filter(|range| *range <= most(building.rows)).map(|range| (min, range))
        };
        if width > 1 {
            return Index::by_part(building, &shape, range, most)?.map_or_else(|| Index::hash_table(building, shape, filters), Ok);
        }
        if let Some((min, numbers)) = range(0)
            && let Some((index, numbers)) = Index::numbered(building, (0, 1), min, numbers, most)?
        {
            let keys = index.keys;
            return Ok((index, Places::new(building, Some(numbers), keys)?));
        }
        Index::key_table(building, building.key_range(0).expect("there are rows"), shape, filters)
    }

    /// Finds keys by one of their numbers, given which one of how many. Also returns the number of the key for each row. `None` if there are more numbers between the smallest and
    /// the largest one than there may be for so many different ones.
    pub(super) fn numbered(building: &Building<'_, 'm>, (at, width): (usize, usize), min: i64, range: usize, most: impl Fn(usize) -> usize) -> Result<Option<(Self, List<'m, u32>)>> {
        // Each thread has bits of its own, unless that takes much more memory than the rows.
        let len = range.div_ceil(64);
        let threads = building.threads.min((2 * building.rows).max(SMALL_RANGE / 64) / len).max(1);
        let groups = building.groups(threads);
        let bits = groups.iter().map(|_| building.list::<u64>(len)).collect::<Result<Vec<_>>>()?;
        building.in_parallel(building.rows, groups.iter().zip(&bits), |(chunks, bits)| {
            let bits = unsafe { bits.part(0..len) };
            bits.fill(0);
            for key in chunks.iter().flat_map(|(_, chunk)| chunk.keys.iter().skip(at).step_by(width)) {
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
            let (mut found, mut own) = (Found::default(), vec![]);
            for (number, keys) in chunk.keys.chunks(BATCH * width).enumerate() {
                let first = first + number * BATCH;
                let keys = if width == 1 { keys } else {
                    own.clear();
                    own.extend(keys.iter().skip(at).step_by(width));
                    &own[..]
                };
                let numbers = unsafe { numbers.part(first..first + keys.len()) };
                if has_all {
                    numbers.iter_mut().zip(keys).for_each(|(number, key)| *number = key.wrapping_sub(min) as u32);
                } else {
                    unsafe { index.find(keys, keys.len(), &mut found) };
                    numbers.copy_from_slice(&found.matches[..keys.len()]);
                }
            }
        })?;
        Ok(Some((index, numbers)))
    }

    /// Roughly how many nanoseconds it takes to look up a key.
    pub fn guess(&self) -> f64 {
        let size = size_of_val(&self.words[..]) + size_of_val(&self.slots[..]) + size_of_val(&self.buckets[..]);
        let is_cached = size <= CACHE;
        match self.finder {
            Finder::Numbers(_) => if is_cached { 1.5 } else { 4.0 },
            Finder::Part(_) => if is_cached { 3.0 } else { 6.0 },
            Finder::Hashes { .. } => if is_cached { 3.0 } else { 8.0 },
        }
    }

    /// If there's nothing to find.
    pub fn nothing() -> Self {
        Index { keys: 0, finder: Finder::Numbers(key_finder(KeyFinder::Range)), state: NO_KEYS, words: vec![], slots: vec![], buckets: vec![], stored: vec![], _reservations: vec![] }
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
        if self.keys == 0 {
            return 0;
        }
        let mut state = KeyState {
            keys: keys.as_ptr(),
            hashes: found.hashes.as_mut_ptr(),
            matches: found.matches.as_mut_ptr(),
            found: found.keys.as_mut_ptr(),
            ..self.state
        };
        let (hash, find, passed, find_passed, filter) = match &self.finder {
            Finder::Numbers(find) => return unsafe { find(&mut state, count) as usize },
            Finder::Part(part) => return unsafe { part.find(&mut state, keys, count, &self.stored, &mut found.parts) },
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
