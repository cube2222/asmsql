//! Whether a character is in a set, as a bit for each of them. All scripts are looked up in the same way.
//!
//! The words are in blocks for 1024 characters each. Most blocks are the same as others, so there's an index with the place of
//! each one. The first two are always at the start, because they are for all characters with one or two bytes. These don't need
//! the index.

use super::parse::Set;
use std::{collections::HashMap, ops::Range, sync::Arc};

/// The words of a block.
const BLOCK: usize = 16;
/// As many blocks as numbers with 21 bits need, which is what four bytes can have if the text isn't valid.
const BLOCKS: usize = (1 << 21) / (BLOCK * 64);
/// The words of the index, whose entries have 16 bits.
const INDEX: usize = BLOCKS / 4;

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Table(Arc<[u64]>);

impl Table {
    pub fn new(set: &Set) -> Table {
        let mut bits = vec![0u64; BLOCKS * BLOCK];
        for (from, to) in set.0.iter().map(|(from, to)| (*from as usize, *to as usize)) {
            for word in from / 64..=to / 64 {
                let (first, last) = (from.max(word * 64) % 64, to.min(word * 64 + 63) % 64);
                bits[word] |= u64::MAX << first & u64::MAX >> (63 - last);
            }
        }
        let (blocks, _) = bits.as_chunks::<BLOCK>();
        let (mut words, mut places) = (blocks[..2].concat(), HashMap::new());
        let place = |block: &[u64; BLOCK]| {
            *places.entry(*block).or_insert_with(|| {
                words.extend(block);
                (words.len() - BLOCK) as u16
            })
        };
        let index: Vec<u16> = blocks.iter().map(place).collect();
        let index = index.as_chunks::<4>().0.iter().map(|places| places.iter().rev().fold(0, |word, place| word << 16 | *place as u64));
        Table(index.chain(words).collect())
    }

    /// Where the index is. It has 16 bits for each 1024 characters: the number of their first word.
    pub fn index(&self) -> u64 {
        self.0.as_ptr() as u64
    }

    /// Where the words are.
    pub fn words(&self) -> u64 {
        self.0[INDEX..].as_ptr() as u64
    }

    pub fn memory(&self) -> Range<usize> {
        let range = self.0.as_ptr_range();
        range.start as usize..range.end as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_characters() {
        for set in [&super::super::parse::WORD, &Set::new(vec![]), &Set::all(), &Set::new(vec![(63, 64), (2047, 2048), (0x10ffff, 0x10ffff)])] {
            let Table(all) = Table::new(set);
            for char in 0..=0x10ffff {
                let place = |char: usize| (all[char / 1024 / 4] >> (char / 1024 % 4 * 16)) as u16 as usize;
                let word = if char < 2048 { char / 64 } else { place(char) + char / 64 % BLOCK };
                assert_eq!(all[INDEX + word] >> (char % 64) & 1 == 1, set.contains(char as u32), "{char:x}");
            }
        }
    }
}
