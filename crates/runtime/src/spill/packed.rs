//! Makes blocks smaller before they're written.
//!
//! Rows are split into their [bytes](compiler::planes), and those that are the same in all rows are left out. That's so fast that writing less already makes up for it, also if the disk
//! is just the page cache. zstd comes on top if [there's time for it](super::Spill::has_time), because the bytes next to each other are similar then.
//!
//! ```text
//! texts │ for each 8 bytes of a row: which of them differ, and what the first row has there │ first differing byte of all rows │ second one │ …
//! ```

use crate::{compress, kernels, zstd};
use compiler::planes::{PLANE_ROWS, PLANES, PlaneKernel, Planes};
use std::ptr::null_mut;

/// How many bytes after the end of its input [`decompress`] may read, and after its output it may write.
pub const SLACK: usize = if zstd::SLACK > 64 { zstd::SLACK } else { 64 };

/// If less than one in this many bytes is saved, it's not worth it.
const LEAST_SAVED: usize = 8;

/// What has to be known about each number of a row.
const HEADER: usize = 16;

/// How many bytes splitting some rows can need at most.
pub fn most_bytes(rows: usize, size: usize) -> usize {
    rows + size.div_ceil(8) * HEADER
}

/// Where the 64-bit numbers of a row are, and which of their bits count. If the row has 4 bytes more, the last number overlaps with the one before. It's the first one here, so that
/// joining the others replaces what's wrong in it.
fn numbers(size: usize) -> impl Iterator<Item = (usize, u64)> {
    let last = (!size.is_multiple_of(8)).then(|| (size - 8, u64::MAX << (8 * (8 - size % 8))));
    last.into_iter().chain((0..size / 8).map(|word| (word * 8, u64::MAX)))
}

/// Whether a byte isn't the same everywhere.
fn differs(mask: u64, plane: usize) -> bool {
    mask >> (8 * plane) & 0xff != 0
}

/// The number at this place.
unsafe fn read(from: *const u8) -> u64 {
    unsafe { from.cast::<u64>().read_unaligned() }
}

/// Adds the bytes of rows that differ to `out`, which has room for [as many as there can be](most_bytes). Does nothing and returns false if that's hardly less. All pieces have at least
/// one row.
///
/// # Safety
/// There must be so many bytes in each of the pieces.
pub unsafe fn split(pieces: &[(*const u8, usize)], size: usize, out: &mut Vec<u8>) -> bool {
    if size < 8 {
        return false;
    }
    let (first, _) = pieces[0];
    let mask = |(place, counts): (usize, u64)| {
        let of_piece = |(rows, bytes): &(*const u8, usize)| unsafe {
            let start = rows.add(place);
            read(start) ^ read(first.add(place)) | kernels::differences()(start.cast(), size, bytes / size)
        };
        (place, pieces.iter().fold(0, |mask, piece| mask | of_piece(piece)) & counts)
    };
    let masks: Vec<(usize, u64)> = numbers(size).map(mask).collect();
    let (all, count) = (pieces.iter().map(|(_, bytes)| bytes).sum::<usize>(), masks.iter().map(|(_, mask)| (0..PLANES).filter(|plane| differs(*mask, *plane)).count()).sum::<usize>());
    let rows = all / size;
    if masks.len() * HEADER + count * rows > all - all / LEAST_SAVED {
        return false;
    }
    masks.iter().for_each(|(place, mask)| [*mask, unsafe { read(first.add(*place)) }].iter().for_each(|number| out.extend(number.to_le_bytes())));
    let mut next = out.spare_capacity_mut()[..count * rows].as_mut_ptr().cast::<u8>();
    for (place, mask) in masks {
        let mut starts = [null_mut(); PLANES];
        for (_, start) in starts.iter_mut().enumerate().filter(|(plane, _)| differs(mask, *plane)) {
            (*start, next) = (next, unsafe { next.add(rows) });
        }
        let mut done = 0;
        for (piece, bytes) in pieces {
            let count = bytes / size;
            unsafe { move_planes(PlaneKernel::Split, piece.add(place).cast_mut(), size, count, starts, done, [0; PLANES]) };
            done += count;
        }
    }
    unsafe { out.set_len(out.len() + count * rows) };
    true
}

/// Puts the rows together again, and returns how many bytes these are from.
///
/// # Safety
/// There must be room for this many rows, and everything has to be from [`split`].
pub unsafe fn join(packed: *const u8, size: usize, count: usize, rows: *mut u8) -> usize {
    let mut next = unsafe { packed.add(numbers(size).count() * HEADER) };
    for (number, (place, _)) in numbers(size).enumerate() {
        let [mask, first] = [0, 8].map(|at| unsafe { read(packed.add(number * HEADER + at)) });
        let mut starts = [null_mut(); PLANES];
        for (_, start) in starts.iter_mut().enumerate().filter(|(plane, _)| differs(mask, *plane)) {
            (*start, next) = (next.cast_mut(), unsafe { next.add(count) });
        }
        unsafe { move_planes(PlaneKernel::Join, rows.add(place), size, count, starts, 0, first.to_le_bytes()) };
    }
    unsafe { next.offset_from(packed) as usize }
}

/// Splits or joins one number of some rows, whose bytes start at `from` in each plane. Those without a plane have the ones in `same`.
///
/// # Safety
/// The rows and planes have to be there.
unsafe fn move_planes(kernel: PlaneKernel, rows: *mut u8, step: usize, count: usize, starts: [*mut u8; PLANES], from: usize, same: [u8; PLANES]) {
    let mut others = same.map(|byte| [byte; PLANE_ROWS]);
    let run = kernels::planes(kernel);
    let whole = count / PLANE_ROWS;
    let place = |others: &mut [[u8; PLANE_ROWS]; PLANES], plane: usize, at: usize| if starts[plane].is_null() { others[plane].as_mut_ptr() } else { starts[plane].wrapping_add(from + at) };
    if whole > 0 {
        let planes = std::array::from_fn(|plane| place(&mut others, plane, 0));
        unsafe { run(&Planes { rows, step, count: whole, planes, steps: starts.map(|start| if start.is_null() { 0 } else { PLANE_ROWS }) }) };
    }
    // The last ones go through memory of their own, because the kernel always takes all of them.
    let (done, left) = (whole * PLANE_ROWS, count % PLANE_ROWS);
    if left == 0 {
        return;
    }
    let (mut numbers, mut bytes) = ([0u64; PLANE_ROWS], others);
    let row = |at: usize| rows.wrapping_add((done + at) * step).cast::<u64>();
    unsafe {
        match kernel {
            PlaneKernel::Split => (0..left).for_each(|at| numbers[at] = row(at).read_unaligned()),
            PlaneKernel::Join => (0..PLANES).filter(|plane| !starts[*plane].is_null()).for_each(|plane| starts[plane].add(from + done).copy_to_nonoverlapping(bytes[plane].as_mut_ptr(), left)),
        }
        run(&Planes { rows: numbers.as_mut_ptr().cast(), step: 8, count: 1, planes: bytes.each_mut().map(|bytes| bytes.as_mut_ptr()), steps: [0; PLANES] });
        match kernel {
            PlaneKernel::Split => (0..PLANES).filter(|plane| !starts[*plane].is_null()).for_each(|plane| starts[plane].add(from + done).copy_from_nonoverlapping(bytes[plane].as_ptr(), left)),
            PlaneKernel::Join => (0..left).for_each(|at| row(at).write_unaligned(numbers[at])),
        }
    }
}

/// With zstd, if that's worth it.
pub fn compress(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    compress::zstd::compress(bytes, &mut out);
    (out.len() < bytes.len() - bytes.len() / LEAST_SAVED).then_some(out)
}

/// # Safety
/// That has to be from [`compress`]. [`SLACK`] bytes after it must be there, and `out` needs room for this many bytes, and [`SLACK`] more.
pub unsafe fn decompress(bytes: &[u8], out: *mut u8, len: usize) {
    unsafe { zstd::decompress(zstd::Around { data: bytes, before: 0, after: 0 }, out, len) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(state: &mut u64, below: u64) -> u64 {
        random::next(state) % below
    }

    /// In several pieces, with all kinds of numbers, and also with rows that don't end after a whole one.
    #[test]
    fn rows_are_split_and_joined() {
        let state = &mut 7;
        let mut splits = 0;
        for round in 0..600 {
            let (halves, pieces) = (1 + random(state, 12) as usize, 1 + random(state, 4) as usize);
            let most: Vec<u64> = (0..halves).map(|_| [1, 200, 70_000, 1 << 32][random(state, 4) as usize]).collect();
            let start: Vec<u32> = (0..halves).map(|_| if random(state, 2) == 0 { 0 } else { random::next(state) as u32 }).collect();
            let all: Vec<Vec<u32>> = (0..pieces).map(|_| {
                let rows = 1 + random(state, [3, 20, 700][round % 3]) as usize;
                (0..rows * halves).map(|at| start[at % halves].wrapping_add(random(state, most[at % halves]) as u32)).collect()
            }).collect();
            let (expected, size) = (all.concat(), halves * 4);
            let rows = expected.len() / halves;
            let parts: Vec<(*const u8, usize)> = all.iter().map(|rows| (rows.as_ptr().cast(), rows.len() * 4)).collect();
            // Something is there already.
            let mut packed = Vec::with_capacity(4 + most_bytes(rows * size, size));
            packed.extend([1, 2, 3]);
            if !unsafe { split(&parts, size, &mut packed) } {
                assert_eq!(packed, [1, 2, 3]);
                continue;
            }
            splits += 1;
            assert!(packed.len() - 3 <= rows * size / 8 * 7 + 7, "round {round}");
            let mut joined = vec![0x55; expected.len() + 1];
            // It must not matter what comes after it.
            let len = packed.len();
            packed.push(9);
            assert_eq!(unsafe { join(packed[3..].as_ptr(), size, rows, joined.as_mut_ptr().cast()) }, len - 3);
            assert_eq!((&joined[..expected.len()], joined[expected.len()]), (&expected[..], 0x55), "round {round}, {rows} rows of {size} bytes");
        }
        assert!(splits > 200, "{splits}");
    }
}
