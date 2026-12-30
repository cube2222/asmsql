//! Which rows a recursion with `UNION` has already. That's a hash table with the numbers of the rows, whose values are in the table that has all of them.

use crate::{
    Options, Result,
    limit::{QueryMemory, Reservation},
    memory::{MemoryTable, Value, number_of},
    schedule::{Cancel, in_parallel},
};
use compiler::{Bytes, OutputColumn};

/// How many rows are looked up at the same time.
const TOGETHER: usize = 64;

const FIRST_SLOTS: usize = 1 << 10;

/// A row with its hash.
type Hashed<'r> = (&'r [i64], u64);

pub struct Seen<'a> {
    /// Each one has 32 bits of the hash of a row, and then its number plus one. 0 if it's empty.
    slots: Vec<u64>,
    /// How many rows there are, also those that aren't in the table yet.
    used: usize,
    /// Where the columns are in a row.
    places: Vec<OutputColumn>,
    width: usize,
    /// The bits of hashes that are used, so that tests can have many that are the same.
    hash_mask: u32,
    memory: &'a QueryMemory,
    _reservation: Reservation<'a>,
}

/// Mixes one more number into a hash.
fn mixed(hash: u64, number: u64) -> u64 {
    let product = (hash ^ number) as u128 * 0x9e37_79b9_7f4a_7c15;
    (product ^ product >> 64) as u64
}

/// A slot for the row with this number. There's only room for 32 bits of it.
fn full_slot(hash: u64, number: usize) -> Result<u64> {
    if number >= u32::MAX as usize {
        return Err(compiler::Error::Unsupported("a recursion with `UNION` and more than 4 billion different rows".into()).into());
    }
    Ok((hash & !(u32::MAX as u64)) | (number as u64 + 1))
}

fn text([first, rest]: [i64; 2]) -> Bytes {
    Bytes { first: first as u64, rest: rest as u64 }
}

impl<'a> Seen<'a> {
    /// Starts with the rows of a table, which are all different. New ones are going to have this layout.
    pub fn new(all: &MemoryTable, places: Vec<OutputColumn>, width: usize, hash_mask: u32, memory: &'a QueryMemory) -> Result<Self> {
        let mut seen = Seen { slots: vec![0; FIRST_SLOTS], used: 0, places, width, hash_mask, memory, _reservation: memory.reserve(FIRST_SLOTS * 8)? };
        seen.make_room(all.len())?;
        for number in 0..all.len() {
            let hash = seen.hash(all.row(number));
            let slot = seen.free_slot(hash);
            seen.slots[slot] = full_slot(hash, number)?;
        }
        seen.used = all.len();
        Ok(seen)
    }

    /// What a new row has in each column. If there are nulls depends on which rows they are: a column can have some in the first part, and none in the second one.
    fn values(&self, row: &[i64]) -> impl Iterator<Item = Value> {
        let value = |OutputColumn { ty, value, present }: &OutputColumn| present.is_none_or(|present| row[present] == 1).then(|| [row[*value], if ty.is_text() { row[value + 1] } else { 0 }]);
        self.places.iter().map(value)
    }

    /// The same for null as for null, and for all floats that are equal.
    #[inline(always)]
    fn hash(&self, values: impl Iterator<Item = Value>) -> u64 {
        let hash = self.places.iter().zip(values).fold(0x2545_f491_4f6c_dd1d, |hash, (OutputColumn { ty, .. }, value)| {
            let Some(value) = value else { return mixed(hash, 0x5851_f42d_4c95_7f2d) };
            if !ty.is_text() {
                return mixed(hash, number_of(value[0], *ty) as u64);
            }
            let text = text(value);
            let (words, rest) = unsafe { text.bytes() }.as_chunks::<8>();
            let hash = words.iter().fold(mixed(hash, text.len() as u64), |hash, word| mixed(hash, u64::from_le_bytes(*word)));
            let mut last = [0; 8];
            last[..rest.len()].copy_from_slice(rest);
            mixed(hash, u64::from_le_bytes(last))
        });
        hash & (self.hash_mask as u64) << 32
    }

    fn is_same(&self, a: impl Iterator<Item = Value>, b: impl Iterator<Item = Value>) -> bool {
        self.places.iter().zip(a.zip(b)).all(|(OutputColumn { ty, .. }, values)| match values {
            (None, None) => true,
            (Some(a), Some(b)) if ty.is_text() => unsafe { text(a).bytes() == text(b).bytes() },
            (Some([a, _]), Some([b, _])) => number_of(a, *ty) == number_of(b, *ty),
            _ => false,
        })
    }

    /// The first slot for a hash. The upper bits are the ones that a slot has.
    fn first_slot(&self, hash: u64) -> usize {
        (hash >> 32) as usize & (self.slots.len() - 1)
    }

    fn free_slot(&self, hash: u64) -> usize {
        let mut slot = self.first_slot(hash);
        while self.slots[slot] != 0 {
            slot = (slot + 1) & (self.slots.len() - 1);
        }
        slot
    }

    /// Makes sure that at least half of the slots are empty with this many rows more.
    fn make_room(&mut self, rows: usize) -> Result<()> {
        let needed = ((self.used + rows) * 2).next_power_of_two();
        if needed <= self.slots.len() {
            return Ok(());
        }
        self._reservation = self.memory.reserve(needed * 8)?;
        let before = std::mem::replace(&mut self.slots, vec![0; needed]);
        for slot in before.into_iter().filter(|slot| *slot != 0) {
            let free = self.free_slot(slot);
            self.slots[free] = slot;
        }
        Ok(())
    }

    /// Returns those of these rows that aren't in the table yet, each of them once. They have to be added to it right after this, in the same order.
    pub fn add<'r>(&mut self, pieces: &[&'r [i64]], all: &MemoryTable, options: &Options, cancel: &Cancel) -> Result<Vec<i64>> {
        let (width, mut new) = (self.width, vec![]);
        let Options { threads, rounds, .. } = options;
        if *threads == 1 || pieces.iter().map(|piece| piece.len() / width).sum::<usize>() < rounds.for_all_threads {
            let mut hashed = Vec::with_capacity(TOGETHER);
            for rows in pieces.iter().flat_map(|piece| piece.chunks(TOGETHER * width)) {
                self.hash_all(rows, &mut hashed);
                self.insert(&hashed, all, &mut new)?;
            }
            return Ok(new);
        }
        // Most rows are often known from earlier rounds, and finding these doesn't change anything. So all threads can do that, and only the others are added one by one.
        let parts = pieces.iter().flat_map(|piece| piece.chunks(rounds.part * width)).enumerate();
        let look_up = |left: &mut Vec<(usize, Vec<Hashed<'r>>)>, (number, part): (usize, &'r [i64])| {
            let (mut hashed, mut new) = (Vec::with_capacity(TOGETHER), vec![]);
            for rows in part.chunks(TOGETHER * width) {
                self.hash_all(rows, &mut hashed);
                new.extend(hashed.iter().filter(|(row, hash)| self.find(row, *hash, all, &[]).is_err()));
            }
            left.push((number, new));
            Ok(())
        };
        let mut left = in_parallel(*threads, parts, cancel, || Ok(vec![]), look_up)?.concat();
        left.sort_by_key(|(number, _)| *number);
        for rows in left.iter().flat_map(|(_, rows)| rows.chunks(TOGETHER)) {
            self.look_at(rows);
            self.insert(rows, all, &mut new)?;
        }
        Ok(new)
    }

    /// Calculates the hashes of a few rows, and looks at their slots.
    #[inline(always)]
    fn hash_all<'r>(&self, rows: &'r [i64], to: &mut Vec<Hashed<'r>>) {
        to.clear();
        to.extend(rows.chunks_exact(self.width).map(|row| (row, self.hash(self.values(row)))));
        self.look_at(to);
    }

    /// By the time that the slots of a few rows are needed, most of them are in the cache then.
    #[inline(always)]
    fn look_at(&self, rows: &[Hashed]) {
        std::hint::black_box(rows.iter().fold(0, |all, (_, hash)| all ^ self.slots[self.first_slot(*hash)]));
    }

    /// Adds a few rows, unless they are known. `new` has those that are new since the table was changed.
    #[inline(always)]
    fn insert(&mut self, rows: &[Hashed], all: &MemoryTable, new: &mut Vec<i64>) -> Result<()> {
        self.make_room(rows.len())?;
        for (row, hash) in rows {
            if let Err(slot) = self.find(row, *hash, all, new) {
                self.slots[slot] = full_slot(*hash, self.used)?;
                self.used += 1;
                new.extend_from_slice(row);
            }
        }
        Ok(())
    }

    /// Whether a row is known. If it isn't, the error is the empty slot for it.
    #[inline(always)]
    fn find(&self, row: &[i64], hash: u64, all: &MemoryTable, new: &[i64]) -> std::result::Result<(), usize> {
        let mut slot = self.first_slot(hash);
        loop {
            let found = self.slots[slot];
            if found == 0 {
                return Err(slot);
            }
            if found >> 32 == hash >> 32 {
                let number = (found as u32 - 1) as usize;
                let is_same = match number.checked_sub(all.len()) {
                    Some(number) => self.is_same(self.values(&new[number * self.width..][..self.width]), self.values(row)),
                    None => self.is_same(all.row(number), self.values(row)),
                };
                if is_same {
                    return Ok(());
                }
            }
            slot = (slot + 1) & (self.slots.len() - 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::full_slot;

    #[test]
    fn numbers_never_reach_the_hash() {
        let hash = 0x1234_5678 << 32 | 99;
        assert_eq!(full_slot(hash, 0).unwrap(), 0x1234_5678 << 32 | 1);
        assert_eq!(full_slot(hash, u32::MAX as usize - 1).unwrap(), 0x1234_5678 << 32 | u32::MAX as u64);
        assert!(full_slot(hash, u32::MAX as usize).is_err());
    }
}
