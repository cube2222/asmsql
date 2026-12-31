//! Looks up the rows of a batch in a stored table.

use super::{JoinOptions, LOOKED_UP, LOOKED_UP_BY_CODE, best::{BestFinder, BestMatches}, by_code::{ByCode, Entries}, check::{Check, Checker}, deferred::match_in_round, index::Found, table::StoredTable};
use crate::{
    Result,
    limit::QueryMemory,
    sink::{BATCH, BatchKernel, NO_STATE},
};
use compiler::{ColumnBatch, ColumnType, GroupState, Keeps, KeyRows, ROWS_PER_STEP};
use extension::NumberDictionary;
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
    keeps: Keeps,
    /// What a match has to pass, apart from having the same key.
    check: Option<Check<'a>>,
    best: Option<BestMatches<'a>>,
    /// The columns that it needs, and those that are for something else than the key.
    reads: Vec<usize>,
    others: Vec<usize>,
    by_code: ByCode,
    memory: &'a QueryMemory,
}

/// What a thread needs for a lookup.
pub struct LookupBuffers<'a> {
    /// If the key has a dictionary.
    pub entries: Entries<'a>,
    keys: Vec<i64>,
    found: Found,
    /// For each row of the batch, the number of its key in the stored table, or something else, see [`Keeps`]. If only rows with a match
    /// are kept, others have any number. If only the best match is needed, it's the number of its row.
    pub matches: Vec<u32>,
    checker: Option<Checker<'a>>,
    finder: Option<BestFinder<'a>>,
    /// The rows that were found, among those that are left, and the numbers of their keys.
    rows: Vec<u32>,
    of_keys: Vec<u32>,
    has_match: Vec<bool>,
    /// Rows whose match could be on disk, and the [number](match_in_round) that stands for that.
    waiting: Vec<(u32, u32)>,
}

impl<'a> LookupBuffers<'a> {
    pub fn new(lookup: &'a Lookup<'a>) -> Self {
        let finder = lookup.best.as_ref().map(BestFinder::new);
        let checker = lookup.check.as_ref().map(Checker::new);
        LookupBuffers { entries: Entries::new(lookup.by_code, lookup.memory), keys: vec![], found: Found::default(), matches: vec![], checker, finder, rows: vec![], of_keys: vec![], has_match: vec![], waiting: vec![] }
    }
}

impl<'a> Lookup<'a> {
    pub fn new(plan: &'a compiler::Lookup, table: &'a StoredTable<'a>, check: Option<Check<'a>>, options: &JoinOptions, memory: &'a QueryMemory) -> Self {
        let key = KeyKernel::new(&plan.key);
        let best = plan.best.map(|best| BestMatches::new(table, best, options, memory));
        let mut others: Vec<usize> = check.iter().flat_map(|check| check.reads()).collect();
        let mut reads: Vec<usize> = key.reads().iter().copied().chain(others.iter().copied()).collect();
        for reads in [&mut reads, &mut others] {
            reads.sort_unstable();
            reads.dedup();
        }
        // On disk, nobody knows whether there's a match. And rows without a value have no entry.
        let by_code = if table.elsewhere.is_some() || best.is_some() || !key.rows.needs_values { ByCode::Never } else { options.by_code };
        Lookup { key, table, keeps: plan.keeps, check, best, reads, others, by_code, memory }
    }

    /// The column that the key needs, if it's only one.
    pub fn only_column(&self) -> Option<usize> {
        if let [column] = self.key.reads() { Some(*column) } else { None }
    }

    pub fn only_needs_key(&self) -> bool {
        self.check.is_none()
    }

    /// The columns that are for something else than the key.
    pub fn other_reads(&self) -> &[usize] {
        &self.others
    }

    /// See [`Entries::look_up`].
    ///
    /// # Safety
    /// The same as there.
    pub unsafe fn look_up_entries(&self, dictionary: &NumberDictionary, only: (usize, ColumnType), columns: &mut [ColumnBatch], numbers: &mut [u32], buffers: &mut LookupBuffers) -> bool {
        let LookupBuffers { entries, keys, found, .. } = buffers;
        unsafe { entries.look_up(dictionary, only, &self.key, self.table, columns, numbers, keys, found) }
    }

    /// The same as [`Self::run`] for rows whose entries were looked up. `matches` has what's known about each of them.
    ///
    /// # Safety
    /// The other columns have to be there, as for [`KeyKernel::run`], and as many matches as rows, with something for up to 8 more.
    pub unsafe fn run_by_code(&self, matches: *const u32, columns: &mut [ColumnBatch], count: usize, left: Option<&[u32]>, numbers: &mut [u32], needs_matches: bool, buffers: &mut LookupBuffers) -> Result<usize> {
        LOOKED_UP.fetch_add(count, Relaxed);
        LOOKED_UP_BY_CODE.fetch_add(count, Relaxed);
        let kept = unsafe { buffers.found.keep_known(matches, count) };
        buffers.found.possible.clear();
        self.finish(columns, count, left, numbers, needs_matches, kept, false, buffers)
    }

    pub fn reads(&self) -> &[usize] {
        &self.reads
    }

    /// Whether some rows may be gone after it.
    pub fn is_filter(&self) -> bool {
        matches!(self.keeps, Keeps::Matched | Keeps::Unmatched)
    }

    /// Roughly how many nanoseconds it takes for a row, before anything is measured.
    pub fn guess(&self) -> f64 {
        self.table.index.guess() + if self.check.is_some() { 5.0 } else { 0.0 }
    }

    /// Finds out which of the rows that are left are kept. `columns` only has these, and `left` has their numbers in the batch,
    /// unless it's all of them. Writes the positions of the ones that are kept among them to `numbers`, and returns how many there
    /// are. `needs_matches` says whether something needs to know which keys match.
    ///
    /// # Safety
    /// See [`KeyKernel::run`].
    pub unsafe fn run(&self, columns: &mut [ColumnBatch], count: usize, left: Option<&[u32]>, numbers: &mut [u32], needs_matches: bool, buffers: &mut LookupBuffers) -> Result<usize> {
        LOOKED_UP.fetch_add(count, Relaxed);
        let LookupBuffers { keys, found, .. } = buffers;
        unsafe { self.key.run(columns, count, numbers, keys)? };
        let kept = unsafe { self.table.find(keys, keys.len() / self.key.rows.width, found) };
        self.finish(columns, count, left, numbers, needs_matches, kept, self.key.rows.can_be_null, buffers)
    }

    /// Goes on with the keys that were found. `are_numbered` says whether their rows are in `numbers`. Otherwise, there's a key for each row.
    fn finish(&self, columns: &[ColumnBatch], count: usize, left: Option<&[u32]>, numbers: &mut [u32], needs_matches: bool, kept: usize, are_numbered: bool, buffers: &mut LookupBuffers) -> Result<usize> {
        let LookupBuffers { found, matches, .. } = buffers;
        matches.resize(BATCH + ROWS_PER_STEP, 0);
        if self.keeps != Keeps::Matched || self.check.is_some() || self.best.is_some() || !found.possible.is_empty() {
            return self.keep(columns, count, left, numbers, kept, are_numbered, buffers);
        }
        if !are_numbered && left.is_none() {
            // Keys have the numbers of their rows.
            numbers[..kept].copy_from_slice(&found.keys[..kept]);
            if needs_matches {
                std::mem::swap(matches, &mut found.matches);
            }
            return Ok(kept);
        }
        for (i, key) in found.keys[..kept].iter().enumerate() {
            // That's never before the place that is overwritten.
            let position = if are_numbered { numbers[*key as usize] } else { *key };
            numbers[i] = position;
            if needs_matches {
                matches[left.map_or(position, |left| left[position as usize]) as usize] = found.matches[*key as usize];
            }
        }
        Ok(kept)
    }

    /// The same for anything but rows that only need the same key.
    fn keep(&self, columns: &[ColumnBatch], count: usize, left: Option<&[u32]>, numbers: &mut [u32], kept: usize, are_numbered: bool, buffers: &mut LookupBuffers) -> Result<usize> {
        let LookupBuffers { found, matches, checker, finder, rows, of_keys, has_match, waiting, .. } = buffers;
        let found_keys = &found.keys[..kept];
        rows.clear();
        rows.extend(found_keys.iter().map(|key| if are_numbered { numbers[*key as usize] } else { *key }));
        of_keys.clear();
        of_keys.extend(found_keys.iter().map(|key| found.matches[*key as usize]));
        // What they match is only known once it's loaded, and so is whether they stay. Until then, they do.
        waiting.clear();
        waiting.extend(found.possible.iter().map(|(key, round)| (if are_numbered { numbers[*key as usize] } else { *key }, match_in_round(*round))));
        if let Some(finder) = finder {
            finder.run(checker.as_mut(), &mut |position| Ok(columns[position]), rows, of_keys)?;
        } else if let Some(checker) = checker
            && !rows.is_empty()
        {
            let passed = checker.any(&mut |position| Ok(columns[position]), rows, of_keys)?;
            let mut next = 0;
            for (i, passed) in passed.iter().enumerate() {
                (rows[next], of_keys[next]) = (rows[i], of_keys[i]);
                next += *passed as usize;
            }
            rows.truncate(next);
            of_keys.truncate(next);
        }
        let in_batch = |row: u32| left.map_or(row, |left| left[row as usize]) as usize;
        let count = match self.keeps {
            Keeps::Matched => {
                let mut others = waiting.iter().map(|(row, _)| *row).peekable();
                let mut next = 0;
                for (row, key) in rows.iter().zip(of_keys) {
                    while let Some(other) = others.next_if(|other| other < row) {
                        numbers[next] = other;
                        next += 1;
                    }
                    numbers[next] = *row;
                    next += 1;
                    matches[in_batch(*row)] = *key;
                }
                for other in others {
                    numbers[next] = other;
                    next += 1;
                }
                next
            }
            Keeps::Unmatched => {
                has_match.clear();
                has_match.resize(count, false);
                rows.iter().for_each(|row| has_match[*row as usize] = true);
                // Nothing else is in there, but some of it could look like a match on disk.
                if self.table.elsewhere.is_some() {
                    matches.fill(0);
                }
                let mut next = 0;
                for (row, has_match) in has_match.iter().enumerate() {
                    numbers[next] = row as u32;
                    next += !has_match as usize;
                }
                next
            }
            Keeps::All | Keeps::Marked => {
                let is_mark = self.keeps == Keeps::Marked;
                matches.fill(if is_mark { 0 } else { self.table.no_match() });
                rows.iter().zip(of_keys).for_each(|(row, key)| matches[in_batch(*row)] = if is_mark { 1 } else { *key });
                count
            }
        };
        waiting.iter().for_each(|(row, number)| matches[in_batch(*row)] = *number);
        Ok(count)
    }
}
