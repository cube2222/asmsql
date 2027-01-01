//! Picks some of the values of a column, given their positions or their rows.

use crate::{cached::decode, generate::decode::Decoder};
use extension::{BATCH, ColumnType, ROWS_PER_STEP};
use std::ops::Range;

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
