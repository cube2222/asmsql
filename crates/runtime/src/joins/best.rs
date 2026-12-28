//! Finds only the best match of each row, as in `ASOF JOIN`. The rows of the stored table that have the same key are sorted for that, so the best one is at an end of the
//! range that a row needs. After that, it's as if the row had matched a key that nothing else has.

use super::{JoinOptions, check::Checker, joined::Combinations, search::{Searcher, Searches}, table::StoredTable};
use crate::{Result, limit::QueryMemory, sink::BATCH};
use compiler::{Best, ColumnBatch};

/// What all threads share.
pub struct BestMatches<'a> {
    table: &'a StoredTable<'a>,
    best: Best,
    search: Searches<'a>,
}

impl<'a> BestMatches<'a> {
    pub fn new(table: &'a StoredTable<'a>, best: Best, options: &JoinOptions, memory: &'a QueryMemory) -> Self {
        BestMatches { table, best, search: Searches::new(table, options, memory) }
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
    searcher: Searcher<'a>,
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
            searcher: Searcher::new(&shared.search),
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
            self.searcher.run(keys, numbers);
            let ends = &mut self.searcher.ends;
            self.all_after.iter().for_each(|row| ends[*row as usize] = starts[keys[*row as usize] as usize]);
            if self.none.is_empty() && !checker.has_filter() {
                for (key, at) in keys.iter_mut().zip(&*ends) {
                    let (start, end) = (starts[*key as usize], starts[*key as usize + 1]);
                    *key = match best {
                        Best::First => if *at < end { *at } else { NONE },
                        Best::Last => if *at > start { *at - 1 } else { NONE },
                    };
                }
                only_with_match(rows, keys);
                return Ok(());
            }
            let ranges = keys.iter().zip(&*ends).map(|(key, at)| match best {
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
