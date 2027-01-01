//! Which rows to look at, if a few of them should tell what a whole table is like.
//!
//! Values that are close together are often similar, so the rows come from many places. But reading a value means decompressing
//! everything before it in its page, and pages can be as large as a row group. So most places are at the start of a row group, and
//! next to each other.
//!
//! A format that's asked for [a sample](crate::ReadWith::is_sample) reads these [`places`] of these [`parts`], so that all of them choose their rows in the same way.

use crate::BATCH;
use std::ops::Range;

/// How many places there are in a table, and how many rows each of them has. With this many rows, a filter that keeps one in a
/// thousand is easy to tell apart from one that keeps nothing.
pub const PLACES: usize = 64;
pub const ROWS: usize = 256;

/// The most and the fewest row groups that are looked at, unless there are fewer.
const PARTS: Range<usize> = 3..16;

/// About how many bytes a sample may read, if that's enough for the fewest row groups.
const BYTES: usize = 4 << 20;

/// The fewest places that are far apart. If there are fewer row groups than this, some places are in the middle of them.
const FAR_APART: usize = 8;

/// How far apart other places are. It's not a power of two, because patterns in the data often repeat after one.
const DISTANCE: usize = 29 * WORD;

/// Batches have to start at whole words of a bitmap.
pub const WORD: usize = 64;

/// How many files are open when a table is made, if only its rows say what the columns are. If the first one is too short, a format can look at the others as well.
pub const FIRST_FILES: usize = 32;

/// Picks this many things of `count`, evenly from all of them.
pub fn pick(count: usize, wanted: usize) -> impl Iterator<Item = usize> {
    let wanted = wanted.min(count);
    (0..wanted).map(move |i| (2 * i + 1) * count / (2 * wanted))
}

/// The row groups to look at, by number, given how many bytes have to be read of all of them.
pub fn parts(count: usize, bytes: usize) -> impl Iterator<Item = usize> {
    pick(count, (BYTES * count / bytes.max(1)).clamp(PARTS.start, PARTS.end))
}

/// The rows to look at in one of `parts` row groups that has this many. They are in order, and never overlap.
pub fn places(rows: usize, parts: usize) -> Vec<Range<usize>> {
    // Some places are next to each other, and these groups of them are far apart.
    let windows = FAR_APART.div_ceil(parts);
    let each = PLACES.div_ceil(windows * parts);
    let window = rows / windows;
    let distance = DISTANCE.min(window / each);
    if distance < ROWS + WORD {
        return (0..rows).step_by(BATCH).map(|start| start..rows.min(start + BATCH)).collect();
    }
    let starts = (0..windows * each).map(|i| (i / each * window + i % each * distance) / WORD * WORD);
    starts.map(|start| start..start + ROWS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_in_order() {
        let small = (0..25_000).step_by(97);
        for rows in small.chain([1, 2048, 4096, 16_384, 122_880, 1 << 20, 10_000_000]) {
            for parts in 1..=PARTS.end {
                let places = places(rows, parts);
                assert!(places.iter().all(|place| place.start < place.end && place.end <= rows && place.start % 64 == 0), "{rows} {parts} {places:?}");
                assert!(places.windows(2).all(|pair| pair[0].end <= pair[1].start), "{rows} {parts} {places:?}");
                let count: usize = places.iter().map(|place| place.len()).sum();
                assert!(count == rows || count * parts >= PLACES * ROWS, "{count} of {rows} rows, {parts} parts");
                if parts >= FAR_APART {
                    assert!(count == rows || places.last().unwrap().end <= PLACES / FAR_APART * DISTANCE);
                }
            }
        }
    }

    #[test]
    fn picks_from_everywhere() {
        assert_eq!(pick(3, 16).collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(pick(100, 4).collect::<Vec<_>>(), [12, 37, 62, 87]);
        assert_eq!(pick(0, 4).count(), 0);
        assert_eq!([0, 40 << 20, 1 << 30].map(|bytes| parts(100, bytes).count()), [16, 10, 3]);
    }
}
