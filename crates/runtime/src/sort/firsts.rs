//! Leaves out rows that can't be among the first ones of their group, while more of them are still coming.

use super::{SortOptions, Sorting, middles::{Groups, Rows}, with_tasks};
use crate::{
    Result,
    rows::{Chunk, Results},
    schedule::Cancel,
};
use compiler::{FirstOfGroups, Order};

/// Only the first rows of each group, in any order. If there are so many rows that they are sorted in several parts, a group can still have
/// more of them, because it can be in several parts as well.
pub fn firsts<'a>(shared: &Results<'a>, order: &Order, of: FirstOfGroups, chunks: Vec<Chunk<'a>>) -> Result<Chunk<'a>> {
    let (options, words) = (&SortOptions::default(), order.words);
    let groups = &Groups { order, bits: of.bits, texts: of.texts };
    let mut kept: Vec<i64> = vec![];
    with_tasks(shared, order, options, chunks, 1, &Cancel::new(), |tasks| {
        let mut sorting = Sorting::new(order, options, shared.memory);
        tasks.into_iter().try_for_each(|task| {
            sorting.run(task, &(0..usize::MAX), &mut |_, sorted| {
                let rows = Rows::new(&sorted, words);
                let mut start = 0;
                while start < rows.len() {
                    let end = rows.end_of_group(start, groups);
                    (start..end.min(start.saturating_add(of.rows))).for_each(|row| kept.extend_from_slice(rows.row(row)));
                    start = end;
                }
                Ok(())
            })
        })
    })?;
    let mut chunk = Chunk::new(kept.len(), shared.memory)?;
    chunk.numbers.extend_from_slice(&kept);
    Ok(chunk)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{limit::QueryMemory, schedule::Stop};
    use compiler::{Output, Pipeline};
    use std::collections::HashMap;

    /// Rows with some words, whose first bits are the group, and the ones after that the rest of the key. Everything else is just there.
    #[test]
    fn the_first_rows_of_each_group_stay() {
        let mut state = 1u64;
        let mut random = |below: u64| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) % below
        };
        for (words, bits, key_bits) in [(1, 8, 40), (1, 0, 20), (2, 64, 100), (2, 70, 128), (3, 5, 64), (5, 66, 130)] {
            for (rows, groups, most) in [(0, 1, 1), (1, 1, 5), (3000, 4, 2), (3000, 200, 1), (100_000, 30, 7), (100_000, 3, 40_000)] {
                let of = FirstOfGroups { bits, texts: 0, rows: most };
                let order = Order { words, key_bits, texts: vec![], strings: vec![], errors: vec![], keeps_best: false, first_of_each: Some(of), best_of_each: None, first: None, windows: None, output: Pipeline::default() };
                let query = Output { can_fail: false, order: None, offset: 0, limit: None, columns: vec![], width: 1 };
                let (memory, cancel) = (QueryMemory::new(1 << 30), Cancel::new());
                let stop = Stop::new(&cancel);
                let shared = Results::new(&query, &memory, &stop, None);
                // Numbers of up to 128 bits, with the first word on top. One group has most rows.
                let mut row = |_| -> Vec<i64> {
                    let group = if random(3) > 0 { 0 } else { random(groups).min((1u64 << bits.min(20)) - 1) } as u128;
                    let first = if bits == 0 { 0 } else { group << (128 - bits) };
                    let rest = ((random(1 << 30) as u128) << 98) >> bits;
                    let number = first | rest;
                    let mut row = vec![(number >> 64) as i64, number as i64];
                    row.resize_with(words.max(2), || random(1 << 30) as i64);
                    row.truncate(words);
                    row
                };
                let all: Vec<Vec<i64>> = (0..rows).map(&mut row).collect();
                let chunks: Vec<Chunk> = all.chunks(7000).map(|rows| {
                    let mut chunk = Chunk::new(rows.len() * words, &memory).unwrap();
                    chunk.numbers.extend(rows.iter().flatten());
                    chunk
                }).collect();
                let kept = firsts(&shared, &order, of, chunks).unwrap();

                let key = |row: &[i64], bits: usize| super::super::key(row, bits);
                let by_group = |rows: &mut dyn Iterator<Item = &[i64]>| {
                    let mut found: HashMap<Vec<u64>, Vec<Vec<u64>>> = HashMap::new();
                    rows.for_each(|row| found.entry(key(row, bits)).or_default().push(key(row, key_bits)));
                    found.values_mut().for_each(|keys| keys.sort());
                    found
                };
                let (before, after) = (by_group(&mut all.iter().map(|row| &row[..])), by_group(&mut kept.numbers.chunks_exact(words)));
                assert_eq!(before.len(), after.len());
                for (group, keys) in &before {
                    let wanted = most.min(keys.len());
                    assert_eq!(after[group][..wanted], keys[..wanted], "{words} words, {bits} of {key_bits} bits, {rows} rows");
                }
                if rows == 3000 {
                    assert!(before.iter().all(|(group, keys)| after[group].len() == most.min(keys.len())), "a single part has no others");
                }
            }
        }
    }
}
