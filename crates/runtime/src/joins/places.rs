//! Finds out where the rows of a stored table go, so that those with the same key are next to each other.
//!
//! Rows are first split into parts by the number of their key, and then each part is finished by one thread. No other part has rows with
//! the same keys. This also means that the counts for a part fit in the cache, however many keys there are.

use super::building::{Building, List, prefix_sums};
use crate::Result;

pub struct Places<'m> {
    /// The place of each row. `None` if they stay where they are.
    pub of_rows: Option<List<'m, u32>>,
    /// Where the rows of each key start, given its number, and the end of the last ones. After that, two more numbers follow, as if there
    /// were two more keys: one for all rows whose key is null, and one for the row after all others, which stands for no match. `None` if
    /// all keys are different. Then they have the numbers of their rows.
    pub starts: Option<List<'m, u32>>,
    /// The most rows with the same key.
    pub most_matches: usize,
    /// For each place, what the rows with the same key are sorted by, if they are.
    pub order: Option<List<'m, i64>>,
    /// Whether that's the same for some rows with the same key.
    pub has_ties: bool,
}

/// If a row has fewer others with the same key than this on average, it's faster to look at all of them than to sort them.
const ENOUGH_TO_SORT: usize = 8;

/// About how many rows a part has, if all keys have about as many.
const PART: usize = 1 << 16;
/// With more, there would be too many places to write to at the same time.
const MOST_PARTS: usize = 256;
/// How many rows of a sample there are for each part that is sorted.
const SAMPLES: usize = 32;

impl<'m> Places<'m> {
    /// Takes the number of the key for each row, and how many keys there are. Without these numbers, every row has a key of its own,
    /// with the number of the row.
    pub fn new(building: &Building<'_, 'm>, numbers: Option<List<'m, u32>>, keys: usize) -> Result<Self> {
        let rows = building.rows;
        let numbers = match numbers {
            _ if building.only_keys => return Ok(Places { of_rows: None, starts: None, most_matches: 1, order: None, has_ties: false }),
            Some(numbers) if keys < rows => numbers,
            of_rows => return Ok(Places { of_rows, starts: None, most_matches: 1, order: None, has_ties: false }),
        };
        let has_order = building.chunks.first().is_some_and(|(_, chunk)| !chunk.order.is_empty());
        if has_order && (building.always_sorts || rows >= ENOUGH_TO_SORT * keys) {
            return Places::sorted(building, numbers, keys);
        }
        let parts = (rows / PART).next_power_of_two().min(MOST_PARTS);
        let shift = (keys.next_power_of_two() / parts).max(1).ilog2();
        let parts = keys.div_ceil(1 << shift);
        // The number of the key in the high half, and the one of the row in the low half.
        let moved = building.list::<u64>(rows)?;
        let starts_of_parts = building.each_chunk(|first, chunk| {
            let rows = first..first + chunk.rows;
            let (numbers, moved) = unsafe { (numbers.read(rows.clone()), moved.part(rows.clone())) };
            let mut counts = vec![0; parts];
            numbers.iter().for_each(|number| counts[(number >> shift) as usize] += 1);
            let (starts, _) = prefix_sums(&counts);
            let mut next = starts.clone();
            for (row, number) in rows.zip(numbers) {
                let next = &mut next[(number >> shift) as usize];
                moved[*next] = (*number as u64) << 32 | row as u64;
                *next += 1;
            }
            starts
        })?;
        // They may have to be sorted after all.
        let numbers = Some(numbers).filter(|_| has_order);

        let rows_of = |part: usize| {
            let chunks = building.chunks.iter().zip(&starts_of_parts).map(move |((first, chunk), starts)| {
                let end = starts.get(part + 1).copied().unwrap_or(chunk.rows);
                first + starts[part]..first + end
            });
            chunks.flat_map(|rows| unsafe { moved.read(rows) }).map(|row| ((row >> 32) as usize, *row as u32 as usize))
        };
        let end_of = |part: usize| -> usize {
            building.chunks.iter().zip(&starts_of_parts).map(|((_, chunk), starts)| starts.get(part + 1).copied().unwrap_or(chunk.rows)).sum()
        };
        let (places, starts) = (building.list::<u32>(rows)?, building.list::<u32>(keys + 3)?);
        let all = rows + building.without_key;
        [rows, all, all + 1].into_iter().enumerate().for_each(|(i, start)| unsafe { starts.set(keys + i, start as u32) });
        let most = building.each(rows, parts, |part| {
            let first = part << shift;
            let starts = unsafe { starts.part(first..(first + (1 << shift)).min(keys)) };
            // First the number of rows with each key, and then where the next one of them goes.
            let mut next = vec![0u32; starts.len()];
            rows_of(part).for_each(|(number, _)| next[number - first] += 1);
            let most = next.iter().copied().max().unwrap_or(0);
            let mut end = if part == 0 { 0 } else { end_of(part - 1) as u32 };
            for (start, next) in starts.iter_mut().zip(&mut next) {
                *start = end;
                end += std::mem::replace(next, end);
            }
            rows_of(part).for_each(|(number, row)| {
                let next = &mut next[number - first];
                unsafe { places.set(row, *next) };
                *next += 1;
            });
            most as usize
        })?;
        if let Some(numbers) = numbers {
            // A few keys can have most of the rows.
            let pairs = building.each_range(keys, |_, keys| keys.map(|key| unsafe { starts.get(key + 1) - starts.get(key) } as u64).map(|rows| rows * rows).sum::<u64>())?;
            if pairs.into_iter().sum::<u64>() > (ENOUGH_TO_SORT * rows) as u64 {
                drop((moved, places, starts));
                return Places::sorted(building, numbers, keys);
            }
        }
        Ok(Places { of_rows: Some(places), starts: Some(starts), most_matches: most.into_iter().max().unwrap_or(1), order: None, has_ties: false })
    }

    /// The same, where the rows with each key are sorted. A sample of all rows says how to split them into parts of about the same size,
    /// and each thread then sorts some of these. So it doesn't matter how many keys there are.
    fn sorted(building: &Building<'_, 'm>, numbers: List<'m, u32>, keys: usize) -> Result<Self> {
        let rows = building.rows;
        // The number of the key, what it's sorted by, and the number of the row.
        type Entry = (u32, i64, u32);
        let entry = |chunk: &super::store::Chunk, first: usize, row: usize| -> Entry { (unsafe { numbers.get(first + row) }, chunk.order[row], (first + row) as u32) };
        let parts = rows.div_ceil(PART / 2).min(MOST_PARTS);
        let mut sample: Vec<Entry> = vec![];
        let step = (rows / (parts * SAMPLES)).max(1);
        for (first, chunk) in &building.chunks {
            sample.extend((0..chunk.rows).step_by(step).map(|row| entry(chunk, *first, row)));
        }
        sample.sort_unstable();
        let splitters: Vec<Entry> = (1..parts).map(|part| sample[part * sample.len() / parts]).collect();
        let part_of = |entry: &Entry| splitters.partition_point(|splitter| splitter <= entry);
        let moved = building.list::<Entry>(rows)?;
        let starts_of_parts = building.each_chunk(|first, chunk| {
            let moved = unsafe { moved.part(first..first + chunk.rows) };
            let of: Vec<u8> = (0..chunk.rows).map(|row| part_of(&entry(chunk, first, row)) as u8).collect();
            let mut counts = vec![0; parts];
            of.iter().for_each(|part| counts[*part as usize] += 1);
            let (starts, _) = prefix_sums(&counts);
            let mut next = starts.clone();
            for (row, part) in of.iter().enumerate() {
                moved[next[*part as usize]] = entry(chunk, first, row);
                next[*part as usize] += 1;
            }
            starts
        })?;
        drop(numbers);
        let of_part = |part: usize| {
            building.chunks.iter().zip(&starts_of_parts).map(move |((first, chunk), starts)| {
                let end = starts.get(part + 1).copied().unwrap_or(chunk.rows);
                first + starts[part]..first + end
            })
        };
        let sizes: Vec<usize> = (0..parts).map(|part| of_part(part).map(|rows| rows.len()).sum()).collect();
        let (first_of_part, _) = prefix_sums(&sizes);
        let (places, starts, order) = (building.list::<u32>(rows)?, building.list::<u32>(keys + 3)?, building.list::<i64>(rows)?);
        let ends = building.each(rows, parts, |part| {
            let mut entries: Vec<Entry> = Vec::with_capacity(sizes[part]);
            of_part(part).for_each(|rows| entries.extend_from_slice(unsafe { moved.read(rows) }));
            entries.sort_unstable();
            let mut before = None;
            for (place, (key, value, row)) in (first_of_part[part]..).zip(&entries) {
                unsafe {
                    places.set(*row as usize, place as u32);
                    order.set(place, *value);
                    // The first key of a part can start in an earlier one.
                    if before.is_some_and(|before| before != *key) {
                        starts.set(*key as usize, place as u32);
                    }
                }
                before = Some(*key);
            }
            let is_same = |a: &Entry, b: &Entry| (a.0, a.1) == (b.0, b.1);
            entries.first().zip(entries.last()).map(|(first, last)| (*first, *last, entries.is_sorted_by(|a, b| !is_same(a, b))))
        })?;
        let (mut before, mut has_ties): (Option<Entry>, bool) = (None, false);
        for (part, (first, last, are_different)) in ends.into_iter().enumerate().filter_map(|(part, ends)| Some((part, ends?))) {
            if before.is_none_or(|before| before.0 != first.0) {
                unsafe { starts.set(first.0 as usize, first_of_part[part] as u32) };
            }
            has_ties |= !are_different || before.is_some_and(|before| (before.0, before.1) == (first.0, first.1));
            before = Some(last);
        }
        let all = rows + building.without_key;
        [rows, all, all + 1].into_iter().enumerate().for_each(|(i, start)| unsafe { starts.set(keys + i, start as u32) });
        let most = building.each_range(keys, |_, keys| keys.map(|key| unsafe { starts.get(key + 1) - starts.get(key) }).max().unwrap_or(0))?;
        Ok(Places { of_rows: Some(places), starts: Some(starts), most_matches: most.into_iter().max().unwrap_or(1) as usize, order: Some(order), has_ties })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cancel, joins::store::Chunk, limit::QueryMemory};

    /// Rows are sorted in two parts, and nobody else notices if the only two that are the same are in different ones.
    #[test]
    fn a_tie_between_two_parts() {
        const ROWS: usize = 40_000;
        let (memory, cancel) = (QueryMemory::new(1 << 30), Cancel::default());
        // The first part ends right before one of these.
        let step = ROWS / (2 * SAMPLES);
        for second in (0..2 * SAMPLES).map(|sample| sample * step) {
            let mut chunk = Chunk::with_keys(vec![0; ROWS], 1, &memory).unwrap();
            chunk.order = (0..ROWS as i64).collect();
            if second > 0 {
                chunk.order[second - 1] = second as i64;
            }
            let building = Building::new([&chunk].into_iter(), 2, &memory, &cancel);
            let places = Places::sorted(&building, building.defaults(ROWS).unwrap(), 1).unwrap();
            assert_eq!((places.has_ties, places.most_matches), (second > 0, ROWS), "{second}");
        }
    }
}
