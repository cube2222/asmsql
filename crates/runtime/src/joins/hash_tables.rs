//! Fills the hash tables for keys. All threads fill the same one: whoever is the first to change an empty place has it.
//!
//! At first, the number of a key is the one of the row that added it. If some rows have the same key, the different ones get new
//! numbers after that, and if they are far fewer than the rows, they also move to a smaller table.

use super::{
    building::{Building, List, prefix_sums},
    filter::{KeyFilter, KeyFilters},
    index::{Finder, Index, NO_KEYS},
    places::Places,
};
use crate::{Result, kernels::key_finder, sink::BATCH};
use compiler::{BUCKET, Bytes, KEYS_IN_BUCKET, KeyBucket, KeyFindFn, KeyFinder, KeyShape, KeyState, hash_key};
use std::sync::{
    OnceLock,
    atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
};

const WORDS_IN_BUCKET: usize = size_of::<KeyBucket>() / 8;

/// If a table for only the different keys is smaller by this factor, it's worth moving them there.
const SMALLER: usize = 4;

/// At most three keys in each on average, and always an empty place somewhere.
fn bucket_count(keys: usize) -> usize {
    (keys / 3 + 1).next_power_of_two()
}

/// At most half of them have a key.
fn slot_count(keys: usize) -> usize {
    (keys * 2).next_power_of_two().max(BUCKET)
}

impl<'m> Index<'m> {
    /// A table that has the keys themselves, which are a single number between these two.
    pub(super) fn key_table(building: &Building<'_, 'm>, (min, max): (i64, i64), shape: KeyShape, filters: KeyFilters) -> Result<(Self, Places<'m>)> {
        let is_key = |number: &i64| building.chunks.iter().any(|(_, chunk)| chunk.keys.contains(number));
        let none = min.checked_sub(1).or(max.checked_add(1)).or_else(|| (0..).find(|number| !is_key(number)));
        let none = none.expect("there are more numbers than rows");
        let mut buckets = building.defaults::<KeyBucket>(bucket_count(building.rows))?;
        let numbers = building.list::<u32>(building.rows)?;
        let hash = key_finder(KeyFinder::Hash(shape.clone()));
        let table = KeyTable::new(&buckets);
        let repeated = building.each_chunk(|first, chunk| {
            let mut hashes = vec![0; BATCH];
            let mut repeated = 0;
            for (number, keys) in chunk.keys.chunks(BATCH).enumerate() {
                let mut state = KeyState { keys: keys.as_ptr(), hashes: hashes.as_mut_ptr(), slots: buckets.as_ptr().cast(), mask: table.mask(), ..NO_KEYS };
                unsafe { hash(&mut state, keys.len()) };
                for (i, (key, hash)) in keys.iter().zip(&hashes).enumerate() {
                    let row = first + number * BATCH + i;
                    let owner = table.add((key ^ none) as u64, *hash, row as u32);
                    repeated += (owner != row as u32) as usize;
                    unsafe { numbers.set(row, owner) };
                }
            }
            repeated
        })?;
        let keys = building.rows - repeated.iter().sum::<usize>();
        let mut numbers = Some(numbers);
        if keys == building.rows {
            numbers = None;
        } else if let Some(numbers) = &numbers {
            let new = renumber(building, numbers, |_, _| {})?;
            let smaller = (bucket_count(keys) * SMALLER <= buckets.len()).then(|| building.defaults::<KeyBucket>(bucket_count(keys))).transpose()?;
            let other = smaller.as_ref().map(KeyTable::new);
            building.each_range(buckets.len(), |_, range| {
                for bucket in unsafe { buckets.part(range) } {
                    let numbers = bucket.first.iter_mut().chain([&mut bucket.last]);
                    for (key, number) in bucket.keys.iter().zip(numbers).filter(|(key, _)| **key != 0) {
                        let new = unsafe { new.get(*number as usize - 1) };
                        match &other {
                            None => *number = new + 1,
                            Some(other) => {
                                other.add(*key, hash_key(&[*key as i64 ^ none]) & shape.hash_mask, new);
                            }
                        }
                    }
                }
            })?;
            if let Some(smaller) = smaller {
                buckets = smaller;
            }
        }
        let mask = KeyTable::new(&buckets).mask();
        let (buckets, reservation) = unsafe { buckets.finish() };
        let index = Index {
            keys,
            finder: Finder::Hashes {
                hash,
                find: key_finder(KeyFinder::Keys),
                passed: KeyFinder::PassedKeys,
                find_passed: OnceLock::new(),
                filter: KeyFilter::new(keys, filters, building.memory),
            },
            state: KeyState { slots: buckets.as_ptr().cast(), mask, none, ..NO_KEYS },
            words: vec![],
            slots: vec![],
            buckets,
            stored: vec![],
            _reservations: vec![reservation],
        };
        Ok((index, Places::new(building, numbers, keys)?))
    }

    /// A table with a part of the hash in place of the key.
    pub(super) fn hash_table(building: &Building<'_, 'm>, shape: KeyShape, filters: KeyFilters) -> Result<(Self, Places<'m>)> {
        let (rows, width) = (building.rows, shape.width);
        let mut stored = building.list::<i64>(rows * width)?;
        building.each_chunk(|first, chunk| {
            let to = unsafe { stored.part(first * width..(first + chunk.rows) * width) };
            to.copy_from_slice(&chunk.keys);
        })?;
        let mut slots = building.defaults::<u64>(slot_count(rows))?;
        let numbers = building.list::<u32>(rows)?;
        let hash = key_finder(KeyFinder::Hash(shape.clone()));
        let table = HashTable { shape: &shape, stored: &stored, slots: atomic(&slots), hash };
        let repeated = building.each_chunk(|first, chunk| {
            let mut repeated = 0;
            table.add(first..first + chunk.rows, |row, owner| {
                repeated += (owner != row as u32) as usize;
                unsafe { numbers.set(row, owner) };
            });
            repeated
        })?;
        let keys = rows - repeated.iter().sum::<usize>();
        let mut numbers = Some(numbers);
        if keys == rows {
            numbers = None;
        } else if let Some(numbers) = &numbers {
            let only = building.list::<i64>(keys * width)?;
            let new = renumber(building, numbers, |row, number| unsafe {
                only.part(number * width..(number + 1) * width).copy_from_slice(stored.read(row * width..(row + 1) * width));
            })?;
            if slot_count(keys) * SMALLER <= slots.len() {
                slots = building.defaults::<u64>(slot_count(keys))?;
                let table = HashTable { shape: &shape, stored: &only, slots: atomic(&slots), hash };
                building.each_range(keys, |_, keys| table.add(keys, |_, _| {}))?;
            } else {
                building.each_range(slots.len(), |_, range| {
                    for slot in unsafe { slots.part(range) }.iter_mut().filter(|slot| **slot != 0) {
                        *slot = *slot >> 32 << 32 | (unsafe { new.get(*slot as u32 as usize - 1) } as u64 + 1);
                    }
                })?;
            }
            stored = only;
        }

        let ((slots, slots_memory), (stored, stored_memory)) = unsafe { (slots.finish(), stored.finish()) };
        let index = Index {
            keys,
            finder: Finder::Hashes {
                hash,
                find: key_finder(KeyFinder::Slots(shape.clone())),
                passed: KeyFinder::PassedSlots(shape),
                find_passed: OnceLock::new(),
                filter: KeyFilter::new(keys, filters, building.memory),
            },
            state: KeyState { slots: slots.as_ptr(), mask: slots.len() as u64 - 1, stored: stored.as_ptr(), ..NO_KEYS },
            words: vec![],
            slots,
            buckets: vec![],
            stored,
            _reservations: vec![slots_memory, stored_memory],
        };
        Ok((index, Places::new(building, numbers, keys)?))
    }
}

/// The buckets of a table with keys, while several threads change them.
struct KeyTable<'a> {
    buckets: &'a [SharedBucket],
}

/// A [`KeyBucket`] that several threads can change.
#[repr(C, align(64))]
struct SharedBucket {
    keys: [AtomicU64; KEYS_IN_BUCKET],
    last: AtomicU32,
    _unused: u32,
    first: [AtomicU32; KEYS_IN_BUCKET - 1],
}

const _: () = assert!(size_of::<SharedBucket>() == size_of::<KeyBucket>());

impl<'a> KeyTable<'a> {
    fn new(buckets: &'a List<KeyBucket>) -> Self {
        KeyTable { buckets: unsafe { std::slice::from_raw_parts(buckets.as_ptr().cast(), buckets.len()) } }
    }

    fn mask(&self) -> u64 {
        (self.buckets.len() * WORDS_IN_BUCKET - 1) as u64
    }

    /// Adds a key with this number, which is combined with [`KeyState::none`], unless it's there already. Returns the number that it
    /// has in the table.
    fn add(&self, key: u64, hash: u64, number: u32) -> u32 {
        let mut at = hash as usize / WORDS_IN_BUCKET;
        loop {
            let bucket = &self.buckets[at & (self.buckets.len() - 1)];
            for (place, other) in bucket.keys.iter().enumerate() {
                let known = bucket.first.get(place).unwrap_or(&bucket.last);
                let mut there = other.load(Relaxed);
                if there == 0 {
                    match other.compare_exchange(0, key, Relaxed, Relaxed) {
                        Ok(_) => {
                            known.store(number + 1, Relaxed);
                            return number;
                        }
                        Err(other) => there = other,
                    }
                }
                if there == key {
                    // Another thread may have added the key just now, and writes its number next.
                    loop {
                        match known.load(Relaxed) {
                            0 => std::hint::spin_loop(),
                            number => return number - 1,
                        }
                    }
                }
            }
            at += 1;
        }
    }
}

fn atomic<'a>(slots: &'a List<u64>) -> &'a [AtomicU64] {
    unsafe { std::slice::from_raw_parts(slots.as_ptr().cast(), slots.len()) }
}

/// A table with parts of the hashes, while several threads change it.
struct HashTable<'a, 'm> {
    shape: &'a KeyShape,
    /// The keys that can be added, by their number.
    stored: &'a List<'m, i64>,
    slots: &'a [AtomicU64],
    hash: KeyFindFn,
}

impl HashTable<'_, '_> {
    /// Adds the keys with these numbers. Calls `added` with each of them, and the number of the same key in the table.
    fn add(&self, numbers: std::ops::Range<usize>, mut added: impl FnMut(usize, u32)) {
        let (width, mask) = (self.shape.width, self.slots.len() as u64 - 1);
        let mut hashes = vec![0; BATCH];
        for first in numbers.clone().step_by(BATCH) {
            let count = BATCH.min(numbers.end - first);
            let keys = unsafe { self.stored.as_ptr().add(first * width) };
            let mut state = KeyState { keys, hashes: hashes.as_mut_ptr(), slots: self.slots.as_ptr().cast(), mask, ..NO_KEYS };
            unsafe { (self.hash)(&mut state, count) };
            match width {
                1 => self.add_hashes::<1>(first, &hashes[..count], &mut added),
                2 => self.add_hashes::<2>(first, &hashes[..count], &mut added),
                _ => self.add_hashes::<0>(first, &hashes[..count], &mut added),
            }
        }
    }

    /// `WIDTH` is how many numbers a key has, or 0 if it's some other number.
    fn add_hashes<const WIDTH: usize>(&self, first: usize, hashes: &[u64], added: &mut impl FnMut(usize, u32)) {
        let width = if WIDTH == 0 { self.shape.width } else { WIDTH };
        let key = |number: usize| unsafe { std::slice::from_raw_parts(self.stored.as_ptr().add(number * width), width) };
        let is_same = |a: usize, b: usize| key(a) == key(b) || !self.shape.texts.is_empty() && unsafe { is_same_text(key(a), key(b), &self.shape.texts) };
        let mask = self.slots.len() - 1;
        for (i, hash) in hashes.iter().enumerate() {
            let number = first + i;
            let mut at = *hash as usize & mask & !(BUCKET - 1);
            let owner = loop {
                let mut slot = self.slots[at].load(Relaxed);
                if slot == 0 {
                    match self.slots[at].compare_exchange(0, *hash >> 32 << 32 | (number as u64 + 1), Relaxed, Relaxed) {
                        Ok(_) => break number,
                        Err(other) => slot = other,
                    }
                }
                let owner = slot as u32 as usize - 1;
                if slot >> 32 == *hash >> 32 && is_same(owner, number) {
                    break owner;
                }
                at = (at + 1) & mask;
            };
            added(number, owner as u32);
        }
    }
}

/// Whether two keys with different numbers still are the same, because these are the addresses of the same strings.
///
/// # Safety
/// The strings have to be there.
unsafe fn is_same_text(a: &[i64], b: &[i64], texts: &[usize]) -> bool {
    let text = |key: &[i64], at: usize| Bytes { first: key[at] as u64, rest: key[at + 1] as u64 };
    (0..a.len()).all(|at| {
        let is_address = at > 0 && texts.contains(&(at - 1)) && a[at - 1] == b[at - 1] && text(a, at - 1).has_address();
        a[at] == b[at] || is_address && unsafe { text(a, at - 1).bytes() == text(b, at - 1).bytes() }
    })
}

/// If some rows have the same key, only one of them has it in the table. This numbers the different keys, in the order of these rows.
/// At first, `numbers` says which one of them each row belongs to. Calls `each` with every one of these rows, and the number of its
/// key. Returns these numbers by row.
fn renumber<'m>(building: &Building<'_, 'm>, numbers: &List<u32>, each: impl Fn(usize, usize) + Sync) -> Result<List<'m, u32>> {
    let has_key = |row: usize| unsafe { numbers.get(row) } as usize == row;
    let counts = building.each_range(building.rows, |_, rows| rows.filter(|row| has_key(*row)).count())?;
    let (before, _) = prefix_sums(&counts);
    let new = building.list::<u32>(building.rows)?;
    building.each_range(building.rows, |part, rows| {
        for (i, row) in rows.filter(|row| has_key(*row)).enumerate() {
            unsafe { new.set(row, (before[part] + i) as u32) };
            each(row, before[part] + i);
        }
    })?;
    building.each_range(building.rows, |_, rows| {
        unsafe { numbers.part(rows) }.iter_mut().for_each(|number| *number = unsafe { new.get(*number as usize) });
    })?;
    Ok(new)
}
