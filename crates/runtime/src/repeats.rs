//! Rows of a batch with the same list and the same other values, so that something slow is only calculated once for all of them. That's common after a join, where many rows have the
//! list of the same row, and in files with few different ones, such as tags.

use compiler::{Bytes, TEXT_SLACK};

/// The different rows of a batch, and which of them each row is. If one is missed, it's only calculated once more.
#[derive(Default)]
pub struct Repeats {
    different: Vec<u64>,
    numbers: Vec<u32>,
    /// A hash of the list of each different row, and the number of the last one for some of its bits.
    hashes: Vec<u64>,
    last: Vec<u32>,
}

/// How many of the first rows say whether it's worth looking at the others, and how many of these have to be there already. With 1,000 different lists in any order, that's about right: then a
/// batch has most of them twice.
const FIRST: usize = 128;
const REPEATED: usize = 8;

/// Of a hash, for finding the last row with the same.
const BITS: u32 = 12;

impl Repeats {
    /// Looks for them. Each row has this many words, and starts with its list. Returns whether at most half of the rows are different. Otherwise, it isn't worth it.
    ///
    /// # Safety
    /// The lists have to be there.
    pub unsafe fn find(&mut self, rows: &[u64], width: usize) -> bool {
        let count = rows.len() / width;
        if count < FIRST {
            return false;
        }
        (self.different.clear(), self.numbers.clear(), self.hashes.clear(), self.last.clear());
        self.last.resize(1 << BITS, u32::MAX);
        let (first, others) = rows.split_at(FIRST * width);
        unsafe { self.add(first, width) };
        if self.hashes.len() > FIRST - REPEATED {
            return false;
        }
        unsafe { self.add(others, width) };
        self.different.reserve(TEXT_SLACK.div_ceil(size_of::<u64>()));
        self.hashes.len() <= count / 2
    }

    /// The different rows, one after the other. [`TEXT_SLACK`] bytes after them can be read.
    pub fn different(&self) -> &[u64] {
        &self.different
    }

    /// Which of these each row is.
    pub fn numbers(&self) -> &[u32] {
        &self.numbers
    }

    unsafe fn add(&mut self, rows: &[u64], width: usize) {
        for row in rows.chunks_exact(width) {
            let hash = unsafe { hash(row) };
            let last = &mut self.last[(hash >> (64 - BITS)) as usize];
            let known = *last as usize;
            if *last == u32::MAX || self.hashes[known] != hash || !unsafe { are_same(row, &self.different[known * width..][..width]) } {
                *last = self.hashes.len() as u32;
                self.hashes.push(hash);
                self.different.extend_from_slice(row);
            }
            self.numbers.push(*last);
        }
    }
}

fn list(row: &[u64]) -> Bytes {
    Bytes { first: row[0], rest: row[1] }
}

/// Goes by the length of the list, by the bytes at its start and its end, and by the other words.
unsafe fn hash(row: &[u64]) -> u64 {
    let list = list(row);
    let (start, end) = if list.has_address() {
        let word = |from: usize| unsafe { (list.rest as *const u8).add(from).cast::<u64>().read_unaligned() };
        (word(4), word(list.len() - size_of::<u64>()))
    } else {
        (list.rest, 0)
    };
    let mix = |hash: u64, word: u64| (hash ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(31);
    [list.first, start, end].into_iter().chain(row[2..].iter().copied()).fold(0, mix).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

/// Whether two rows have the same list, wherever it is, and the same words after it.
unsafe fn are_same(row: &[u64], other: &[u64]) -> bool {
    let lists = [list(row), list(other)];
    row[2..] == other[2..] && lists[0].first == lists[1].first && (lists[0].rest == lists[1].rest || lists[0].has_address() && unsafe { lists[0].bytes() == lists[1].bytes() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_with_the_same_list() {
        // Each list is at two addresses.
        let run = |different: usize, others: u64| {
            let texts: Vec<Vec<u8>> = (0..2 * different).map(|number| format!("{} a list that's the same", number / 2).into_bytes()).collect();
            let rows: Vec<u64> = (0..400).flat_map(|row: usize| {
                let Bytes { first, rest } = Bytes::new(&texts[row * 7 % texts.len()]);
                [first, rest, row as u64 % others]
            }).collect();
            let mut repeats = Repeats::default();
            let is_worth_it = unsafe { repeats.find(&rows, 3) };
            if is_worth_it {
                assert_eq!(repeats.numbers().len(), 400);
                for (row, number) in rows.chunks_exact(3).zip(repeats.numbers()) {
                    let other = &repeats.different()[*number as usize * 3..][..3];
                    let (own, other_list) = (list(row), list(other));
                    assert_eq!((unsafe { own.bytes() }, row[2]), (unsafe { other_list.bytes() }, other[2]));
                }
            }
            is_worth_it.then(|| repeats.different().len() / 3)
        };
        assert_eq!(run(1, 1), Some(1));
        assert_eq!(run(10, 1), Some(10));
        assert_eq!(run(10, 2), Some(20));
        assert_eq!(run(400, 1), None);
        assert_eq!(run(5, 1000), None);
    }
}
