//! Definition levels, which say for each row of an optional column whether it has a value.

use super::thrift::Reader;
use crate::broken::require;
use std::ops::Range;

pub struct Levels<'a> {
    reader: Reader<'a>,
    run: Run,
    /// How many rows of the run weren't read yet.
    left: usize,
}

/// Rows whose levels are stored together.
#[derive(Clone, Copy)]
enum Run {
    Null,
    Present,
    /// One bit for each row, up to this bit of all levels.
    Packed { end: usize },
}

impl<'a> Levels<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Levels { reader: Reader::new(data), run: Run::Null, left: 0 }
    }

    fn next_run(&mut self) {
        require(!self.reader.is_empty(), "there are fewer levels than rows");
        let header = self.reader.varint() as usize;
        if header & 1 == 0 {
            self.run = if self.reader.byte() == 0 { Run::Null } else { Run::Present };
            self.left = header >> 1;
        } else {
            let bytes = self.reader.bytes(header >> 1).len();
            self.run = Run::Packed { end: self.reader.pos * 8 };
            self.left = bytes * 8;
        }
    }

    /// Moves on by this many rows if none of them is null, as long as that's clear without looking at each of them.
    pub fn skip_present(&mut self, rows: usize) -> bool {
        if self.left == 0 && !self.reader.is_empty() {
            self.next_run();
        }
        let are_present = matches!(self.run, Run::Present) && self.left >= rows;
        if are_present {
            self.left -= rows;
        }
        are_present
    }

    /// Sets the bits of the next `rows` rows that aren't null, starting with bit `at`. They have to
    /// be 0 before. Returns how many were set.
    ///
    /// `bitmap` needs 8 more bytes than are used.
    pub fn read(&mut self, bitmap: &mut [u8], mut at: usize, mut rows: usize) -> usize {
        let mut set = 0;
        while rows > 0 {
            if self.left == 0 {
                self.next_run();
            }
            let count = rows.min(self.left);
            match self.run {
                Run::Null => {}
                Run::Present => set += set_bits(bitmap, at, count, |_| u64::MAX),
                Run::Packed { end } => {
                    let first = end - self.left;
                    set += set_bits(bitmap, at, count, |i| bits_at(self.reader.data, first + i));
                }
            }
            self.left -= count;
            rows -= count;
            at += count;
        }
        set
    }
}

/// Sets bits from `at` on, given at least 56 of them from any one on. Returns how many aren't 0.
fn set_bits(bitmap: &mut [u8], at: usize, count: usize, bits: impl Fn(usize) -> u64) -> usize {
    let (mut done, mut set) = (0, 0);
    while done < count {
        // This many always fit in a word, wherever they start within a byte.
        let n = (count - done).min(56);
        let bits = bits(done) & ((1 << n) - 1);
        let word: &mut [u8; 8] = bitmap[(at + done) / 8..].first_chunk_mut().unwrap();
        *word = (u64::from_le_bytes(*word) | bits << ((at + done) % 8)).to_le_bytes();
        set += bits.count_ones() as usize;
        done += n;
    }
    set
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
