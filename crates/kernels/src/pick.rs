//! Picks some of the values of a column, given their positions or their rows.

use crate::{cached::decode, generate::decode::Decoder};
use extension::{BATCH, ColumnBatch, ColumnType, ROWS_PER_STEP};
use std::{ops::Range, ptr::null, slice::from_raw_parts};

/// Kernels work on this many values at once, so there has to be room for more than a batch.
pub const ROOM: usize = BATCH + ROWS_PER_STEP;

/// Picks the values at some positions.
///
/// # Safety
/// After the positions come some more, up to a multiple of 8, which have to be valid as well. Their values are also written.
pub unsafe fn pick_at(ty: ColumnType, from: *const u8, positions: *const u32, count: usize, to: *mut u8) {
    if count > 0 {
        unsafe { decode(Decoder::Gather { ty })(from, count.div_ceil(ROWS_PER_STEP), positions.cast_mut().cast(), to) };
    }
}

/// Where the values of some rows of the batch are, and which rows have one. After the positions come 7 zeros.
pub fn find_some(all: &[u8], rows: &[u32], positions: &mut Vec<u32>, valid: &mut Vec<u8>) {
    valid.clear();
    valid.resize(rows.len().div_ceil(64) * 8, 0);
    find_present(all, 0, rows, 0..rows.len(), positions, valid);
    let count = positions.len();
    positions.extend([0; ROWS_PER_STEP]);
    positions.truncate(count);
}

/// The same with room for up to a batch of them.
///
/// # Safety
/// See [`pick_at`].
pub unsafe fn pick<T: Copy + Default>(ty: ColumnType, from: *const T, positions: &[u32], to: &mut Vec<T>) {
    to.resize(ROOM, T::default());
    unsafe { pick_at(ty, from.cast(), positions.as_ptr(), positions.len(), to.as_mut_ptr().cast()) };
}

/// The bits at some positions, for a bitmap of nulls.
///
/// # Safety
/// All of these have to be there.
pub unsafe fn pick_bits(from: *const u8, positions: &[u32], to: &mut Vec<u8>) {
    to.clear();
    for positions in positions.chunks(64) {
        let bit = |at: &u32| unsafe { *from.add(*at as usize / 8) } as u64 >> (at % 8) & 1;
        let word = positions.iter().enumerate().fold(0, |word, (i, at)| word | bit(at) << i);
        to.extend(word.to_le_bytes());
    }
}

/// Finds out which rows have a value, given the bits of all rows, and where these values are among those that come after the
/// row `first`. The rows are in order. Sets their bits by their places in `rows`, but only looks at those in the range.
pub fn find_present(valid: &[u8], first: usize, rows: &[u32], range: Range<usize>, positions: &mut Vec<u32>, bits: &mut [u8]) {
    /// That's a whole batch. Only the entries of lists can be more.
    const WORDS: usize = BATCH / 64;
    let (mut next, end) = (range.start, range.end);
    // Nobody can predict whether a row has a value, so its position is always written.
    positions.resize(end - next, 0);
    let out = positions.as_mut_ptr();
    let (mut found, mut start) = (0, first / 64);
    let mut count = 0u32.wrapping_sub((valid[start * 8..].iter().take(8).rev().fold(0u64, |word, byte| word << 8 | *byte as u64) & ((1 << (first % 64)) - 1)).count_ones());
    while next < end {
        // The bitmap can end within a word.
        let mut words = [[0; 8]; WORDS];
        let bytes = &valid[start * 8..];
        let bytes = &bytes[..bytes.len().min(WORDS * 8)];
        words.as_flattened_mut()[..bytes.len()].copy_from_slice(bytes);
        let words = words.map(u64::from_le_bytes);
        // How many values come before each word, without those before `first`. One less, because a row is counted together with its own value.
        let before = words.map(|word| {
            count = count.wrapping_add(word.count_ones());
            count.wrapping_sub(word.count_ones()).wrapping_sub(1)
        });
        let is_here = |row: u32| row as usize / 64 < start + WORDS;
        let until = if is_here(rows[end - 1]) { end } else { next + rows[next..end].partition_point(|row| is_here(*row)) };
        while next < until {
            // The bits for up to 64 rows are collected in a register. Otherwise, each row would have to wait for the one before.
            let now = until.min((next / 64 + 1) * 64);
            let mut set = 0u64;
            for (i, row) in (next..now).zip(&rows[next..now]) {
                let row = *row as usize;
                // It's in this window, so this changes nothing. But then, nobody has to check it.
                let word = row.wrapping_sub(start * 64) / 64 % WORDS;
                // The bit of this row is the highest one.
                let up_to_row = words[word] << (!row % 64);
                // There's room for all of them, and `found` is never ahead of `i`.
                unsafe { out.add(found).write(before[word].wrapping_add(up_to_row.count_ones())) };
                let is_there = up_to_row >> 63;
                found += is_there as usize;
                set |= is_there << (i % 64);
            }
            for (bits, set) in bits[next / 64 * 8..now.div_ceil(8)].iter_mut().zip(set.to_le_bytes()) {
                *bits |= set;
            }
            next = now;
        }
        start += WORDS;
    }
    positions.truncate(found);
}

/// Copies the values at some positions to the start of a buffer, which needs room for 7 more.
///
/// # Safety
/// There have to be values at all of these positions.
pub unsafe fn gather(ty: ColumnType, from: *const u8, positions: &[u32], to: &mut [u8]) {
    let kernel = decode(Decoder::Gather { ty });
    let (groups, rest) = positions.as_chunks::<ROWS_PER_STEP>();
    let (many, last) = to.split_at_mut(groups.len() * ROWS_PER_STEP * ty.width());
    if !groups.is_empty() {
        unsafe { kernel(from, groups.len(), groups.as_ptr().cast_mut().cast(), many.as_mut_ptr()) };
    }
    if let Some(first) = rest.first() {
        // The kernel always takes 8 of them.
        let mut group = [*first; ROWS_PER_STEP];
        group[..rest.len()].copy_from_slice(rest);
        assert!(last.len() >= ROWS_PER_STEP * ty.width());
        unsafe { kernel(from, 1, group.as_mut_ptr().cast(), last.as_mut_ptr()) };
    }
}

/// Values that were picked from others.
#[derive(Default)]
pub struct Picked {
    pub values: Vec<u8>,
    pub valid: Vec<u8>,
}

impl Picked {
    /// Takes other numbers, but not more than a batch.
    pub fn numbers(&mut self, numbers: impl Iterator<Item = i32>) -> ColumnBatch {
        self.values.clear();
        numbers.for_each(|number| self.values.extend(number.to_le_bytes()));
        self.values.resize((BATCH + ROWS_PER_STEP) * size_of::<i32>(), 0);
        ColumnBatch { values: self.values.as_ptr(), valid: null() }
    }

    /// Picks the values at some positions.
    pub fn pick(&mut self, from: ColumnBatch, ty: ColumnType, positions: &[u32]) -> ColumnBatch {
        self.values.resize((BATCH + ROWS_PER_STEP) * ty.width(), 0);
        unsafe { gather(ty, from.values, positions, &mut self.values) };
        if from.valid.is_null() {
            return ColumnBatch { values: self.values.as_ptr(), valid: null() };
        }
        unsafe { pick_bits(from.valid, positions, &mut self.valid) };
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ptr() }
    }

    /// The opposite: puts values at some positions of a batch. There's anything at the others.
    pub fn put_back(&mut self, from: ColumnBatch, ty: ColumnType, positions: &[u32]) -> ColumnBatch {
        let width = ty.width();
        self.values.resize((BATCH + ROWS_PER_STEP) * width, 0);
        let values = unsafe { from_raw_parts(from.values, positions.len() * width) };
        for (value, at) in values.chunks_exact(width).zip(positions) {
            self.values[*at as usize * width..][..width].copy_from_slice(value);
        }
        if from.valid.is_null() {
            return ColumnBatch { values: self.values.as_ptr(), valid: null() };
        }
        self.valid.clear();
        self.valid.resize(BATCH.div_ceil(64) * 8, 0);
        for (i, at) in positions.iter().enumerate() {
            let bit = unsafe { *from.valid.add(i / 8) } >> (i % 8) & 1;
            self.valid[*at as usize / 8] |= bit << (at % 8);
        }
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ptr() }
    }
}

/// At least 56 bits, starting with any one. There are zeros after the end of the data.
#[inline]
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

    /// Compared with looking at each bit, for some of the rows of a batch whose first ones come from another page.
    #[test]
    fn rows_with_a_value() {
        for seed in random::seeds("PRESENT_SEED", "PRESENT", 300) {
            let mut state = seed;
            let mut below = |end: usize| (random::next(&mut state) % end as u64) as usize;
            let most = if below(4) == 0 { 5 * BATCH } else { BATCH };
            let (nulls, share, rows) = (below(101), below(101), 1 + below(most));
            let valid: Vec<bool> = (0..rows).map(|_| below(100) >= nulls).collect();
            let mut bitmap = vec![0u8; rows.div_ceil(8)];
            valid.iter().enumerate().for_each(|(row, valid)| bitmap[row / 8] |= (*valid as u8) << (row % 8));
            let wanted: Vec<u32> = (0..rows as u32).filter(|_| below(100) < share).collect();
            let first = below(rows);
            let from = wanted.partition_point(|row| (*row as usize) < first);
            let expected: Vec<u32> = wanted[from..].iter().filter(|row| valid[**row as usize]).map(|row| valid[first..*row as usize].iter().filter(|valid| **valid).count() as u32).collect();
            let (mut positions, mut bits) = (vec![7; 3], vec![0u8; wanted.len().div_ceil(64) * 8]);
            find_present(&bitmap, first, &wanted, from..wanted.len(), &mut positions, &mut bits);
            assert_eq!(positions, expected, "PRESENT_SEED={seed}");
            assert!((0..wanted.len()).all(|i| bits[i / 8] >> (i % 8) & 1 == (i >= from && valid[wanted[i] as usize]) as u8), "PRESENT_SEED={seed}");
        }
    }
}
