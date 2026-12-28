//! Finds out where the rows of a stored table go, so that those with the same key are next to each other.
//!
//! Rows are first split into parts by the number of their key, and then each part is finished by one thread. No other part has rows with
//! the same keys. This also means that the counts for a part fit in the cache, however many keys there are.

use super::{building::{Building, List, prefix_sums}, pyramid::SLACK};
use crate::Result;
use compiler::Best;
use std::sync::Mutex;

pub struct Places<'m> {
    /// The place of each row. `None` if they stay where they are.
    pub of_rows: Option<List<'m, u32>>,
    /// Where the rows of each key start, given its number, and the end of the last ones. After that, two more numbers follow, as if there
    /// were two more keys: one for all rows whose key is null, and one for the row after all others, which stands for no match. `None` if
    /// all keys are different. Then they have the numbers of their rows.
    pub starts: Option<List<'m, u32>>,
    /// The most rows with the same key.
    pub most_matches: usize,
    /// For each place, what the rows with the same key are sorted by, if they are. After them come a few more numbers, see [`SLACK`].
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
/// A single thread can sort this many rows with the same key. With more, all threads do that together, unless they have enough other keys.
const MOST_FOR_ONE_THREAD: usize = 1 << 16;
/// How many rows of a sample there are for each part that is sorted.
const SAMPLES: usize = 32;

/// With up to this many numbers in total, every chunk counts the rows for each key on its own.
const FEW_COUNTS: usize = 1 << 20;

impl<'m> Places<'m> {
    /// Takes the number of the key for each row, and how many keys there are. Without these numbers, every row has a key of its own,
    /// with the number of the row.
    pub fn new(building: &Building<'_, 'm>, numbers: Option<List<'m, u32>>, keys: usize) -> Result<Self> {
        let rows = building.rows;
        let numbers = match numbers {
            _ if building.only_keys => return Ok(Places { of_rows: None, starts: None, most_matches: 1, order: None, has_ties: false }),
            Some(numbers) if keys < rows => numbers,
            of_rows if building.best.is_some() => {
                let starts = building.list::<u32>(keys + 3)?;
                building.each_range(keys, |_, keys| unsafe { starts.part(keys.clone()) }.iter_mut().zip(keys).for_each(|(start, key)| *start = key as u32))?;
                end_starts(&starts, building, keys);
                let order = order_at(building, of_rows.as_ref())?;
                return Ok(Places { of_rows, starts: Some(starts), most_matches: 1, order: Some(order), has_ties: false });
            }
            of_rows => return Ok(Places { of_rows, starts: None, most_matches: 1, order: None, has_ties: false }),
        };
        let has_order = building.chunks.first().is_some_and(|(_, chunk)| !chunk.order.is_empty());
        let (places, starts, most) = if keys * building.chunks.len() <= FEW_COUNTS.min(rows) { Places::by_counts(building, &numbers, keys)? } else { Places::by_parts(building, &numbers, keys)? };
        if has_order {
            let is_worth_it = building.best.is_some() || building.always_sorts || rows >= ENOUGH_TO_SORT * keys || {
                // A few keys can have most of the rows.
                let pairs = building.each_range(keys, |_, keys| keys.map(|key| unsafe { starts.get(key + 1) - starts.get(key) } as u64).map(|rows| rows * rows).sum::<u64>())?;
                pairs.into_iter().sum::<u64>() > (ENOUGH_TO_SORT * rows) as u64
            };
            if is_worth_it {
                return Places::sorted(building, numbers, places, starts, most);
            }
        }
        Ok(Places { of_rows: Some(places), starts: Some(starts), most_matches: most, order: None, has_ties: false })
    }

    /// The place of each row, where each key starts, and the most rows with the same one. Rows with the same key stay in their order. With few keys, it's enough to know how
    /// many rows each chunk has for each of them.
    #[allow(clippy::type_complexity)]
    fn by_counts(building: &Building<'_, 'm>, numbers: &List<'m, u32>, keys: usize) -> Result<(List<'m, u32>, List<'m, u32>, usize)> {
        let (places, starts) = (building.list::<u32>(building.rows)?, building.list::<u32>(keys + 3)?);
        end_starts(&starts, building, keys);
        let counts = building.each_chunk(|first, chunk| {
            let mut counts = vec![0u32; keys];
            unsafe { numbers.read(first..first + chunk.rows) }.iter().for_each(|number| counts[*number as usize] += 1);
            Mutex::new(counts)
        })?;
        let mut counts: Vec<Vec<u32>> = counts.into_iter().map(|counts| counts.into_inner().unwrap()).collect();
        let (mut next, mut most) = (0, 0);
        for key in 0..keys {
            let start = next;
            unsafe { starts.set(key, start) };
            // From here on, it's where the next row of a chunk goes.
            for counts in &mut counts {
                next += std::mem::replace(&mut counts[key], next);
            }
            most = most.max(next - start);
        }
        let counts: Vec<Mutex<Vec<u32>>> = counts.into_iter().map(Mutex::new).collect();
        building.each(building.rows, counts.len(), |number| {
            let ((first, chunk), mut next) = (building.chunks[number], counts[number].lock().unwrap());
            let rows = first..first + chunk.rows;
            let (numbers, places) = unsafe { (numbers.read(rows.clone()), places.part(rows)) };
            for (number, place) in numbers.iter().zip(places) {
                let next = &mut next[*number as usize];
                *place = *next;
                *next += 1;
            }
        })?;
        Ok((places, starts, most as usize))
    }

    /// The same for any number of keys.
    #[allow(clippy::type_complexity)]
    fn by_parts(building: &Building<'_, 'm>, numbers: &List<'m, u32>, keys: usize) -> Result<(List<'m, u32>, List<'m, u32>, usize)> {
        let rows = building.rows;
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
        end_starts(&starts, building, keys);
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
        Ok((places, starts, most.into_iter().max().unwrap_or(1)))
    }

    /// Sorts the rows with each key. As these are still in the order of the table, there's often nothing left to do, because files are written in the order of time.
    fn sorted(building: &Building<'_, 'm>, numbers: List<'m, u32>, places: List<'m, u32>, starts: List<'m, u32>, most_matches: usize) -> Result<Self> {
        let (rows, keys) = (building.rows, starts.len() - 3);
        let order = order_at(building, Some(&places))?;
        let end_of = |key: usize| unsafe { starts.get(key + 1) } as usize;
        // For each part of the places, the keys that aren't sorted, and those that are, but with ties. A key can be in several parts.
        let found = building.each_range(rows, |_, part| {
            let (mut unsorted, mut tied) = (vec![], vec![]);
            let mut key = unsafe { starts.read(0..keys) }.partition_point(|start| *start as usize <= part.start) - 1;
            let mut at = part.start;
            while at < part.end {
                let end = end_of(key).min(part.end);
                // Together with the last one before this part.
                let start = if at > unsafe { starts.get(key) } as usize { at - 1 } else { at };
                let values = unsafe { order.read(start..end) };
                let (mut is_unsorted, mut is_tied) = (false, false);
                for (value, next) in values.iter().zip(&values[1..]) {
                    is_unsorted |= value > next;
                    is_tied |= value == next;
                }
                if is_unsorted {
                    unsorted.push(key);
                } else if is_tied {
                    tied.push(key);
                }
                (at, key) = (end, key + 1);
            }
            (unsorted, tied)
        })?;
        let (unsorted, tied): (Vec<Vec<usize>>, Vec<Vec<usize>>) = found.into_iter().unzip();
        let [mut unsorted, mut tied] = [unsorted, tied].map(|keys| keys.concat());
        unsorted.dedup();
        tied.dedup();
        tied.retain(|key| unsorted.binary_search(key).is_err());
        let rows_of = |key: usize| unsafe { starts.get(key) } as usize..end_of(key);
        let most = unsorted.iter().map(|key| rows_of(*key).len()).max().unwrap_or(0);
        if most > MOST_FOR_ONE_THREAD && most > rows / building.threads {
            drop((order, places, starts));
            return Places::sorted_by_sample(building, numbers, keys);
        }
        drop(numbers);
        // If only the last row of a range is needed, the first one of several that are the same has to be that one.
        let is_reversed = building.best == Some(Best::Last);
        let mut has_ties = !tied.is_empty();
        if unsorted.is_empty() && (tied.is_empty() || !is_reversed) {
            return Ok(Places { of_rows: Some(places), starts: Some(starts), most_matches, order: Some(order), has_ties });
        }
        let to_sort: Vec<(usize, bool)> = unsorted.iter().map(|key| (*key, true)).chain(tied.iter().filter(|_| is_reversed).map(|key| (*key, false))).collect();
        // Where each place moves to.
        let moved = building.list::<u32>(rows)?;
        building.each_range(rows, |_, range| unsafe { moved.part(range.clone()) }.iter_mut().zip(range).for_each(|(to, from)| *to = from as u32))?;
        // Several small keys are a single task.
        let mut tasks: Vec<Vec<(usize, bool)>> = vec![];
        let mut size = usize::MAX;
        for (key, is_unsorted) in to_sort {
            if size >= PART / 4 {
                tasks.push(vec![]);
                size = 0;
            }
            tasks.last_mut().expect("it was just added").push((key, is_unsorted));
            size += rows_of(key).len();
        }
        let ties = building.each(rows, tasks.len(), |task| {
            let (mut entries, mut has_ties): (Vec<(i64, u32)>, bool) = (vec![], false);
            for (key, is_unsorted) in &tasks[task] {
                let range = rows_of(*key);
                let (order, moved) = unsafe { (order.part(range.clone()), moved.part(range.clone())) };
                let mut reverse_runs = |values: &[i64], move_to: &mut dyn FnMut(usize, usize)| {
                    let mut start = 0;
                    for run in values.chunk_by(|a, b| a == b) {
                        (0..run.len()).for_each(|i| move_to(start + i, start + if is_reversed { run.len() - 1 - i } else { i }));
                        has_ties |= run.len() > 1;
                        start += run.len();
                    }
                };
                if !is_unsorted {
                    reverse_runs(order, &mut |from, to| moved[from] = (range.start + to) as u32);
                    continue;
                }
                entries.clear();
                entries.extend(order.iter().copied().zip(0..));
                entries.sort_unstable();
                order.iter_mut().zip(&entries).for_each(|(to, (value, _))| *to = *value);
                reverse_runs(order, &mut |from, to| moved[entries[from].1 as usize] = (range.start + to) as u32);
            }
            has_ties
        })?;
        has_ties |= ties.contains(&true);
        building.each_range(rows, |_, range| unsafe { places.part(range) }.iter_mut().for_each(|place| *place = unsafe { moved.get(*place as usize) }))?;
        Ok(Places { of_rows: Some(places), starts: Some(starts), most_matches, order: Some(order), has_ties })
    }

    /// The same if a single thread would have to sort most of the rows, because they have the same key. A sample of all rows says how to split them into parts of about the
    /// same size, and each thread then sorts some of these. So it doesn't matter how many keys there are.
    fn sorted_by_sample(building: &Building<'_, 'm>, numbers: List<'m, u32>, keys: usize) -> Result<Self> {
        let rows = building.rows;
        // The number of the key, what it's sorted by, and the number of the row, or its opposite if rows that are the same have to be in reverse.
        type Entry = (u32, i64, u32);
        let is_reversed = building.best == Some(Best::Last);
        let row_or_opposite = move |row: u32| if is_reversed { !row } else { row };
        let entry = |chunk: &super::store::Chunk, first: usize, row: usize| -> Entry { (unsafe { numbers.get(first + row) }, chunk.order[row], row_or_opposite((first + row) as u32)) };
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
        let (places, starts, order) = (building.list::<u32>(rows)?, building.list::<u32>(keys + 3)?, order_list(building)?);
        let ends = building.each(rows, parts, |part| {
            let mut entries: Vec<Entry> = Vec::with_capacity(sizes[part]);
            of_part(part).for_each(|rows| entries.extend_from_slice(unsafe { moved.read(rows) }));
            entries.sort_unstable();
            let mut before = None;
            for (place, (key, value, row)) in (first_of_part[part]..).zip(&entries) {
                unsafe {
                    places.set(row_or_opposite(*row) as usize, place as u32);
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
        end_starts(&starts, building, keys);
        let most = building.each_range(keys, |_, keys| keys.map(|key| unsafe { starts.get(key + 1) - starts.get(key) }).max().unwrap_or(0))?;
        Ok(Places { of_rows: Some(places), starts: Some(starts), most_matches: most.into_iter().max().unwrap_or(1) as usize, order: Some(order), has_ties })
    }
}

/// Adds the ends to where the rows of each key start, see [`Places::starts`].
fn end_starts(starts: &List<u32>, building: &Building, keys: usize) {
    let (rows, all) = (building.rows, building.rows + building.without_key);
    [rows, all, all + 1].into_iter().enumerate().for_each(|(i, start)| unsafe { starts.set(keys + i, start as u32) });
}

fn order_list<'m>(building: &Building<'_, 'm>) -> Result<List<'m, i64>> {
    let order = building.list::<i64>(building.rows + SLACK)?;
    unsafe { order.part(building.rows..building.rows + SLACK) }.fill(0);
    Ok(order)
}

/// What the rows are sorted by, by their places.
fn order_at<'m>(building: &Building<'_, 'm>, places: Option<&List<'m, u32>>) -> Result<List<'m, i64>> {
    let order = order_list(building)?;
    building.each_chunk(|first, chunk| {
        let rows = first..first + chunk.rows;
        match places {
            Some(places) => unsafe { places.read(rows) }.iter().zip(&chunk.order).for_each(|(place, value)| unsafe { order.set(*place as usize, *value) }),
            None => unsafe { order.part(rows) }.copy_from_slice(&chunk.order),
        }
    })?;
    Ok(order)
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
            let places = Places::sorted_by_sample(&building, building.defaults(ROWS).unwrap(), 1).unwrap();
            assert_eq!((places.has_ties, places.most_matches), (second > 0, ROWS), "{second}");
        }
    }
}
