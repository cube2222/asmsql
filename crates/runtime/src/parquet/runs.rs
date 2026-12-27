//! The mix of runs and bit-packed groups that's used for dictionary codes and definition levels.

use super::thrift::Reader;
use crate::broken::{broken, require};
use std::ops::Range;

#[derive(Clone, Copy, Debug)]
pub enum Run<'a> {
    Repeated { value: usize, count: usize },
    /// The number of values is a multiple of 8, so the last ones may not be real.
    Packed { data: &'a [u8], count: usize },
}

pub struct Runs<'a> {
    reader: Reader<'a>,
    width: usize,
}

impl<'a> Runs<'a> {
    pub fn new(data: &'a [u8], width: usize) -> Self {
        Runs { reader: Reader::new(data), width }
    }
}

impl<'a> Iterator for Runs<'a> {
    type Item = Run<'a>;

    fn next(&mut self) -> Option<Run<'a>> {
        if self.reader.is_empty() {
            return None;
        }
        let header = self.reader.varint() as usize;
        Some(if header & 1 == 0 {
            let value = self.reader.bytes(self.width.div_ceil(8)).iter().rev().fold(0, |v, b| v << 8 | *b as usize);
            Run::Repeated { value, count: header >> 1 }
        } else {
            let (groups, left) = (header >> 1, self.reader.data.len() - self.reader.pos);
            // Some writers cut the last group short, but it always has something.
            require(groups <= left, "a run is longer than what's there");
            let len = (groups * self.width).min(left);
            Run::Packed { data: self.reader.bytes(len), count: groups * 8 }
        })
    }
}

/// Definition levels of an optional column, which say for each row whether it has a value.
pub struct Levels<'a> {
    runs: Runs<'a>,
    /// The current run, and how many of its rows were already read.
    run: Run<'a>,
    read: usize,
}

impl<'a> Levels<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Levels { runs: Runs::new(data, 1), run: Run::Repeated { value: 0, count: 0 }, read: 0 }
    }

    /// Moves on by this many rows if none of them is null, as long as that's clear without looking at each of them.
    pub fn skip_present(&mut self, rows: usize) -> bool {
        if let Run::Repeated { count, .. } | Run::Packed { count, .. } = self.run
            && self.read == count
            && let Some(run) = self.runs.next()
        {
            (self.run, self.read) = (run, 0);
        }
        let are_present = matches!(self.run, Run::Repeated { value: 1, count } if count - self.read >= rows);
        if are_present {
            self.read += rows;
        }
        are_present
    }

    /// Sets the bits of the next `rows` rows that aren't null, starting with bit `at`. They have to
    /// be 0 before. Returns how many were set.
    ///
    /// `bitmap` needs 8 more bytes than are used.
    pub fn read(&mut self, bitmap: &mut [u8], mut at: usize, rows: usize) -> usize {
        let (end, mut set) = (at + rows, 0);
        while at < end {
            let count = match self.run {
                Run::Repeated { count, .. } | Run::Packed { count, .. } => count,
            };
            if self.read == count {
                self.run = self.runs.next().unwrap_or_else(|| broken("there are fewer levels than rows"));
                self.read = 0;
                continue;
            }
            // This many bits always fit in a word, wherever they start within a byte.
            let n = (end - at).min(count - self.read).min(56);
            let bits = match self.run {
                Run::Repeated { value, .. } => if value == 0 { 0 } else { u64::MAX },
                Run::Packed { data, .. } => bits_at(data, self.read),
            } & ((1 << n) - 1);
            let word: &mut [u8; 8] = bitmap[at / 8..].first_chunk_mut().unwrap();
            *word = (u64::from_le_bytes(*word) | bits << (at % 8)).to_le_bytes();
            set += bits.count_ones() as usize;
            self.read += n;
            at += n;
        }
        set
    }
}

/// Finds out which rows have a value, given the bits of all rows, and where these values are among those that come after the
/// row `first`. The rows are in order. Sets their bits by their places in `rows`, but only looks at those in the range.
pub fn find_present(valid: &[u8], first: usize, rows: &[u32], range: Range<usize>, positions: &mut Vec<u32>, bits: &mut [u8]) {
    positions.clear();
    let before = |row: usize| (valid[row / 8] & ((1 << (row % 8)) - 1)).count_ones();
    // How many values there are before the current byte.
    let (mut byte, mut count) = (first / 8, before(first).wrapping_neg());
    for i in range {
        let row = rows[i] as usize;
        while byte < row / 8 {
            count = count.wrapping_add(valid[byte].count_ones());
            byte += 1;
        }
        let bit = valid[byte] >> (row % 8) & 1;
        if bit == 1 {
            positions.push(count.wrapping_add(before(row)));
        }
        bits[i / 8] |= bit << (i % 8);
    }
}

/// At least 56 bits, starting with any one. There are zeros after the end of the data.
pub fn bits_at(data: &[u8], bit: usize) -> u64 {
    let rest = data.get(bit / 8..).unwrap_or_default();
    let word = rest.first_chunk().copied().unwrap_or_else(|| {
        let mut word = [0; 8];
        word[..rest.len()].copy_from_slice(rest);
        word
    });
    u64::from_le_bytes(word) >> (bit % 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_in_pieces() {
        // 20 nulls, then 24 packed levels, then 100 values.
        let packed = [0b1010_0110, 0b1111_0000, 0b0000_0001];
        let data = [&[40, 0, 7][..], &packed, &[0xc8, 1, 1]].concat();
        let expected: Vec<bool> = std::iter::repeat_n(false, 20)
            .chain((0..24).map(|i| packed[i / 8] >> (i % 8) & 1 == 1))
            .chain(std::iter::repeat_n(true, 100))
            .collect();
        for piece in 1..150 {
            let mut levels = Levels::new(&data);
            let mut bitmap = [0; 32];
            let mut set = 0;
            for at in (0..expected.len()).step_by(piece) {
                set += levels.read(&mut bitmap, at, piece.min(expected.len() - at));
            }
            let bits: Vec<bool> = (0..expected.len()).map(|i| bitmap[i / 8] >> (i % 8) & 1 == 1).collect();
            assert_eq!(bits, expected, "in pieces of {piece}");
            assert_eq!(set, expected.iter().filter(|b| **b).count());
        }
    }
}
