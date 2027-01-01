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
