//! If the key of a join is a column with a dictionary, each entry is only looked up once, and rows find their match with their code:
//!
//! ```text
//! by value:  code → key → hash → stored table → number of the match
//! by code:   code → number of the match, or none
//! ```
//!
//! That's worth it if there are several rows for each entry, what's known about the entries fits into the cache, and the usual way is slow enough. So each thread measures both now and then.

use super::{index::Found, lookup::KeyKernel, table::StoredTable};
use crate::{
    choice::Choice,
    kernels::key_finder,
    limit::{QueryMemory, Reservation},
    sink::BATCH,
};
use compiler::{ColumnBatch, ColumnType, KeyFinder, ROWS_PER_STEP};
use extension::NumberDictionary;
use std::{ptr::null, slice::from_raw_parts, time::{Duration, Instant}};

/// Whether joins and groups do something once for each entry of a dictionary, and not for each row. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ByCode {
    /// If it's faster.
    Adaptive,
    Always,
    Never,
}

/// How many batches of each way a thread measures, and after how many batches it does that again.
const TRIAL: usize = 4;
const INTERVAL: usize = 512;
/// After so many dictionaries in a row that had too few rows, or batches without codes, it doesn't ask for them for some batches, and each time for twice as many.
const PATIENCE: usize = 2;
const MISSING: usize = 8;
const PAUSES: [usize; 2] = [64, 4096];

/// What a thread knows about the entries of the current dictionary.
pub struct Entries<'a> {
    when: ByCode,
    /// The number of the dictionary.
    dictionary: u64,
    /// For each entry, one more than the number of its match, or 0 if there's none.
    matches: Vec<u32>,
    are_known: bool,
    /// Whether the key can't be calculated for one of them. That's only an error if a row has it.
    have_failed: bool,
    /// How many rows were looked up with this dictionary, and about how many with each one before.
    rows: usize,
    rows_before: usize,
    /// How many dictionaries in a row had too few rows, and how many batches had no codes. For how many batches it doesn't ask for codes because of that, and for how many the next time.
    unused: usize,
    missing: usize,
    pause: usize,
    next_pause: usize,
    /// By value, or by code. That only counts batches where the entries are known.
    choice: Choice,
    memory: &'a QueryMemory,
    reservation: Reservation<'a>,
    /// The last entries, with something after them.
    last: Vec<u8>,
}

impl<'a> Entries<'a> {
    pub fn new(when: ByCode, memory: &'a QueryMemory) -> Self {
        Entries {
            when,
            dictionary: 0,
            matches: vec![],
            are_known: false,
            have_failed: false,
            rows: 0,
            rows_before: 0,
            unused: 0,
            missing: 0,
            pause: 0,
            next_pause: PAUSES[0],
            choice: Choice::new(TRIAL, INTERVAL),
            memory,
            reservation: memory.nothing(),
            last: vec![],
        }
    }

    /// Whether it could be worth it to ask for codes.
    pub fn need_codes(&self) -> bool {
        match self.when {
            ByCode::Never => false,
            ByCode::Always => true,
            ByCode::Adaptive => self.pause == 0 && (self.choice.uses_second() || self.choice.is_measuring()),
        }
    }

    /// Whether the entries should be [looked up](Self::look_up) for these rows, if that isn't done already. They may have no dictionary.
    pub fn are_worth_it(&mut self, dictionary: Option<&NumberDictionary>, rows: usize) -> bool {
        let Some(dictionary) = dictionary else {
            self.missing += 1;
            if self.missing == MISSING {
                self.start_pause();
            }
            return false;
        };
        if self.dictionary != dictionary.number {
            if self.dictionary != 0 && !self.are_known {
                self.unused += 1;
            } else if self.are_known {
                (self.unused, self.next_pause) = (0, PAUSES[0]);
            }
            // The next one can be very different, for example because another thread has taken a part of the row group.
            self.rows_before = if self.rows_before == 0 { self.rows } else { (self.rows_before + self.rows) / 2 };
            (self.dictionary, self.are_known, self.have_failed, self.rows) = (dictionary.number, false, false, 0);
        }
        self.missing = 0;
        let before = self.rows;
        self.rows += rows;
        if self.when != ByCode::Adaptive || self.have_failed {
            return !self.have_failed;
        }
        // Then it takes at most twice as long as by value, whatever comes next. If it's known how fast both ways are, this dictionary probably has about as many rows as the one before.
        let left = self.rows_before.saturating_sub(before) as f64;
        self.are_known || before >= dictionary.count || self.choice.times().is_some_and(|[by_value, by_code]| left * (by_value - by_code) > dictionary.count as f64 * by_value)
    }

    /// Whether [`Self::look_up`] has nothing to do for the current dictionary.
    pub fn are_known(&self) -> bool {
        self.are_known
    }

    /// Whether the next rows should find their match by code. If not, that's only to measure how long it takes otherwise.
    pub fn are_used(&self) -> bool {
        self.when == ByCode::Always || self.choice.uses_second()
    }

    /// Whether to measure how long it takes to find the matches of the next batch.
    pub fn are_measured(&self) -> bool {
        self.are_known && self.choice.is_measuring()
    }

    /// Has to be called after a batch that had codes, with when it started if it's [measured](Self::are_measured).
    pub fn measure(&mut self, rows: usize, start: Option<Instant>) {
        if self.unused == PATIENCE {
            self.start_pause();
        } else if self.are_known {
            self.choice.measure(rows, start.map_or(Duration::ZERO, |start| start.elapsed()));
        }
    }

    /// The same for a batch without codes, also if nobody has asked for them.
    pub fn pass(&mut self) {
        if self.pause > 0 {
            self.pause -= 1;
        } else if !self.choice.is_measuring() {
            self.choice.measure(0, Duration::ZERO);
        }
    }

    fn start_pause(&mut self) {
        (self.unused, self.missing, self.pause) = (0, 0, self.next_pause);
        self.next_pause = (2 * self.next_pause).min(PAUSES[1]);
        // Whatever comes after that isn't about this one.
        self.dictionary = 0;
    }

    /// Looks up all entries, unless that's done already. The key only needs the column with this number, whose values are the entries. `false` if that isn't possible.
    ///
    /// # Safety
    /// The entries have to be there.
    pub unsafe fn look_up(&mut self, dictionary: &NumberDictionary, (column, ty): (usize, ColumnType), key: &KeyKernel, table: &StoredTable, columns: &mut [ColumnBatch], numbers: &mut [u32], keys: &mut Vec<i64>, found: &mut Found) -> bool {
        let is_large_enough = self.matches.len() >= dictionary.codes;
        if self.are_known && is_large_enough {
            return true;
        }
        if !is_large_enough {
            let Ok(more) = self.memory.reserve((dictionary.codes - self.matches.len()) * size_of::<u32>()) else {
                self.have_failed = true;
                return false;
            };
            self.reservation.join(more);
        }
        // It keeps the size of the largest one.
        let size = dictionary.codes.max(self.matches.len());
        if !self.are_known {
            self.matches.clear();
        }
        self.matches.resize(size, 0);
        if std::mem::replace(&mut self.are_known, true) {
            return true;
        }
        for first in (0..dictionary.count).step_by(BATCH) {
            let count = (dictionary.count - first).min(BATCH);
            let mut values = unsafe { dictionary.entries.add(first * ty.width()) };
            if count % ROWS_PER_STEP > 0 {
                // Kernels also read what comes after them.
                self.last.clear();
                self.last.extend_from_slice(unsafe { from_raw_parts(values, count * ty.width()) });
                self.last.resize((count + ROWS_PER_STEP) * ty.width(), 0);
                values = self.last.as_ptr();
            }
            columns[column] = ColumnBatch { values, valid: null() };
            if unsafe { key.run(columns, count, numbers, keys) }.is_err() {
                (self.are_known, self.have_failed) = (false, true);
                return false;
            }
            let kept = unsafe { table.find(keys, keys.len() / key.rows.width, found) };
            for key_number in &found.keys[..kept] {
                let entry = if key.rows.can_be_null { numbers[*key_number as usize] } else { *key_number };
                self.matches[first + entry as usize] = found.matches[*key_number as usize] + 1;
            }
        }
        // So that nobody measures how long that takes.
        key_finder(KeyFinder::Known);
        true
    }

    /// For each entry, one more than the number of its match, or 0 if there's none.
    pub fn matches(&self) -> &[u32] {
        &self.matches
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::dangling;

    fn dictionary(number: u64, count: usize) -> NumberDictionary {
        NumberDictionary { entries: dangling(), count, number, codes: count }
    }

    /// Goes through dictionaries with so many entries and batches each, given how long a row takes in both ways. Returns how many batches found their matches by code, for each of them.
    fn run(entries: &mut Entries, first: u64, dictionaries: usize, (count, batches): (usize, usize), [by_value, by_code]: [u64; 2]) -> Vec<usize> {
        let used = |entries: &mut Entries, number: u64| {
            if !entries.need_codes() {
                entries.pass();
                return false;
            }
            entries.are_known |= entries.are_worth_it(Some(&dictionary(first + number, count)), BATCH);
            let is_by_code = entries.are_known && entries.are_used();
            let time = Duration::from_nanos(BATCH as u64 * 100 * if is_by_code { by_code } else { by_value });
            entries.measure(BATCH, Instant::now().checked_sub(time).filter(|_| entries.are_measured()));
            is_by_code
        };
        (0..dictionaries as u64).map(|number| (0..batches).filter(|_| used(entries, number)).count()).collect()
    }

    #[test]
    fn whatever_is_faster_wins() {
        let memory = QueryMemory::new(1 << 30);
        let entries = || Entries::new(ByCode::Adaptive, &memory);
        // The first dictionary waits until there were as many rows as entries, and then both ways are measured. For later ones, it's known that it's worth it.
        assert_eq!(run(&mut entries(), 1, 3, (3 * BATCH, 60), [4, 1]), [60 - 3 - TRIAL, 60, 60]);
        // The usual way is only measured now and then, also if that starts together with a new dictionary.
        let by_code: usize = run(&mut entries(), 1, 100, (3 * BATCH, INTERVAL / 8), [4, 1]).iter().sum();
        assert_eq!(by_code, 100 * INTERVAL / 8 - 3 - 13 * TRIAL);
        // It's slower, so only a few batches try it, and again after a while.
        assert_eq!(run(&mut entries(), 1, 3, (3 * BATCH, 60), [1, 4]), [TRIAL, 0, 0]);
        assert_eq!(run(&mut entries(), 1, 1, (3 * BATCH, 3 * INTERVAL), [1, 4]), [3 * TRIAL]);
        // There are never enough rows for it, so it hardly ever asks anymore. But once there are, it notices.
        let mut few = entries();
        assert_eq!(run(&mut few, 1, 50, (90 * BATCH, 60), [4, 1]), [0; 50]);
        assert!(few.pause > 0 && few.next_pause > 1000);
        assert!(run(&mut few, 51, 50, (BATCH, 60), [4, 1])[49] == 60);
        // It isn't worth it for a dictionary with many more entries than the ones before, but it's used again after that.
        let mut changing = entries();
        run(&mut changing, 1, 2, (BATCH, 20), [4, 1]);
        assert_eq!(run(&mut changing, 3, 1, (40 * BATCH, 20), [4, 1]), [0]);
        assert_eq!(run(&mut changing, 4, 1, (BATCH, 20), [4, 1]), [20]);
        for (when, expected) in [(ByCode::Always, 20), (ByCode::Never, 0)] {
            assert_eq!(run(&mut Entries::new(when, &memory), 1, 1, (90 * BATCH, 20), [1, 4]), [expected]);
        }
    }
}
