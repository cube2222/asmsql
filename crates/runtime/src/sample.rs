//! Which rows to look at, if a few of them should tell what a whole table is like.
//!
//! Values that are close together are often similar, so the rows come from many places. But reading a value means decompressing
//! everything before it in its page, and pages can be as large as a row group. So most places are at the start of a row group, and
//! next to each other.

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

/// How far apart other places are.
const DISTANCE: usize = 2048;

/// Picks this many things of `count`, evenly from all of them.
pub fn pick(count: usize, wanted: usize) -> impl Iterator<Item = usize> {
    let wanted = wanted.min(count);
    (0..wanted).map(move |i| (2 * i + 1) * count / (2 * wanted))
}

/// The row groups to look at, by number, given how many bytes have to be read of all of them.
pub fn parts(count: usize, bytes: usize) -> impl Iterator<Item = usize> {
    pick(count, (BYTES * count / bytes.max(1)).clamp(PARTS.start, PARTS.end))
}

/// The rows to look at in one of `parts` row groups that has this many.
pub fn places(rows: usize, parts: usize) -> Vec<Range<usize>> {
    let count = PLACES.div_ceil(parts);
    if rows <= count * ROWS {
        return (0..rows).step_by(DISTANCE).map(|start| start..rows.min(start + DISTANCE)).collect();
    }
    let windows = FAR_APART.div_ceil(parts).min(count);
    let (each, distance) = (count.div_ceil(windows), DISTANCE.min(rows / count));
    let start = |i: usize| i / each * (rows / windows) + i % each * distance;
    // Batches have to start at whole words of a bitmap.
    (0..count).map(|i| start(i) / 64 * 64).map(|start| start..rows.min(start + ROWS)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_are_in_order() {
        for rows in [1, 100, 2048, 5000, 16_384, 16_385, 20_000, 122_880, 1 << 20, 10_000_000] {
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
