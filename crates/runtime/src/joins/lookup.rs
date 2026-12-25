//! Looks up the rows of a batch in a stored table.

use super::{LOOKED_UP, index::Found, table::StoredTable};
use crate::{
    Result,
    sink::{BATCH, BatchKernel, NO_STATE},
};
use compiler::{ColumnBatch, GroupState, KeyRows, ROWS_PER_STEP};
use std::sync::atomic::Ordering::Relaxed;

/// Generated code that makes the numbers for the keys of a batch.
pub struct KeyKernel<'a> {
    pub rows: &'a KeyRows,
    kernel: BatchKernel<'a>,
}

impl<'a> KeyKernel<'a> {
    pub fn new(rows: &'a KeyRows) -> Self {
        KeyKernel { rows, kernel: BatchKernel::new(&rows.pipeline) }
    }

    /// The columns that it needs.
    pub fn reads(&self) -> &[usize] {
        &self.kernel.reads
    }

    /// Replaces `keys` by those of `count` rows. If a key can be null, only some of the rows may have one, and their numbers are in
    /// `numbers`. Strings still have the addresses that they have in the batch.
    ///
    /// # Safety
    /// See [`Sink::batch`](crate::sink::Sink::batch).
    pub unsafe fn run(&self, columns: &mut [ColumnBatch], count: usize, numbers: &mut [u32], keys: &mut Vec<i64>) -> Result<()> {
        assert!(count <= BATCH && numbers.len() >= BATCH + ROWS_PER_STEP);
        keys.clear();
        // Some kernels overwrite what comes after the keys.
        keys.reserve(count * self.rows.width + ROWS_PER_STEP);
        let start = keys.as_mut_ptr();
        let mut state = GroupState { rows: numbers.as_mut_ptr(), buffered: count as u64, output: start, ..NO_STATE };
        unsafe {
            self.kernel.run(columns, count, false, &raw mut state)?;
            keys.set_len(state.output.offset_from(start) as usize);
        }
        Ok(())
    }
}

pub struct Lookup<'a> {
    key: KeyKernel<'a>,
    table: &'a StoredTable<'a>,
}

/// What a thread needs for a lookup.
#[derive(Default)]
pub struct LookupBuffers {
    keys: Vec<i64>,
    found: Found,
    /// For each row of the batch that has a match, the number of its key in the stored table. Others have any number.
    pub matches: Vec<u32>,
}

impl<'a> Lookup<'a> {
    pub fn new(key: &'a KeyRows, table: &'a StoredTable<'a>) -> Self {
        Lookup { key: KeyKernel::new(key), table }
    }

    pub fn reads(&self) -> &[usize] {
        self.key.reads()
    }

    /// Roughly how many nanoseconds it takes for a row, before anything is measured.
    pub fn guess(&self) -> f64 {
        self.table.index.guess()
    }

    /// Finds out which of the rows that are left have a match. `columns` only has these, and `left` has their numbers in the batch,
    /// unless it's all of them. Writes the positions of the ones with a match among them to `numbers`, and returns how many there
    /// are. `needs_matches` says whether something needs to know which keys match.
    ///
    /// # Safety
    /// See [`KeyKernel::run`].
    pub unsafe fn run(&self, columns: &mut [ColumnBatch], count: usize, left: Option<&[u32]>, numbers: &mut [u32], needs_matches: bool, buffers: &mut LookupBuffers) -> Result<usize> {
        LOOKED_UP.fetch_add(count, Relaxed);
        let LookupBuffers { keys, found, matches } = buffers;
        unsafe { self.key.run(columns, count, numbers, keys)? };
        let kept = unsafe { self.table.index.find(keys, keys.len() / self.key.rows.width, found) };
        matches.resize(BATCH + ROWS_PER_STEP, 0);
        if !self.key.rows.can_be_null && left.is_none() {
            // Keys have the numbers of their rows.
            numbers[..kept].copy_from_slice(&found.keys[..kept]);
            if needs_matches {
                std::mem::swap(matches, &mut found.matches);
            }
            return Ok(kept);
        }
        for (i, key) in found.keys[..kept].iter().enumerate() {
            // That's never before the place that is overwritten.
            let position = if self.key.rows.can_be_null { numbers[*key as usize] } else { *key };
            numbers[i] = position;
            if needs_matches {
                matches[left.map_or(position, |left| left[position as usize]) as usize] = found.matches[*key as usize];
            }
        }
        Ok(kept)
    }
}
