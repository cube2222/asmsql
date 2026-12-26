//! Leaves out rows that can't be among the first ones of their group, while a thread finds more and more of them. See [`BestOfGroups`].

use crate::{
    Result,
    limit::{QueryMemory, Reservation},
};
use compiler::{BestFn, BestOfGroups, BestState};
use std::ptr::null_mut;

/// How many 64-bit numbers all groups of a thread can have. That still fits into the L2 cache.
const MOST_NUMBERS: usize = (1 << 20) / 8;

/// How many groups there's room for at first.
const FIRST_GROUPS: usize = 256;

/// How many rows it takes to find out whether it's worth it, and how many times as many are taken as they are after that if it's not.
const ROWS_TO_TRY: usize = 1 << 16;
const TIMES_TO_SKIP: usize = 16;

/// The groups of a thread.
pub struct Best<'a> {
    of: &'a BestOfGroups,
    kernel: BestFn,
    memory: &'a QueryMemory,
    /// See [`BestState`].
    slots: Vec<u64>,
    groups: Vec<u64>,
    used: usize,
    /// Rows that were replaced since the last batch.
    replaced: Vec<*mut i64>,
    /// How many rows came since it was last decided whether this is worth it, and how many of these were kept as one more.
    seen: usize,
    kept: usize,
    /// How many rows to take as they are.
    skipped: usize,
    _reservation: Option<Reservation<'a>>,
}

// The pointers are to memory of the same thread.
unsafe impl Send for Best<'_> {}

impl<'a> Best<'a> {
    pub fn new(of: &'a BestOfGroups, kernel: BestFn, memory: &'a QueryMemory) -> Self {
        Best { of, kernel, memory, slots: vec![], groups: vec![], used: 0, replaced: vec![], seen: 0, kept: 0, skipped: 0, _reservation: None }
    }

    /// Moves the rows that stay to the start, and returns how many numbers they have. `position` is the place of the first one in the table.
    /// All rows from before have to be where they were.
    pub fn add(&mut self, rows: &mut [i64], position: u64) -> Result<usize> {
        let words = self.of.words;
        let count = rows.len() / words;
        self.replaced.clear();
        if self.skipped > 0 {
            self.skipped = self.skipped.saturating_sub(count);
            rows.iter_mut().skip(self.of.position).step_by(words).zip(position..).for_each(|(word, position)| *word = position as i64);
            return Ok(rows.len());
        }
        self.replaced.reserve(count);
        let first = rows.as_mut_ptr();
        let mut state = BestState {
            slots: null_mut(),
            mask: 0,
            shift: 0,
            groups: null_mut(),
            used: 0,
            most: 0,
            output: first,
            position,
            replaced: self.replaced.as_mut_ptr(),
        };
        let mut left = count;
        while left > 0 {
            if self.used == self.most() {
                self.make_room()?;
            }
            state = BestState {
                slots: self.slots.as_mut_ptr(),
                mask: self.slots.len() as u64 - 1,
                shift: 64 - self.slots.len().ilog2() as u64,
                groups: self.groups.as_mut_ptr(),
                used: self.used as u64,
                most: self.most() as u64,
                ..state
            };
            left = unsafe { (self.kernel)(first.add((count - left) * words), left, &mut state) as usize };
            self.used = state.used as usize;
        }
        let kept = unsafe {
            self.replaced.set_len(state.replaced.offset_from(self.replaced.as_ptr()) as usize);
            state.output.offset_from(first) as usize
        };
        self.seen += count;
        self.kept += kept / words;
        if self.seen >= ROWS_TO_TRY {
            // At least a third has to go away.
            if self.kept > self.seen / 3 * 2 {
                self.skipped = TIMES_TO_SKIP * self.seen;
                self.clear();
            }
            (self.seen, self.kept) = (0, 0);
        }
        Ok(kept)
    }

    /// The rows from before that were replaced by some of the last ones, each of them once.
    pub fn replaced(&mut self) -> &[*mut i64] {
        self.replaced.sort_unstable();
        self.replaced.dedup();
        &self.replaced
    }

    fn most(&self) -> usize {
        self.groups.len() / self.of.group_size()
    }

    /// Starts again without any groups. The rows of those before stay where they are.
    fn clear(&mut self) {
        self.slots.fill(0);
        self.used = 0;
    }

    /// Room for more groups, or for others.
    fn make_room(&mut self) -> Result<()> {
        let size = self.of.group_size();
        let limit = (MOST_NUMBERS / size).max(1);
        let most = if self.groups.is_empty() { FIRST_GROUPS.min(limit) } else { (4 * self.most()).min(limit) };
        if most == self.most() {
            self.clear();
            return Ok(());
        }
        let slots = (2 * most).next_power_of_two();
        self._reservation = Some(self.memory.reserve((slots + most * size) * 8)?);
        self.groups.resize(most * size, 0);
        self.slots = vec![0; slots];
        let shift = 64 - slots.ilog2();
        for (number, group) in self.groups.chunks_exact(size).take(self.used).enumerate() {
            let hash = group[0];
            let mut slot = (hash >> shift) as usize;
            while self.slots[slot] != 0 {
                slot = (slot + 1) % slots;
            }
            self.slots[slot] = hash << 32 | (number as u64 + 1);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernels::compile;
    use compiler::{KeyEnd, Ties};
    use std::collections::HashMap;

    /// Rows of numbers: a group, a key, the position, and something else.
    #[test]
    fn the_best_rows_stay() {
        let mut state = 1u64;
        let mut random = |below: u64| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) % below
        };
        let memory = QueryMemory::new(1 << 30);
        for ties in [Ties::InOrder, Ties::Same, Ties::One] {
            for (groups, keys, rows) in [(1, 1000, 1), (1, 1 << 30, 10), (5, 3, 2), (30, 1 << 30, 3), (3000, 100, 7), (200_000, 1000, 1), (200_000, 5, 40)] {
                // Few groups can have only two different hashes.
                let hash_mask = if groups <= 100 { 1 << 63 } else { u64::MAX };
                for direction in [0, 1, 2] {
                    // The group has the first 40 bits, and the key the next 50.
                    let of = BestOfGroups { words: 4, group: KeyEnd { bits: 40, texts: 0 }, order: KeyEnd { bits: 90, texts: 0 }, texts: vec![], rows, ties, position: 2, hash_mask };
                    let kernel = compile(|| of.generate());
                    let mut best = Best::new(&of, unsafe { kernel.function() }, &memory);
                    let count = 150_000;
                    let mut all: Vec<[i64; 4]> = (0..count).map(|number| {
                        let key = match direction {
                            0 => random(keys),
                            1 => number as u64 * keys / count as u64,
                            _ => (count - number) as u64 * keys / count as u64,
                        };
                        // Bits after the key don't matter.
                        let bits = ((random(groups) as u128) << 88) | ((key as u128) << 38) | random(1 << 30) as u128;
                        [(bits >> 64) as i64, bits as i64, 0, number as i64]
                    }).collect();
                    let before = all.clone();
                    let mut kept: Vec<i64> = Vec::with_capacity(4 * count);
                    for (number, batch) in all.chunks_mut(2000).enumerate() {
                        let start = kept.len();
                        kept.extend(batch.iter().flatten());
                        let left = best.add(&mut kept[start..], number as u64 * 2000).unwrap();
                        kept.truncate(start + left);
                    }
                    let key = |row: &[i64]| ((row[0] as u64 as u128) << 64 | row[1] as u64 as u128) >> 38;
                    let mut wanted: HashMap<u128, Vec<(u128, i64)>> = HashMap::new();
                    before.iter().for_each(|row| wanted.entry(key(row) >> 50).or_default().push((key(row), row[3])));
                    let mut found: HashMap<u128, Vec<(u128, i64)>> = HashMap::new();
                    for row in kept.chunks_exact(4) {
                        assert_eq!(row[2], row[3], "the position");
                        found.entry(key(row) >> 50).or_default().push((key(row), row[3]));
                    }
                    let name = format!("{ties:?}, {groups} groups, {keys} keys, {rows} rows, {direction}");
                    assert_eq!(wanted.len(), found.len(), "{name}");
                    for (group, rows_of_group) in &mut wanted {
                        rows_of_group.sort_unstable();
                        let mut found = found.remove(group).unwrap();
                        found.sort_unstable();
                        let needed = match ties {
                            Ties::InOrder => rows_of_group.len().min(rows),
                            Ties::Same => rows_of_group.iter().enumerate().take_while(|(number, (key, _))| *number < rows || rows_of_group[rows - 1].0 == *key).count(),
                            Ties::One => {
                                let mut different: Vec<u128> = rows_of_group.iter().map(|(key, _)| *key).collect();
                                different.dedup();
                                let worst = different[different.len().min(rows) - 1];
                                rows_of_group.iter().filter(|(key, _)| *key <= worst).count()
                            }
                        };
                        assert!(found.len() >= needed && found[..needed] == rows_of_group[..needed], "{name}");
                    }
                    // If there's room for all groups, nothing else stays.
                    if groups <= 3000 && ties == Ties::InOrder {
                        assert!(kept.len() / 4 <= groups as usize * rows, "{name}: {} rows", kept.len() / 4);
                    }
                }
            }
        }
    }
}
