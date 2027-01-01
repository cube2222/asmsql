//! Conditions about a row and its match in another table, apart from their keys. See [`PairFilter`].

use super::{
    JoinOptions, Stored,
    joined::{Combinations, JoinedBatch, Matches, Sources},
    largest::{Largest, Search},
    search::{Searcher, Searches},
    lookup::KeyKernel,
    table::StoredTable,
};
use crate::{Result, batch::{Batch, Filtering, Filters, TextKernels}, limit::QueryMemory, sink::{BATCH, NO_STATE}};
use ::kernels::pick::Picked;
use compiler::{Best, ColumnBatch, PairFilter, PipelineColumn, ROWS_PER_STEP, RangeEnd, Scan, SecondEnd};

/// What all threads share.
pub struct Check<'a> {
    table: &'a StoredTable<'a>,
    range: Option<Range<'a>>,
    /// How the first end of a range is found.
    searches: Option<Searches<'a>>,
    own_ends: Option<Largest<'a>>,
    filter: Option<Filter<'a>>,
    /// The number of tables that have rows.
    tables: usize,
}

/// Which of the rows with the same key can match, if these are sorted.
struct Range<'a> {
    ends: KeyKernel<'a>,
    sources: Sources<'a>,
    from: Option<RangeEnd>,
    to: Option<RangeEnd>,
    /// Rows from this number on are never in it.
    null: Option<i64>,
    /// What their second number has to be.
    second: Option<SecondEnd>,
}

struct Filter<'a> {
    filters: Filters<'a>,
    columns: &'a [PipelineColumn],
    sources: Sources<'a>,
}

impl<'a> Check<'a> {
    /// `scan` is the one that the rows are from, and `tables` are those that their matches are from. The last one of them is `table`.
    pub fn new(pairs: &'a PairFilter, table: &'a StoredTable<'a>, scan: &Scan, tables: &[usize], stored: &Stored, options: &JoinOptions, memory: &'a QueryMemory) -> Result<Self> {
        let sources = |sources, columns| Sources::new(sources, &TextKernels::new(columns, memory), scan.columns.len(), tables, stored, memory);
        let range = pairs.range.as_ref().map(|range| {
            let sources = sources(&range.sources, &range.ends.pipeline.columns)?;
            Ok::<_, crate::Error>(Range { ends: KeyKernel::new(&range.ends), sources, from: range.from, to: range.to, null: range.null, second: range.second })
        });
        let filter = pairs.filter.as_ref().map(|filter| {
            let columns = &filter.scan.columns[..];
            let filters = Filters::with_lookups(&filter.scan, vec![], &[], [], Filtering::First, memory);
            Ok::<_, crate::Error>(Filter { filters, columns, sources: sources(&filter.sources, columns)? })
        });
        let range = range.transpose()?;
        // Only the best match of each row has its own way to find it. And if rows with null come after a range that has no other end, it's found together with these.
        let is_possible = range.as_ref().is_some_and(|range| range.to.is_some() || range.null.is_none());
        let searches = (is_possible && table.starts().is_some() && table.found_rows() > 0).then(|| Searches::new(table, options, memory));
        Ok(Check { table, range, searches, own_ends: None, filter: filter.transpose()?, tables: tables.len() })
    }

    /// Whether there's something to check for each pair. Otherwise, all rows in the range match, or all with the right second number.
    pub fn has_filter(&self) -> bool {
        self.filter.is_some()
    }

    /// Whether the matches of a row are only some of those in the range that [`Checker::candidates`] returns.
    pub fn has_gaps(&self) -> bool {
        self.filter.is_some() || self.is_searched()
    }

    /// Whether a row can seem to have the row that stands for no match. That doesn't happen in ranges.
    pub fn finds_missing(&self) -> bool {
        self.filter.is_some() && self.range.is_none()
    }

    /// Whether the second number says which of them these are.
    fn is_searched(&self) -> bool {
        self.range.as_ref().and_then(|range| range.second).is_some_and(|second| !second.is_only_last)
    }

    /// The second numbers, if some matches are found by them.
    fn largest(&self) -> &Largest<'a> {
        self.own_ends.as_ref().unwrap_or_else(|| &self.table.ends.as_ref().expect("it has a second number").largest)
    }

    /// The same with a copy of the second numbers, so that some of them can be [taken out](Checker::remove).
    pub fn with_own_ends(mut self, memory: &'a QueryMemory) -> Result<Self> {
        self.own_ends = self.is_searched().then(|| self.largest().copied(memory)).transpose()?;
        Ok(self)
    }

    /// What is needed of the scan, by its position.
    pub fn reads(&self) -> impl Iterator<Item = usize> {
        let of_range = self.range.iter().flat_map(|range| range.sources.reads());
        of_range.chain(self.filter.iter().flat_map(|filter| filter.sources.reads()))
    }
}

impl Range<'_> {
    /// How much smaller than its first end the last number is that comes before it. That one is in the range if there's only the larger end.
    fn less(&self) -> i128 {
        match (self.from, self.to) {
            (Some(from), _) => from.offset as i128 + from.is_included as i128,
            (None, Some(to)) => last_before(to),
            _ => unreachable!("a range has at least one end"),
        }
    }
}

/// What a thread needs for that.
pub struct Checker<'a> {
    check: &'a Check<'a>,
    filter: Option<(&'a Filter<'a>, Batch<'a>, Vec<Picked>)>,
    positions: Vec<u32>,
    /// All of them.
    every: Vec<u32>,
    /// For rows that are looked up.
    pairs: Combinations,
    matches: Matches,
    /// Whether each of these has a match.
    has_match: Vec<bool>,
    ends: Ends,
    searcher: Option<Searcher<'a>>,
    search: Search,
}

/// The rows of the stored table in the range of each other row, as if each of these had a key of its own.
pub struct InRange {
    pub keys: Vec<u32>,
    /// Where the rows of each key start, and then where they end.
    pub starts: Vec<u32>,
}

/// Where the rows of a range are.
#[derive(Default)]
struct Ends {
    picked: Vec<Picked>,
    numbers: Vec<i64>,
    rows: Vec<u32>,
    /// How large the second number of a match has to be at least, if there is one.
    least: Vec<i64>,
    /// The rows whose range has only one end, with their keys, and the last number before that end.
    asked: Vec<u32>,
    keys_of_asked: Vec<u32>,
    last: Vec<i64>,
    /// If there's another end, the last number before that one, and where the first one was.
    last_inside: Vec<i64>,
    firsts: Vec<u32>,
}

/// The smallest number after an end that a row can be sorted by, or the end itself without those that are equal to it.
fn first_after(RangeEnd { offset, .. }: RangeEnd, end: i64, with_equal: bool) -> i128 {
    end as i128 - offset as i128 + with_equal as i128
}

/// How much smaller than the larger end of a range the last number in it is.
fn last_before(to: RangeEnd) -> i128 {
    to.offset as i128 + !to.is_included as i128
}

/// How large the second number has to be, given what it's compared with. If it has to be smaller, that's about the [changed](super::ends) numbers. `None` if nothing is large enough.
fn least(SecondEnd { end: RangeEnd { is_included, offset }, is_smaller, is_nullable, .. }: SecondEnd, value: i64) -> Option<i64> {
    let (end, step) = (value as i128 - offset as i128, !is_included as i128);
    // Null is the smallest number of all.
    let smallest = i64::MIN + is_nullable as i64;
    if is_smaller {
        let most = end - step;
        (most >= i64::MIN as i128).then(|| (!(most.min(i64::MAX as i128) as i64)).max(smallest))
    } else {
        let least = end + step;
        (least <= i64::MAX as i128).then(|| least.max(smallest as i128) as i64)
    }
}

/// How many of these numbers are smaller than another one. They are sorted. The CPU can't predict where that is between them, so there's only
/// a single comparison for each step, without a branch. But often, all of them are smaller or larger, which it can predict.
fn count_before(values: &[i64], end: i128) -> usize {
    match values {
        [first, ..] if *first as i128 >= end => 0,
        [.., last] if (*last as i128) < end => values.len(),
        _ => values.partition_point(|value| *value < end as i64),
    }
}

/// The same, but faster if it's only a few of them.
fn count_before_near(values: &[i64], end: i128) -> usize {
    let mut most = 1;
    while most < values.len() && (values[most - 1] as i128) < end {
        most *= 2;
    }
    let least = most / 2;
    least + count_before(&values[least..most.min(values.len())], end)
}

impl<'a> Checker<'a> {
    pub fn new(check: &'a Check<'a>) -> Self {
        let picked = |sources: &Sources| (0..sources.len()).map(|_| Picked::default()).collect::<Vec<_>>();
        let filter = check.filter.as_ref().map(|filter| (filter, Batch::new(&filter.filters, filter.columns), picked(&filter.sources)));
        let ends = Ends { picked: check.range.as_ref().map_or(vec![], |range| picked(&range.sources)), rows: vec![0; BATCH + ROWS_PER_STEP], ..Ends::default() };
        let pairs = Combinations { rows: vec![vec![]; check.tables], ..Combinations::default() };
        Checker { check, filter, positions: vec![], every: (0..BATCH as u32).collect(), pairs, matches: Matches::default(), has_match: vec![], ends, searcher: check.searches.as_ref().map(Searcher::new), search: Search::default() }
    }

    /// See [`Check::has_filter`].
    pub fn has_filter(&self) -> bool {
        self.check.has_filter()
    }

    /// Returns which of these rows pass, by their positions. If they are sorted, they already have to be in the right range.
    pub fn run(&mut self, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &Combinations) -> Result<&[u32]> {
        let Checker { filter, positions, every, .. } = self;
        let Some((filter, batch, picked)) = filter.as_mut().filter(|_| rows.count > 0) else { return Ok(&every[..rows.count]) };
        let mut joined = JoinedBatch { sources: &filter.sources, scan, rows, picked, positions };
        let left = unsafe { batch.start(&mut joined, rows.count, &NO_STATE)? };
        batch.end(left);
        if left == rows.count { Ok(&every[..left]) } else { Ok(batch.left_rows().map_or(&[], |rows| &rows[..left])) }
    }

    /// If the ranges only have the end that isn't the best row, this returns for each row the last number that comes before that end or, if the best row is the first one, before the
    /// start of its range. `none` gets the rows without a range, and `all_after` those where every number comes after that. Returns `None` for any other kind of range.
    pub fn last_numbers(&mut self, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &Combinations, best: Best, none: &mut Vec<u32>, all_after: &mut Vec<u32>) -> Result<Option<&[i64]>> {
        let Check { range: Some(range), .. } = self.check else { return Ok(None) };
        // How much smaller than the end it is.
        let less = match (best, range) {
            (Best::Last, Range { from: None, null: None, second: None, .. }) | (Best::First, Range { to: None, null: None, second: None, .. }) => range.less(),
            _ => return Ok(None),
        };
        self.make_ends(range, scan, rows)?;
        let Ends { numbers, rows: with_ends, .. } = &mut self.ends;
        if numbers.len() < rows.count {
            let mut next = with_ends[..numbers.len()].iter().copied().peekable();
            none.extend((0..rows.count as u32).filter(|row| next.next_if_eq(row).is_none()));
            // All others move to their places, from the last one on, so that none of them is overwritten before.
            let present = numbers.len();
            numbers.resize(rows.count, 0);
            (0..present).rev().for_each(|i| numbers[with_ends[i] as usize] = numbers[i]);
        }
        if less != 0 {
            for (row, number) in numbers.iter_mut().enumerate() {
                let last = *number as i128 - less;
                *number = last.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
                if last < i64::MIN as i128 {
                    all_after.push(row as u32);
                }
            }
        }
        Ok(Some(numbers))
    }

    /// Makes the ends of the range for each row, or for some of them if they can be null.
    fn make_ends(&mut self, Range { ends, sources, .. }: &Range, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &Combinations) -> Result<()> {
        let Ends { picked, numbers, rows: with_ends, .. } = &mut self.ends;
        let mut joined = JoinedBatch { sources, scan, rows, picked, positions: &mut self.positions };
        let mut columns = vec![ColumnBatch { values: std::ptr::null(), valid: std::ptr::null() }; sources.len()];
        for column in ends.reads() {
            columns[*column] = crate::batch::Columns::all(&mut joined, *column)?;
        }
        unsafe { ends.run(&mut columns, rows.count, with_ends, numbers) }
    }

    /// Finds the rows of the stored table that can match some others, given the numbers of their keys. `None` if that's all rows with the same key.
    pub fn candidates(&mut self, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &Combinations, keys: &[u32]) -> Result<Option<InRange>> {
        let Check { table, range: Some(range @ Range { ends, from, to, null, second, .. }), .. } = self.check else { return Ok(None) };
        let (starts, order) = table.sorted().expect("it's sorted");
        self.make_ends(range, scan, rows)?;
        let Ends { numbers, rows: with_ends, least: of_rows, asked, keys_of_asked, last, last_inside, firsts, .. } = &mut self.ends;
        let less = if self.searcher.is_some() { range.less() } else { 0 };
        asked.clear();
        keys_of_asked.clear();
        last.clear();
        last_inside.clear();
        let mut found = vec![0; 2 * rows.count];
        of_rows.clear();
        of_rows.resize(rows.count, i64::MAX);
        for (i, ends_of_row) in numbers.chunks_exact(ends.rows.width).enumerate() {
            let row = if ends.rows.can_be_null { with_ends[i] as usize } else { i };
            let key = keys[row] as usize;
            // There's nothing to look at if no key was found.
            if key + 2 >= starts.len() - 1 {
                continue;
            }
            let ends_of_row = if let Some(second) = second {
                let (value, others) = ends_of_row.split_last().expect("it has one");
                let Some(least) = least(*second, *value) else { continue };
                of_rows[row] = least;
                others
            } else {
                ends_of_row
            };
            if self.searcher.is_some() {
                // All later than that are in the range if it has no other end, and none of them otherwise.
                let before = ends_of_row[0] as i128 - less;
                let largest = null.map_or(i64::MAX as i128, |null| null as i128 - 1);
                let other = from.and(*to).map(|to| (ends_of_row[1] as i128 - last_before(to)).min(largest));
                if before >= i64::MIN as i128 {
                    if other.is_none_or(|other| other > before) {
                        asked.push(row as u32);
                        keys_of_asked.push(key as u32);
                        last.push(before.min(largest) as i64);
                        last_inside.extend(other.map(|other| other as i64));
                    }
                    continue;
                }
                if other.is_none() {
                    if from.is_some() {
                        (found[2 * row], found[2 * row + 1]) = (starts[key], starts[key + 1]);
                    }
                    continue;
                }
            }
            let (first, last) = (starts[key] as usize, starts[key + 1] as usize);
            let values = &order[first..last];
            let start = from.map_or(0, |from| count_before(values, first_after(from, ends_of_row[0], !from.is_included)));
            let values = &values[start..];
            let end = to.map(|to| first_after(to, ends_of_row[ends_of_row.len() - 1], to.is_included));
            let end = end.into_iter().chain(null.map(i128::from)).min();
            // With two ends, there are usually only a few rows between them.
            let count = end.map_or(values.len(), |end| if from.is_some() && to.is_some() { count_before_near(values, end) } else { count_before(values, end) });
            (found[2 * row], found[2 * row + 1]) = ((first + start) as u32, (first + start + count) as u32);
        }
        if let Some(searcher) = self.searcher.as_mut().filter(|_| !asked.is_empty()) {
            searcher.run(keys_of_asked, last);
            if !last_inside.is_empty() {
                std::mem::swap(firsts, &mut searcher.ends);
                if searcher.is_even() {
                    searcher.run(keys_of_asked, last_inside);
                }
                for (i, (row, first)) in asked.iter().zip(&*firsts).enumerate() {
                    // There are usually only a few rows between both ends.
                    let end = if searcher.is_even() {
                        searcher.ends[i]
                    } else {
                        let rows = &order[*first as usize..starts[keys_of_asked[i] as usize + 1] as usize];
                        first + count_before_near(rows, last_inside[i] as i128 + 1) as u32
                    };
                    found[2 * *row as usize..][..2].copy_from_slice(&[*first, end]);
                }
                asked.clear();
            }
            for ((row, key), end) in asked.iter().zip(&*keys_of_asked).zip(&searcher.ends) {
                let range = if from.is_some() { [*end, starts[*key as usize + 1]] } else { [starts[*key as usize], *end] };
                found[2 * *row as usize..][..2].copy_from_slice(&range);
            }
        }
        if second.is_some_and(|second| second.is_only_last) {
            let largest = &table.ends.as_ref().expect("it has a second number").largest;
            for (range, least) in found.as_chunks_mut::<2>().0.iter_mut().zip(&*of_rows) {
                range[0] = if range[0] < range[1] && largest.number(range[1] as usize - 1) >= *least { range[1] - 1 } else { range[1] };
            }
        }
        self.search.start();
        Ok(Some(InRange { keys: (0..rows.count as u32).map(|row| 2 * row).collect(), starts: found }))
    }

    /// Takes out a match that nobody needs again, so that [`next`](Self::next) doesn't find it anymore. The table has to be [copied](Check::with_own_ends) for that.
    pub fn remove(&self, row: u32) {
        if self.check.is_searched() {
            self.check.largest().remove(row as usize);
        }
    }

    /// Finds the next matches of the rows that [`candidates`](Self::candidates) was about, like [`Matches::next`]. These still have to pass the [filter](Self::run), if there is one.
    /// `is_done` says which of the rows need no more of them.
    pub fn next(&mut self, matches: &mut Matches, keys: &[u32], starts: &[u32], is_done: impl Fn(usize) -> bool) -> bool {
        if !self.check.is_searched() {
            matches.skip(keys, starts, is_done);
            return matches.next(keys, starts);
        }
        let largest = self.check.largest();
        let range = |row: usize| (starts[keys[row] as usize], starts[keys[row] as usize + 1]);
        unsafe { self.search.next(largest, &self.ends.least, range, is_done, &mut matches.copies, &mut matches.rows) }
    }

    /// Finds out which rows have a match that passes. Each one has a position in the scan, and the number of the key that it matches.
    pub fn any(&mut self, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &[u32], keys: &[u32]) -> Result<&[bool]> {
        let (mut pairs, mut matches, mut has_match) = (std::mem::take(&mut self.pairs), std::mem::take(&mut self.matches), std::mem::take(&mut self.has_match));
        // After an error, a thread may still go on with other rows, and then nobody has put this back.
        pairs.rows.resize(self.check.tables, vec![]);
        has_match.clear();
        has_match.resize(rows.len(), false);
        pairs.count = rows.len();
        let scanned = pairs.scanned.get_or_insert_default();
        scanned.clear();
        scanned.extend_from_slice(rows);
        let in_range = self.candidates(scan, &pairs, keys)?;
        let (keys, starts) = in_range.as_ref().map_or((keys, self.check.table.starts()), |found| (&found.keys[..], Some(&found.starts[..])));
        if self.filter.is_none() {
            // Then every row in the range matches.
            let starts = starts.expect("it's a range");
            let ranges = keys.iter().map(|key| (starts[*key as usize], starts[*key as usize + 1]));
            if self.check.is_searched() {
                let largest = self.check.largest();
                has_match.iter_mut().zip(ranges).zip(&self.ends.least).for_each(|((has_match, (start, end)), least)| *has_match = largest.has_any(start, end, *least));
            } else {
                has_match.iter_mut().zip(ranges).for_each(|(has_match, (start, end))| *has_match = start < end);
            }
            (self.pairs, self.matches, self.has_match) = (pairs, matches, has_match);
            return Ok(&self.has_match);
        }
        let mut check = |checker: &mut Self, copies: &[u32], stored: &[u32], has_match: &mut [bool]| {
            pairs.count = copies.len();
            let scanned = pairs.scanned.get_or_insert_default();
            scanned.clear();
            scanned.extend(copies.iter().map(|copy| rows[*copy as usize]));
            pairs.rows[0].clear();
            pairs.rows[0].extend_from_slice(stored);
            for passed in checker.run(scan, &pairs)? {
                has_match[copies[*passed as usize] as usize] = true;
            }
            Ok::<_, crate::Error>(())
        };
        match starts {
            None => {
                let every: Vec<u32> = (0..rows.len() as u32).collect();
                check(self, &every, keys, &mut has_match)?;
            }
            Some(starts) if self.check.is_searched() => {
                while self.next(&mut matches, keys, starts, |i| has_match[i]) {
                    check(self, &matches.copies, &matches.rows, &mut has_match)?;
                }
            }
            Some(starts) => {
                // Often, the first row with the key already is a match.
                let some: Vec<u32> = (0..rows.len() as u32).filter(|i| starts[keys[*i as usize] as usize] < starts[keys[*i as usize] as usize + 1]).collect();
                let first: Vec<u32> = some.iter().map(|i| starts[keys[*i as usize] as usize]).collect();
                check(self, &some, &first, &mut has_match)?;
                matches.start(keys, starts);
                matches.skip(keys, starts, |i| has_match[i]);
                while matches.next(keys, starts) {
                    check(self, &matches.copies, &matches.rows, &mut has_match)?;
                    matches.skip(keys, starts, |i| has_match[i]);
                }
            }
        }
        (self.pairs, self.matches, self.has_match) = (pairs, matches, has_match);
        Ok(&self.has_match)
    }
}
