//! Finds only the best match of each row, as in `ASOF JOIN`. The rows of the stored table that have the same key are sorted for that, so the best one is at an end of the
//! range that a row needs. After that, it's as if the row had matched a key that nothing else has.
//!
//! There are two ways to find that end, and each thread measures now and then which one is faster:
//!
//! - **From where the last row with the same key was.** If both tables are in the order of time, the next match is close to that.
//! - **For all rows of a batch at the same time,** one step of the search after the other. Then a row doesn't have to wait until the memory for another one is there. In large
//!   tables, a [pyramid](super::pyramid) also makes that fewer steps. It's only built if the first way turns out to be slow.

use super::{JoinOptions, check::Checker, choice::Choice, joined::Combinations, pyramid::{Pyramid, WIDTH, search_short}, table::StoredTable};
use crate::{Result, limit::{QueryMemory, Reservation}, sink::BATCH};
use compiler::{Best, ColumnBatch};
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Instant,
};

/// How rows are searched. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BestSearch {
    /// Whatever is faster.
    #[default]
    Adaptive,
    FromLast,
    AllAtOnce,
}

/// What all threads share.
pub struct BestMatches<'a> {
    table: &'a StoredTable<'a>,
    best: Best,
    search: BestSearch,
    /// The memory for a pyramid, if it could help and there's enough. Then whether some thread is about to build it.
    reservation: Option<Reservation<'a>>,
    is_building: AtomicBool,
    pyramid: OnceLock<Pyramid>,
}

/// If keys have fewer rows than this on average, a thread doesn't remember where the last ones were. That would take as much memory as the table. With only a few keys, it's in the
/// cache anyway.
const ENOUGH_ROWS: f64 = 16.0;
const FEW_KEYS: usize = 1 << 16;

/// How many batches a thread measures for each of the two ways, and after how many it does that again.
const TRIAL: usize = 2;
const INTERVAL: usize = 256;

/// Searching from the last row takes 3 to 10 nanoseconds for each row on Graviton5 if both tables are in order, and 50 to 100 if they aren't.
const SLOW: f64 = 15.0;

/// Its numbers for rows have to fit into 32 bits, with a few more at the end.
const MOST_FOR_PYRAMID: usize = u32::MAX as usize - 100;

impl<'a> BestMatches<'a> {
    pub fn new(table: &'a StoredTable<'a>, best: Best, options: &JoinOptions, memory: &'a QueryMemory) -> Self {
        let has_enough = table.rows as f64 >= ENOUGH_ROWS * table.index.keys as f64;
        let is_possible = has_enough || table.index.keys <= FEW_KEYS;
        let search = if options.best_search == BestSearch::Adaptive && !is_possible { BestSearch::AllAtOnce } else { options.best_search };
        let rows = table.found_rows();
        let could_help = rows > 0 && (has_enough && rows >= options.enough_for_pyramid || options.enough_for_pyramid == 0) && rows < MOST_FOR_PYRAMID;
        let reservation = if could_help { memory.reserve(Pyramid::size(rows)).ok() } else { None };
        BestMatches { table, best, search, reservation, is_building: AtomicBool::new(false), pyramid: OnceLock::new() }
    }

    fn pyramid(&self) -> Option<&Pyramid> {
        self.reservation.as_ref()?;
        Some(self.pyramid.get_or_init(|| Pyramid::new(self.table.sorted().expect("it's always sorted").1, self.table.found_rows())))
    }
}

/// What a thread needs for that.
pub struct BestFinder<'a> {
    shared: &'a BestMatches<'a>,
    /// The rows that are looked up, and pairs of one of them and a row of the table.
    rows: Combinations,
    pairs: Combinations,
    /// The part of the table that can match each of them.
    ranges: Vec<Range>,
    /// The ones that haven't found their match yet.
    left: Vec<u32>,
    /// For each pair, which of the rows it's for.
    owners: Vec<u32>,
    /// Those that have no range, and those whose range has all rows or none.
    none: Vec<u32>,
    all_after: Vec<u32>,
    ends: Vec<u32>,
    /// All rows with each key.
    whole: Vec<(u32, u32)>,
    choice: Choice,
    /// How many batches took long.
    slow: usize,
    /// For each key, how many of its rows came before the last one that was looked up.
    last: Vec<u32>,
}

/// The first row, and the one after the last one.
#[derive(Clone, Copy, Default)]
struct Range {
    start: u32,
    end: u32,
}

impl Range {
    /// Takes out the best row.
    #[inline(always)]
    fn next(&mut self, best: Best) -> Option<u32> {
        if self.start >= self.end {
            return None;
        }
        match best {
            Best::First => {
                self.start += 1;
                Some(self.start - 1)
            }
            Best::Last => {
                self.end -= 1;
                Some(self.end)
            }
        }
    }
}

/// Stands for no match.
const NONE: u32 = u32::MAX;

impl<'a> BestFinder<'a> {
    pub fn new(shared: &'a BestMatches<'a>) -> Self {
        let with_table = || Combinations { rows: vec![vec![]], ..Combinations::default() };
        BestFinder {
            shared,
            rows: with_table(),
            pairs: with_table(),
            ranges: vec![],
            left: vec![],
            owners: vec![],
            none: vec![],
            all_after: vec![],
            ends: vec![],
            whole: vec![],
            choice: Choice::new(TRIAL, INTERVAL),
            slow: 0,
            last: vec![],
        }
    }

    /// Replaces the numbers of the keys that some rows have by those of their best matches, and leaves out the rows without one. The rows have positions in the scan.
    pub fn run(&mut self, checker: Option<&mut Checker>, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &mut Vec<u32>, keys: &mut Vec<u32>) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        self.rows.count = rows.len();
        let scanned = self.rows.scanned.get_or_insert_default();
        scanned.clear();
        scanned.extend_from_slice(rows);
        let (best, starts) = (self.shared.best, self.shared.table.sorted().expect("it's always sorted").0);
        self.ranges.clear();
        let whole = |key: &u32| Range { start: starts[*key as usize], end: starts[*key as usize + 1] };
        let Some(checker) = checker else {
            keys.iter_mut().for_each(|key| *key = whole(key).next(best).unwrap_or(NONE));
            only_with_match(rows, keys);
            return Ok(());
        };
        self.none.clear();
        self.all_after.clear();
        if let Some(numbers) = checker.last_numbers(scan, &self.rows, best, &mut self.none, &mut self.all_after)? {
            // Between the rows that come before a number and those after it, that's where the range ends or starts.
            self.search(keys, numbers);
            self.all_after.iter().for_each(|row| self.ends[*row as usize] = starts[keys[*row as usize] as usize]);
            if self.none.is_empty() && !checker.has_filter() {
                for (key, at) in keys.iter_mut().zip(&self.ends) {
                    let (start, end) = (starts[*key as usize], starts[*key as usize + 1]);
                    *key = match best {
                        Best::First => if *at < end { *at } else { NONE },
                        Best::Last => if *at > start { *at - 1 } else { NONE },
                    };
                }
                only_with_match(rows, keys);
                return Ok(());
            }
            let ranges = keys.iter().zip(&self.ends).map(|(key, at)| match best {
                Best::First => Range { start: *at, end: starts[*key as usize + 1] },
                Best::Last => Range { start: starts[*key as usize], end: *at },
            });
            self.ranges.extend(ranges);
            self.none.iter().for_each(|row| self.ranges[*row as usize] = Range::default());
        } else {
            let (positions, starts) = checker.candidates(scan, &self.rows, keys)?;
            match starts {
                Some(starts) => self.ranges.extend(positions.iter().map(|at| Range { start: starts[*at as usize], end: starts[*at as usize + 1] })),
                None => self.ranges.extend(keys.iter().map(whole)),
            }
        }
        if checker.has_filter() {
            self.first_that_passes(checker, scan, rows, keys)?;
        } else {
            keys.iter_mut().zip(&mut self.ranges).for_each(|(key, range)| *key = range.next(best).unwrap_or(NONE));
        }
        only_with_match(rows, keys);
        Ok(())
    }

    /// Finds the first row for each of the keys whose number is larger than another one, or the end of the key.
    fn search(&mut self, keys: &[u32], numbers: &[i64]) {
        let BestMatches { table, search, .. } = self.shared;
        let (starts, order) = table.sorted().expect("it's always sorted");
        assert!(keys.len() <= BATCH && keys.len() == numbers.len() && keys.iter().all(|key| (*key as usize) < table.index.keys));
        self.ends.resize(keys.len(), 0);
        let is_measured = *search == BestSearch::Adaptive;
        // Whoever finds out that it's needed builds it, and all others go on without it until it's there.
        let is_waiting = is_measured && self.shared.reservation.is_some() && self.shared.pyramid.get().is_none();
        let start = is_measured.then(Instant::now);
        // The keys are there, and the table was built so that they only have rows of it.
        if if is_measured { !is_waiting && self.choice.uses_second() } else { *search == BestSearch::AllAtOnce } {
            self.whole.clear();
            self.whole.extend(keys.iter().map(|key| (starts[*key as usize], starts[*key as usize + 1])));
            let longest = self.whole.iter().map(|(start, end)| end - start).max().unwrap_or(0);
            if longest <= WIDTH as u32 {
                unsafe { search_short(order, &self.whole, numbers, &mut self.ends) };
            } else if let Some(pyramid) = self.shared.pyramid() {
                unsafe { pyramid.search(order, &self.whole, numbers, &mut self.ends) };
            } else {
                unsafe { search_at_once(&self.whole, numbers, order, &mut self.ends) };
            }
        } else {
            self.last.resize(table.index.keys, 0);
            unsafe { search_from_last(keys, numbers, starts, order, &mut self.last, &mut self.ends) };
        }
        let Some(start) = start else { return };
        if !is_waiting {
            self.choice.measure(keys.len(), start.elapsed());
        } else if start.elapsed().as_nanos() as f64 > SLOW * keys.len() as f64 {
            self.slow += 1;
            // At first, most of the time goes to memory that isn't in the cache yet.
            if self.slow > TRIAL && !self.shared.is_building.swap(true, Relaxed) {
                self.shared.pyramid();
            }
        }
    }

    /// The best match if it also has to pass conditions that the order says nothing about. Then this goes through all of them, starting with the best one. Most rows are done
    /// after the first one, and for the others, it's twice as many each time.
    fn first_that_passes(&mut self, checker: &mut Checker, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &[u32], found: &mut [u32]) -> Result<()> {
        let BestFinder { shared: BestMatches { best, .. }, pairs, ranges, left, owners, .. } = self;
        found.fill(NONE);
        left.clear();
        left.extend((0..rows.len() as u32).filter(|row| ranges[*row as usize].start < ranges[*row as usize].end));
        let mut at_once = 1;
        while !left.is_empty() {
            for some in left.chunks(BATCH / at_once) {
                owners.clear();
                pairs.rows[0].clear();
                for row in some {
                    let range = &mut ranges[*row as usize];
                    let stored = std::iter::from_fn(|| range.next(*best)).take(at_once);
                    pairs.rows[0].extend(stored);
                    owners.resize(pairs.rows[0].len(), *row);
                }
                pairs.count = owners.len();
                let scanned = pairs.scanned.get_or_insert_default();
                scanned.clear();
                scanned.extend(owners.iter().map(|row| rows[*row as usize]));
                for passed in checker.run(scan, pairs)? {
                    let found = &mut found[owners[*passed as usize] as usize];
                    // They are in order, so the first one is the best.
                    if *found == NONE {
                        *found = pairs.rows[0][*passed as usize];
                    }
                }
            }
            left.retain(|row| found[*row as usize] == NONE && ranges[*row as usize].start < ranges[*row as usize].end);
            at_once = (2 * at_once).min(BATCH);
        }
        Ok(())
    }
}

/// Leaves out the rows without a match.
fn only_with_match(rows: &mut Vec<u32>, matches: &mut Vec<u32>) {
    if matches.iter().fold(true, |have_all, row| have_all & (*row != NONE)) {
        return;
    }
    let mut count = 0;
    for i in 0..rows.len() {
        (rows[count], matches[count]) = (rows[i], matches[i]);
        count += (matches[i] != NONE) as usize;
    }
    rows.truncate(count);
    matches.truncate(count);
}

/// Searches for each number from where the last one with the same key was.
///
/// # Safety
/// The keys have to be in the table, and `last` and `ends` need as many places as there are keys in the table, or here.
unsafe fn search_from_last(keys: &[u32], numbers: &[i64], starts: &[u32], order: &[i64], last: &mut [u32], ends: &mut [u32]) {
    let comes_before = |at: usize, number: i64| unsafe { *order.get_unchecked(at) <= number };
    for ((key, number), end_of_range) in keys.iter().zip(numbers).zip(ends) {
        let key = *key as usize;
        let (first, end, last) = unsafe { (*starts.get_unchecked(key) as usize, *starts.get_unchecked(key + 1) as usize, last.get_unchecked_mut(key)) };
        let mut at = first + *last as usize;
        if at < end && comes_before(at, *number) {
            // Further on, in steps that are twice as large each time.
            let mut step = 1;
            at += 1;
            while at + step <= end && comes_before(at + step - 1, *number) {
                at += step;
                step *= 2;
            }
            at += unsafe { count_until(order.get_unchecked(at..end.min(at + step - 1)), *number) };
        } else if at > first && !comes_before(at - 1, *number) {
            let mut step = 1;
            at -= 1;
            while at >= first + step && !comes_before(at - step, *number) {
                at -= step;
                step *= 2;
            }
            let start = first.max((at + 1).saturating_sub(step));
            at = start + unsafe { count_until(order.get_unchecked(start..at), *number) };
        }
        *last = (at - first) as u32;
        *end_of_range = at as u32;
    }
}

/// How many of these are at most as large as a number. They are sorted.
#[inline(always)]
fn count_until(values: &[i64], number: i64) -> usize {
    values.partition_point(|value| *value <= number)
}

/// Searches for all of the numbers at the same time.
///
/// # Safety
/// The ranges have to be in the table, which has at least one row. There may not be more than a batch, and `ends` needs as many places.
unsafe fn search_at_once(ranges: &[(u32, u32)], numbers: &[i64], order: &[i64], ends: &mut [u32]) {
    let (mut left, last_row) = ([0u32; BATCH], order.len() - 1);
    let mut most = 0;
    for (((start, end_of_range), end), left) in ranges.iter().zip(&mut *ends).zip(&mut left) {
        (*end, *left) = (*start, end_of_range - start);
        most = most.max(*left);
    }
    while most > 0 {
        for ((number, end), left) in numbers.iter().zip(&mut *ends).zip(&mut left) {
            // The CPU can't predict where it goes on, so there's no branch. If there's nothing left, `half` is 0, and all of this changes nothing.
            let half = left.div_ceil(2);
            let before = half.saturating_sub(1);
            let comes_before = unsafe { *order.get_unchecked(((*end + before) as usize).min(last_row)) } <= *number;
            *end += if comes_before { half } else { 0 };
            *left = if comes_before { *left - half } else { before };
        }
        most /= 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both ways, compared with looking at all of them.
    #[test]
    fn both_searches() {
        let mut state = 3u64;
        let mut below = |n: u64| random::next(&mut state) % n;
        for _ in 0..500 {
            let (keys, spread) = (1 + below(5) as usize, 1 + below(200));
            let (mut starts, mut order) = (vec![0u32], vec![]);
            for _ in 0..keys {
                let mut rows: Vec<i64> = (0..1 + below(1 + spread)).map(|_| below(spread) as i64 - 50).collect();
                rows.sort_unstable();
                order.extend(rows);
                starts.push(order.len() as u32);
            }
            let extremes = [i64::MIN, i64::MAX];
            if below(4) == 0 {
                (order[0], *order.last_mut().unwrap()) = (extremes[0], extremes[1]);
            }
            let (mut last, count) = (vec![0; keys], 1 + below(300) as usize);
            for _ in 0..4 {
                let keys: Vec<u32> = (0..count).map(|_| below(keys as u64) as u32).collect();
                let numbers: Vec<i64> = (0..count).map(|_| if below(20) == 0 { extremes[below(2) as usize] } else { below(spread + 20) as i64 - 60 }).collect();
                let expected = keys.iter().zip(&numbers).map(|(key, number)| {
                    let rows = starts[*key as usize]..starts[*key as usize + 1];
                    rows.start + rows.filter(|row| order[*row as usize] <= *number).count() as u32
                });
                let expected: Vec<u32> = expected.collect();
                let [mut a, mut b] = [(); 2].map(|_| vec![0; count]);
                unsafe {
                    search_from_last(&keys, &numbers, &starts, &order, &mut last, &mut a);
                    let ranges: Vec<(u32, u32)> = keys.iter().map(|key| (starts[*key as usize], starts[*key as usize + 1])).collect();
                    search_at_once(&ranges, &numbers, &order, &mut b);
                }
                assert_eq!(a, expected);
                assert_eq!(b, expected);
            }
        }
    }
}
