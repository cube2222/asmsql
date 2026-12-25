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
}

/// About how many rows a part has, if all keys have about as many.
const PART: usize = 1 << 16;
/// With more, there would be too many places to write to at the same time.
const MOST_PARTS: usize = 256;

impl<'m> Places<'m> {
    /// Takes the number of the key for each row, and how many keys there are. Without these numbers, every row has a key of its own,
    /// with the number of the row.
    pub fn new(building: &Building<'_, 'm>, numbers: Option<List<'m, u32>>, keys: usize) -> Result<Self> {
        let rows = building.rows;
        let numbers = match numbers {
            _ if building.only_keys => return Ok(Places { of_rows: None, starts: None, most_matches: 1 }),
            Some(numbers) if keys < rows => numbers,
            of_rows => return Ok(Places { of_rows, starts: None, most_matches: 1 }),
        };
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
        drop(numbers);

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
        Ok(Places { of_rows: Some(places), starts: Some(starts), most_matches: most.into_iter().max().unwrap_or(1) })
    }
}
