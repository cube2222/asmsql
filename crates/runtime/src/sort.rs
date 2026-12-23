//! Sorts rows. Each one is a large number of one or more words, whose first bits are the key. See
//! [`Order`].

use crate::{
    Result,
    rows::{Chunk, Results},
    schedule::Cancel,
    sink::{BATCH, GroupKernel, NO_STATE, check},
};
use compiler::{GroupState, Input, Order};

/// The first bits of a row, with zeros after them.
pub fn key(row: &[i64], bits: usize) -> Vec<u64> {
    let mut key: Vec<u64> = row[..bits.div_ceil(64)].iter().map(|word| *word as u64).collect();
    if !bits.is_multiple_of(64) {
        *key.last_mut().unwrap() &= !(u64::MAX >> (bits % 64));
    }
    key
}

/// Subtracts 1 from a number, unless it's 0. Returns whether it was larger.
pub fn decrement(number: &mut [u64]) -> bool {
    let Some(last) = number.iter().rposition(|word| *word > 0) else { return false };
    number[last] -= 1;
    number[last + 1..].fill(u64::MAX);
    true
}

/// Only keeps the best rows. The worst of them comes last.
pub fn select(numbers: &mut Vec<i64>, order: &Order, rows: usize) {
    let mut sorted: Vec<&[i64]> = numbers.chunks_exact(order.words).collect();
    sorted.sort_unstable_by_key(|row| key(row, order.key_bits));
    let best = sorted[..rows].concat();
    numbers.clear();
    numbers.extend(best);
}

pub fn sort(shared: &Results, order: &Order, chunks: Vec<Chunk>, _threads: usize, _cancel: &Cancel) -> Result<Vec<Vec<i64>>> {
    let mut rows: Vec<&[i64]> = chunks.iter().flat_map(|chunk| chunk.numbers.chunks_exact(order.words)).collect();
    rows.sort_unstable_by_key(|row| key(row, order.key_bits));
    let end = shared.query.limit.map_or(rows.len(), |limit| rows.len().min(limit.saturating_add(shared.query.offset)));
    let rows = &rows[shared.query.offset.min(end)..end];
    let kernel = GroupKernel::new(&order.output);
    let mut parts = vec![];
    for rows in rows.chunks(BATCH) {
        let mut part = Vec::with_capacity(rows.len() * shared.query.width);
        let mut state = GroupState { output: part.as_mut_ptr(), ..NO_STATE };
        let status = if order.output.loops[0].input == Input::RowPointers {
            let pointers: Vec<*const i64> = rows.iter().map(|row| row.as_ptr()).collect();
            unsafe { kernel.run(pointers.as_ptr().cast(), rows.len(), &mut state) }
        } else {
            let numbers = rows.concat();
            unsafe { kernel.run(numbers.as_ptr().cast(), rows.len(), &mut state) }
        };
        check(status)?;
        unsafe { part.set_len(rows.len() * shared.query.width) };
        parts.push(part);
    }
    Ok(parts)
}
