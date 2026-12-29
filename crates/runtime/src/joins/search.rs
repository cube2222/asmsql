//! Finds where a range ends among the rows of a stored table that have the same key, if these are sorted. That's for joins with an inequality, and for the best match of an `ASOF JOIN`.
//!
//! There are two ways to do that, and each thread measures now and then which one is faster:
//!
//! - **From where the last row with the same key was.** If both tables are in the order of time, the next range ends close to that.
//! - **For all rows of a batch at the same time,** one step of the search after the other. Then a row doesn't have to wait until the memory for another one is there. In large
//!   tables, a [pyramid](super::pyramid) also makes that fewer steps. It's only built if the first way turns out to be slow. In small tables, no row has to wait, so there's simply one search after the other.
//!
//! If the numbers are evenly spaced, such as the minutes or days of a calendar, nothing has to be searched. Then the place is calculated.

use super::{JoinOptions, pyramid::{Pyramid, WIDTH, search_short}, table::StoredTable};
use crate::{choice::Choice, limit::{QueryMemory, Reservation}, sink::BATCH};
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Instant,
};

/// How rows are searched. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RangeSearch {
    /// Whatever is faster.
    #[default]
    Adaptive,
    FromLast,
    AllAtOnce,
}

/// What all threads share.
pub struct Searches<'a> {
    table: &'a StoredTable<'a>,
    way: RangeSearch,
    /// How far the numbers with the same key are from each other, if that's the same for all of them.
    step: Option<u64>,
    /// Whether all of its numbers fit into the cache.
    is_small: bool,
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

impl<'a> Searches<'a> {
    pub fn new(table: &'a StoredTable<'a>, options: &JoinOptions, memory: &'a QueryMemory) -> Self {
        let has_enough = table.rows as f64 >= ENOUGH_ROWS * table.index.keys as f64;
        let is_possible = has_enough || table.index.keys <= FEW_KEYS;
        let way = if options.range_search == RangeSearch::Adaptive && !is_possible { RangeSearch::AllAtOnce } else { options.range_search };
        let rows = table.found_rows();
        let is_small = rows < options.enough_for_pyramid;
        let could_help = rows > 0 && !is_small && (has_enough || options.enough_for_pyramid == 0) && rows < MOST_FOR_PYRAMID;
        let reservation = if could_help { memory.reserve(Pyramid::size(rows)).ok() } else { None };
        let step = table.sorted().filter(|_| options.range_search == RangeSearch::Adaptive).and_then(|(starts, order)| step(starts, order));
        Searches { table, way, step, is_small, reservation, is_building: AtomicBool::new(false), pyramid: OnceLock::new() }
    }

    /// Whether a place is only calculated.
    pub fn is_even(&self) -> bool {
        self.step.is_some()
    }

    fn pyramid(&self) -> Option<&Pyramid> {
        self.reservation.as_ref()?;
        Some(self.pyramid.get_or_init(|| Pyramid::new(self.table.sorted().expect("it's always sorted").1, self.table.found_rows())))
    }
}

/// How far the numbers with the same key are from each other, if that's the same for all of them. If it isn't, that's usually clear after the first few.
fn step(starts: &[u32], order: &[i64]) -> Option<u64> {
    let mut step = None;
    let is_even = starts[..starts.len() - 2].windows(2).all(|key| {
        order[key[0] as usize..key[1] as usize].windows(2).all(|numbers| {
            // They are sorted, so this is never negative.
            let own = numbers[1].wrapping_sub(numbers[0]) as u64;
            *step.get_or_insert(own) == own
        })
    });
    step.filter(|step| is_even && *step > 0)
}

/// What a thread needs for that.
pub struct Searcher<'a> {
    shared: &'a Searches<'a>,
    /// What was found.
    pub ends: Vec<u32>,
    /// All rows with each key.
    whole: Vec<(u32, u32)>,
    choice: Choice,
    /// How many batches took long.
    slow: usize,
    /// For each key, how many of its rows came before the last one that was looked up.
    last: Vec<u32>,
}

impl<'a> Searcher<'a> {
    /// See [`Searches::is_even`].
    pub fn is_even(&self) -> bool {
        self.shared.is_even()
    }

    pub fn new(shared: &'a Searches<'a>) -> Self {
        Searcher { shared, ends: vec![], whole: vec![], choice: Choice::new(TRIAL, INTERVAL), slow: 0, last: vec![] }
    }

    /// Finds the first row for each of the keys whose number is larger than another one, or the end of the key. All of the keys have to be in the table.
    pub fn run(&mut self, keys: &[u32], numbers: &[i64]) {
        let Searches { table, way, .. } = self.shared;
        let (starts, order) = table.sorted().expect("it's always sorted");
        assert!(keys.len() <= BATCH && keys.len() == numbers.len() && keys.iter().all(|key| (*key as usize) < table.index.keys));
        self.ends.resize(keys.len(), 0);
        if let Some(step) = self.shared.step {
            for ((key, number), end) in keys.iter().zip(numbers).zip(&mut self.ends) {
                let (start, end_of_key) = (starts[*key as usize], starts[*key as usize + 1]);
                let first = order[start as usize];
                let count = if start == end_of_key || *number < first { 0 } else { number.wrapping_sub(first) as u64 / step + 1 };
                *end = start + count.min((end_of_key - start) as u64) as u32;
            }
            return;
        }
        let is_measured = *way == RangeSearch::Adaptive;
        // Whoever finds out that it's needed builds it, and all others go on without it until it's there.
        let is_waiting = is_measured && self.shared.reservation.is_some() && self.shared.pyramid.get().is_none();
        let start = is_measured.then(Instant::now);
        // The keys are there, and the table was built so that they only have rows of it.
        if if is_measured { !is_waiting && self.choice.uses_second() } else { *way == RangeSearch::AllAtOnce } {
            self.whole.clear();
            self.whole.extend(keys.iter().map(|key| (starts[*key as usize], starts[*key as usize + 1])));
            let longest = self.whole.iter().map(|(start, end)| end - start).max().unwrap_or(0);
            if self.shared.is_small {
                for (((start, end), number), found) in self.whole.iter().zip(numbers).zip(&mut self.ends) {
                    *found = start + count_until(&order[*start as usize..*end as usize], *number) as u32;
                }
            } else if longest <= WIDTH as u32 {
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

    #[test]
    fn numbers_that_are_evenly_spaced() {
        let of = |keys: &[&[i64]]| {
            let ends = keys.iter().scan(0, |end, rows| { *end += rows.len() as u32; Some(*end) });
            // After the last key, there are the ends of the rows without one, and of the one for no match.
            let starts: Vec<u32> = [0].into_iter().chain(ends).collect();
            let all = *starts.last().unwrap();
            step(&[&starts[..], &[all, all + 1]].concat(), &keys.concat())
        };
        assert_eq!(of(&[&[3, 6, 9], &[-5, -2], &[7], &[]]), Some(3));
        assert_eq!(of(&[&[3, 6, 9], &[-5, -1]]), None);
        assert_eq!(of(&[&[3, 6, 10]]), None);
        // From one end of all numbers to the other one.
        assert_eq!(of(&[&[i64::MIN, i64::MAX]]), Some(u64::MAX));
        // All of them are the same, or there's nothing to compare.
        assert_eq!([of(&[&[4, 4, 4]]), of(&[&[4], &[5]]), of(&[])], [None; 3]);
    }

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
