//! Definition levels, which say for each row of an optional column whether it has a value.

use super::thrift::Reader;
use crate::{broken::require, kernels::{levels_reached, unpack_levels}};
#[cfg(test)]
use compiler::levels::PACKED_SLACK;
use compiler::levels::LEVELS_AT_ONCE;
use std::ops::Range;

/// What the definition levels of a column mean, if there are no lists. Such a level says how much of what's around a value is there: for a field of a struct that can be null
/// as well, it's 0 without the struct, 1 if only the field is null, and 2 for a value.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Definition {
    /// From which level on there's something. For most columns, that's a value. But it can also be the struct that it's in.
    pub present: u8,
    /// The one of a value. That's how large they can be, so it decides how many bits each of them has.
    pub most: u8,
}

pub struct Levels<'a> {
    reader: Reader<'a>,
    present: u8,
    /// How many bits each level has.
    width: usize,
    run: Run,
    /// How many rows of the run weren't read yet.
    left: usize,
}

/// Rows whose levels are stored together.
#[derive(Clone, Copy)]
enum Run {
    Null,
    Present,
    /// The levels right after each other, from this byte on, and how many there are.
    Packed { start: usize, count: usize },
}

/// How many rows are unpacked at once if their levels have more than one bit.
const UNPACKED: usize = 1024;

impl<'a> Levels<'a> {
    /// There have to be [`PACKED_SLACK`] more bytes after the data.
    pub fn new(data: &'a [u8], Definition { present, most }: Definition) -> Self {
        Levels { reader: Reader::new(data), present, width: (u8::BITS - most.leading_zeros()) as usize, run: Run::Null, left: 0 }
    }

    fn next_run(&mut self) {
        require(!self.reader.is_empty(), "there are fewer levels than rows");
        let header = self.reader.varint() as usize;
        if header & 1 == 0 {
            self.run = if self.reader.byte() < self.present { Run::Null } else { Run::Present };
            self.left = header >> 1;
        } else {
            // Some writers cut the last group short.
            let len = (header >> 1).saturating_mul(self.width).min(self.reader.data.len() - self.reader.pos);
            self.left = len * 8 / self.width;
            self.run = Run::Packed { start: self.reader.pos, count: self.left };
            self.reader.bytes(len);
        }
    }

    /// Unpacks up to [`UNPACKED`] levels, but at least one, of a run that starts at a byte, from any one on. Each of them becomes a bit, which says whether there's something. Also returns
    /// where the first one is.
    fn unpacked(&self, start: usize, first: usize, rows: usize) -> ([u8; UNPACKED / 8 + 24], usize) {
        // 8 levels always start at a byte.
        let (group, skipped) = (first / 8, first % 8);
        let groups = (skipped + rows).div_ceil(8);
        let mut levels = [0u8; (UNPACKED + 8).next_multiple_of(LEVELS_AT_ONCE)];
        let mut bits = [0; UNPACKED / 8 + 24];
        unsafe {
            unpack_levels(self.width)(self.reader.data[start + group * self.width..].as_ptr(), groups, levels.as_mut_ptr());
            levels_reached()(levels.as_ptr(), groups * 8, self.present.into(), bits.as_mut_ptr().cast());
        }
        (bits, skipped)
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
            // A run can be empty.
            while self.left == 0 {
                self.next_run();
            }
            let mut count = rows.min(self.left);
            match self.run {
                Run::Null => {}
                Run::Present => set += set_bits(bitmap, at, count, |_| u64::MAX),
                Run::Packed { start, count: all } if self.width == 1 => {
                    let first = start * 8 + all - self.left;
                    set += set_bits(bitmap, at, count, |i| bits_at(self.reader.data, first + i));
                }
                Run::Packed { start, count: all } => {
                    count = count.min(UNPACKED);
                    let (bits, first) = self.unpacked(start, all - self.left, count);
                    set += set_bits(bitmap, at, count, |i| bits_at(&bits, first + i));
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
            let mut levels = Levels::new(&data, Definition { present: 1, most: 1 });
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

    /// For a field that's within other structs, and for these structs.
    #[test]
    fn levels_with_several_bits() {
        let mut random = 1u64;
        let mut below = |end: u64| {
            random = random.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(0x1405_7b7e_f767_814f);
            (random >> 33) % end
        };
        for most in [2u8, 3, 4, 7, 9, 60] {
            let width = (u8::BITS - most.leading_zeros()) as usize;
            let (mut data, mut all) = (vec![], vec![]);
            for run in 0..20 {
                if run % 4 == 1 {
                    // Both kinds without any levels.
                    data.extend([1, 0, most]);
                }
                if run % 3 == 0 {
                    let (level, count) = (below(most as u64 + 1) as u8, 1 + below(60) as usize);
                    data.extend([(count * 2) as u8, level]);
                    all.extend(vec![level; count]);
                    continue;
                }
                let groups = 1 + below(if run == 5 { 60 } else { 9 }) as usize;
                let levels: Vec<u8> = (0..groups * 8).map(|_| if below(3) > 0 { most } else { below(most as u64 + 1) as u8 }).collect();
                data.push((groups * 2 + 1) as u8);
                let mut packed = vec![0; groups * width];
                levels.iter().enumerate().for_each(|(i, level)| (0..width).for_each(|bit| packed[(i * width + bit) / 8] |= (level >> bit & 1) << ((i * width + bit) % 8)));
                data.extend(packed);
                all.extend(levels);
            }
            let len = data.len();
            data.resize(len + PACKED_SLACK, 0xff);
            for present in 1..=most {
                for piece in [1, 7, 100, 2048] {
                    let mut levels = Levels::new(&data[..len], Definition { present, most });
                    let mut bitmap = vec![0; all.len() / 8 + 9];
                    let set: usize = (0..all.len()).step_by(piece).map(|at| levels.read(&mut bitmap, at, piece.min(all.len() - at))).sum();
                    let bits: Vec<bool> = (0..all.len()).map(|i| bitmap[i / 8] >> (i % 8) & 1 == 1).collect();
                    assert_eq!(bits, all.iter().map(|level| *level >= present).collect::<Vec<_>>(), "{present} of {most}, in pieces of {piece}");
                    assert_eq!(set, bits.iter().filter(|bit| **bit).count());
                }
            }
        }
    }
}
