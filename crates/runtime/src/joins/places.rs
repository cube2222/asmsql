//! Finds out where the rows of a stored table go, so that those with the same key are next to each other.
//!
//! Rows are first split into parts by the number of their key, and then each part is finished by one thread. No other part has rows with
//! the same keys. This also means that the counts for a part fit in the cache, however many keys there are.

use super::{building::{Building, List, prefix_sums}, pyramid::SLACK, store::Chunk};
use crate::Result;
use compiler::Best;
use std::{ops::Range, sync::Mutex};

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
            of_rows if building.is_sorted => {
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
            let is_worth_it = building.is_sorted || building.always_sorts || rows >= ENOUGH_TO_SORT * keys || {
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
        let order = order_at(building, Some(&places))?;
        let mut to_sort = KeysToSort::new(building, &starts, &order)?;
        let mut sorted = Places { of_rows: Some(places), starts: Some(starts), most_matches, order: Some(order), has_ties: !to_sort.tied.is_empty() };
        // If only the last row of a range is needed, the best one of several that are the same has to be that one.
        let is_reversed = building.best == Some(Best::Last);
        // How many numbers say which one is better. Otherwise, it's the first one in the table.
        let equal = building.chunks.iter().map(|(_, chunk)| chunk.of_equal.len()).sum::<usize>() / building.rows;
        let most = to_sort.unsorted.iter().map(|key| sorted.rows_of(*key).len()).max().unwrap_or(0);
        let most_for_thread = building.most_for_thread;
        if most > most_for_thread && (most_for_thread == 0 || most > building.rows / building.threads) {
            drop(sorted);
            let keys = to_sort.keys;
            sorted = Places::sorted_by_sample(building, numbers, keys, is_reversed && equal == 0)?;
            if equal == 0 || !sorted.has_ties {
                return Ok(sorted);
            }
            to_sort = KeysToSort { unsorted: vec![], tied: (0..keys).collect(), keys };
        }
        if !is_reversed && equal == 0 {
            to_sort.tied.clear();
        }
        if !to_sort.unsorted.is_empty() || !to_sort.tied.is_empty() {
            sorted.sort_keys(building, to_sort, is_reversed, equal)?;
        }
        Ok(sorted)
    }

    /// The places of all rows with a key.
    fn rows_of(&self, key: usize) -> Range<usize> {
        let starts = self.starts.as_ref().expect("they aren't all different");
        unsafe { starts.get(key) as usize..starts.get(key + 1) as usize }
    }

    /// Sorts the rows with some of the keys, each of them on a single thread. Rows with the same number are sorted by `equal` other ones, and then by their place in the table. If
    /// `is_reversed` is set, the first of them comes last.
    fn sort_keys(&mut self, building: &Building<'_, 'm>, KeysToSort { unsorted, tied, .. }: KeysToSort, is_reversed: bool, equal: usize) -> Result<()> {
        let (rows, places, order) = (building.rows, self.of_rows.as_ref().expect("they have places"), self.order.as_ref().expect("it's sorted"));
        let of_equal = (equal > 0).then(|| numbers_of_equal(building, equal, places)).transpose()?;
        // Where each place moves to.
        let moved = building.list::<u32>(rows)?;
        building.each_range(rows, |_, range| unsafe { moved.part(range.clone()) }.iter_mut().zip(range).for_each(|(to, from)| *to = from as u32))?;
        // Several small keys are a single task.
        let mut tasks: Vec<Vec<(usize, bool)>> = vec![];
        let mut size = usize::MAX;
        for (key, is_unsorted) in unsorted.into_iter().map(|key| (key, true)).chain(tied.into_iter().map(|key| (key, false))) {
            if size >= PART / 4 {
                tasks.push(vec![]);
                size = 0;
            }
            tasks.last_mut().expect("it was just added").push((key, is_unsorted));
            size += self.rows_of(key).len();
        }
        let has_ties = building.each(rows, tasks.len(), |task| {
            let (mut entries, mut same, mut has_ties): (Vec<(i64, u32)>, Vec<u32>, bool) = (vec![], vec![], false);
            for (key, is_unsorted) in &tasks[task] {
                let range = self.rows_of(*key);
                let (order, moved) = unsafe { (order.part(range.clone()), moved.part(range.clone())) };
                entries.clear();
                entries.extend(order.iter().copied().zip(0..));
                if *is_unsorted {
                    entries.sort_unstable();
                    order.iter_mut().zip(&entries).for_each(|(to, (value, _))| *to = *value);
                }
                let mut next = range.start as u32;
                for run in entries.chunk_by(|a, b| a.0 == b.0) {
                    if let [(_, row)] = run {
                        moved[*row as usize] = next;
                        next += 1;
                        continue;
                    }
                    has_ties = true;
                    // These are in the order of the table.
                    same.clear();
                    same.extend(run.iter().map(|(_, row)| *row));
                    if let Some(of_equal) = &of_equal {
                        let numbers = |row: u32| {
                            let first = (range.start + row as usize) * equal;
                            unsafe { of_equal.read(first..first + equal) }
                        };
                        same.sort_by(|a, b| numbers(*a).cmp(numbers(*b)));
                    }
                    if is_reversed {
                        same.reverse();
                    }
                    for row in &same {
                        moved[*row as usize] = next;
                        next += 1;
                    }
                }
            }
            has_ties
        })?;
        building.each_range(rows, |_, range| unsafe { places.part(range) }.iter_mut().for_each(|place| *place = unsafe { moved.get(*place as usize) }))?;
        self.has_ties |= has_ties.contains(&true);
        Ok(())
    }

    /// The same if a single thread would have to sort most of the rows, because they have the same key. A sample of all rows says how to split them into parts of about the
    /// same size, and each thread then sorts some of these. So it doesn't matter how many keys there are.
    fn sorted_by_sample(building: &Building<'_, 'm>, numbers: List<'m, u32>, keys: usize, is_reversed: bool) -> Result<Self> {
        let rows = building.rows;
        // The number of the key, what it's sorted by, and the number of the row, or its opposite if rows that are the same have to be in reverse.
        type Entry = (u32, i64, u32);
        let row_or_opposite = move |row: u32| if is_reversed { !row } else { row };
        let entry = |chunk: &Chunk, first: usize, row: usize| -> Entry { (unsafe { numbers.get(first + row) }, chunk.order[row], row_or_opposite((first + row) as u32)) };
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
        let (places, starts, order) = (building.list::<u32>(rows)?, building.list::<u32>(keys + 3)?, number_list(building)?);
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

/// The keys whose rows aren't sorted, and the others where some rows are the same.
struct KeysToSort {
    unsorted: Vec<usize>,
    tied: Vec<usize>,
    /// How many keys there are in total.
    keys: usize,
}

impl KeysToSort {
    /// `order` has what the rows are sorted by, by their places.
    fn new(building: &Building, starts: &List<u32>, order: &List<i64>) -> Result<Self> {
        let keys = starts.len() - 3;
        // A key can be in several parts.
        let found = building.each_range(building.rows, |_, part| {
            let (mut unsorted, mut tied) = (vec![], vec![]);
            let starts = unsafe { starts.read(0..keys + 1) };
            let mut key = starts[..keys].partition_point(|start| *start as usize <= part.start) - 1;
            let mut at = part.start;
            while at < part.end {
                let end = (starts[key + 1] as usize).min(part.end);
                // Together with the last one before this part.
                let first = if at > starts[key] as usize { at - 1 } else { at };
                let values = unsafe { order.read(first..end) };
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
            [unsorted, tied]
        })?;
        let [unsorted, mut tied] = [0, 1].map(|kind| {
            let mut keys: Vec<usize> = found.iter().flat_map(|found| found[kind].iter().copied()).collect();
            keys.dedup();
            keys
        });
        tied.retain(|key| unsorted.binary_search(key).is_err());
        Ok(KeysToSort { unsorted, tied, keys })
    }
}

/// Adds the ends to where the rows of each key start, see [`Places::starts`].
fn end_starts(starts: &List<u32>, building: &Building, keys: usize) {
    let (rows, all) = (building.rows, building.rows + building.without_key);
    [rows, all, all + 1].into_iter().enumerate().for_each(|(i, start)| unsafe { starts.set(keys + i, start as u32) });
}

/// For a number of each row, with a few more at the end, see [`SLACK`].
fn number_list<'m>(building: &Building<'_, 'm>) -> Result<List<'m, i64>> {
    let order = building.list::<i64>(building.rows + SLACK)?;
    unsafe { order.part(building.rows..building.rows + SLACK) }.fill(0);
    Ok(order)
}

/// The numbers that say in which order rows are that are sorted by the same number, by their places. Each row has `equal` of them.
fn numbers_of_equal<'m>(building: &Building<'_, 'm>, equal: usize, places: &List<'m, u32>) -> Result<List<'m, i64>> {
    let numbers = building.list::<i64>(building.rows * equal)?;
    building.each_chunk(|first, chunk| {
        for (place, own) in unsafe { places.read(first..first + chunk.rows) }.iter().zip(chunk.of_equal.chunks_exact(equal)) {
            unsafe { numbers.part(*place as usize * equal..(*place as usize + 1) * equal) }.copy_from_slice(own);
        }
    })?;
    Ok(numbers)
}

/// What the rows are sorted by, by their places.
fn order_at<'m>(building: &Building<'_, 'm>, places: Option<&List<'m, u32>>) -> Result<List<'m, i64>> {
    numbers_at(building, places, |chunk| &chunk.order, |number| number)
}

/// A number of each row by its place, after changing it.
pub fn numbers_at<'m>(building: &Building<'_, 'm>, places: Option<&List<'m, u32>>, of: impl for<'c> Fn(&'c Chunk) -> &'c [i64] + Sync, change: impl Fn(i64) -> i64 + Sync) -> Result<List<'m, i64>> {
    let numbers = number_list(building)?;
    building.each_chunk(|first, chunk| {
        let rows = first..first + chunk.rows;
        match places {
            Some(places) => unsafe { places.read(rows) }.iter().zip(of(chunk)).for_each(|(place, number)| unsafe { numbers.set(*place as usize, change(*number)) }),
            None => unsafe { numbers.part(rows) }.iter_mut().zip(of(chunk)).for_each(|(to, number)| *to = change(*number)),
        }
    })?;
    Ok(numbers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cancel, limit::QueryMemory};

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
            let places = Places::sorted_by_sample(&building, building.defaults(ROWS).unwrap(), 1, false).unwrap();
            assert_eq!((places.has_ties, places.most_matches), (second > 0, ROWS), "{second}");
        }
    }
}
