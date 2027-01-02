//! Where blocks are in a file. Once nobody needs a block anymore, others use its space, so that the file hardly gets larger than what's needed at the same time. These places are still in the
//! page cache, so writing there again is as cheap as it gets. A block only gives its space back once it was read, and that waits until it was written. So a late write never lands on another block.
//!
//! If nobody uses it again, the system would still write it to the disk at some time. So it's told now and then that nobody needs these places, by punching holes. If something is just being
//! written there, that waits for it, so it happens in the background.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicU64, Ordering::Relaxed},
};

/// All sizes and places are multiples of the same number, so that hardly any space is too small for something else.
#[derive(Default)]
pub struct Space {
    end: u64,
    /// How many bytes all blocks have.
    used: u64,
    /// How large each gap is, by where it starts, and the same by size.
    gaps: BTreeMap<u64, u64>,
    by_size: BTreeSet<(u64, u64)>,
    /// How many bytes were given back since the system was told the last time.
    given_back: u64,
}

/// How much of the disk a query takes right now, over all of its files, and how much it may take.
pub struct DiskUse {
    used: AtomicU64,
    limit: u64,
}

impl DiskUse {
    /// `used` is what's there already.
    pub fn new(used: u64, limit: Option<u64>) -> Self {
        DiskUse { used: used.into(), limit: limit.unwrap_or(u64::MAX) }
    }

    /// Returns the limit if there isn't so much left.
    pub fn take(&self, bytes: u64) -> Result<(), u64> {
        self.used.try_update(Relaxed, Relaxed, |used| Some(used + bytes).filter(|used| *used <= self.limit)).map(drop).map_err(|_| self.limit)
    }

    pub fn give_back(&self, bytes: u64) {
        self.used.fetch_sub(bytes, Relaxed);
    }
}

/// Once this much was given back, it's worth telling the system.
const MANY: u64 = 64 << 20;

impl Space {
    /// Finds a place for so many bytes. It's the smallest gap that's large enough.
    pub fn take(&mut self, size: u64) -> u64 {
        self.used += size;
        let Some((gap, start)) = self.by_size.range((size, 0)..).next().copied() else {
            self.end += size;
            return self.end - size;
        };
        self.remove(start);
        if gap > size {
            self.insert(start + size, gap - size);
        }
        start
    }

    /// Nobody needs this place anymore. If that's worth it by now, returns gaps that should become holes. Until these are [added again](Self::add), nobody uses them.
    pub fn give_back(&mut self, start: u64, size: u64) -> Vec<(u64, u64)> {
        self.add(start, size);
        self.used -= size;
        self.given_back += size;
        if self.given_back < MANY {
            return vec![];
        }
        self.given_back = 0;
        self.by_size.clear();
        std::mem::take(&mut self.gaps).into_iter().collect()
    }

    /// Adds a gap, together with those next to it.
    pub fn add(&mut self, mut start: u64, mut size: u64) {
        if let Some((before, gap)) = self.gaps.range(..start).next_back().map(|(start, size)| (*start, *size))
            && before + gap == start
        {
            self.remove(before);
            (start, size) = (before, gap + size);
        }
        if let Some(after) = self.gaps.get(&(start + size)).copied() {
            self.remove(start + size);
            size += after;
        }
        self.insert(start, size);
    }

    pub fn used(&self) -> u64 {
        self.used
    }

    fn insert(&mut self, start: u64, size: u64) {
        self.gaps.insert(start, size);
        self.by_size.insert((size, start));
    }

    fn remove(&mut self, start: u64) {
        let size = self.gaps.remove(&start).expect("there's a gap");
        self.by_size.remove(&(size, start));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blocks never overlap, all of the space is used again, and the system soon knows which places nobody needs.
    #[test]
    fn space_is_used_again() {
        let mut state = 1;
        let mut below = |n: u64| random::next(&mut state) % n;
        let (mut space, mut blocks, mut used, mut most) = (Space::default(), BTreeMap::<u64, u64>::new(), 0, 0);
        // What takes space on the disk, which is everything that was written since it was a hole for the last time.
        let mut on_disk = BTreeSet::new();
        for step in 0..20_000 {
            if blocks.is_empty() || below(100) < if step / 1000 % 2 == 0 { 60 } else { 40 } {
                let size = 1 + below(if step % 3 == 0 { 100 } else { 10 });
                let start = space.take(size << 13) >> 13;
                assert!(blocks.range(..start + size).next_back().is_none_or(|(other, len)| other + len <= start), "two blocks have the same place");
                blocks.insert(start, size);
                on_disk.extend(start..start + size);
                used += size;
                most = most.max(used);
            } else {
                let start = *blocks.keys().nth(below(blocks.len() as u64) as usize).unwrap();
                let size = blocks.remove(&start).unwrap();
                for (start, size) in space.give_back(start << 13, size << 13) {
                    (start >> 13..(start + size) >> 13).for_each(|place| _ = on_disk.remove(&place));
                    space.add(start, size);
                }
                used -= size;
            }
            assert_eq!(space.used() >> 13, used);
            assert!((on_disk.len() as u64) < used + (MANY >> 13), "{} on disk for {used}", on_disk.len());
            // With only a few blocks, all gaps can be too small for the next one.
            assert!(space.end >> 13 <= 2 * most + 100, "{} for at most {most}", space.end >> 13);
        }
        for (start, size) in blocks {
            space.give_back(start << 13, size << 13).into_iter().for_each(|(start, size)| space.add(start, size));
        }
        assert_eq!((space.used(), space.gaps.len(), space.by_size.len()), (0, 1, 1));
    }
}
