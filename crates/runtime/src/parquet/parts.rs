//! Splits row groups into parts, so that several threads can work on one.
//!
//! ```text
//! row group:   | 0 | 1 | 2 | 3 | 4 | 5 | 6 | 7 |
//! one thread:    ────────────────────────────►
//! with help:     ────────────►  ───────►  ────►
//! ```
//!
//! The thread that gets a row group goes through all of its parts, as if there weren't any. Only if others have nothing to do, and enough is left, it gives them the last ones.
//! They can do the same in turn. For everything after the reader, each part is a morsel.

use super::{
    Morsel,
    index::{PageFilter, Stretch},
    metadata::{Encoding, Page, PageKind},
};
use crate::{
    Result,
    schedule::{Helpers, Stop},
    sink::BATCH,
};
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
    time::Duration,
};

#[derive(Clone, Copy, Debug)]
pub struct PartOptions {
    /// How many rows a part has, which is a multiple of 64.
    pub rows: usize,
    /// Another thread has to have at least this much to do. It has to wake up or even start, and it opens pages that others have opened already.
    pub least: Duration,
}

/// The most parts of a table, because the [place of a row](compiler::ExprKind::Place) doesn't have more bits for them.
const MOST_PARTS: usize = 1 << 20;

/// How many rows a part of a table has, given those of its row groups. That's usually `size`, but very large tables have larger parts.
pub fn rows_of_part(row_groups: &[usize], size: usize) -> usize {
    let fits = |size: &usize| row_groups.iter().map(|rows| rows.div_ceil(*size)).sum::<usize>() <= MOST_PARTS.max(row_groups.len());
    std::iter::successors(Some(size), |size| Some(2 * size)).find(fits).expect("each row group can be a single part")
}

impl Default for PartOptions {
    fn default() -> Self {
        // DuckDB and we write row groups with 122,880 rows, so that's a quarter.
        PartOptions { rows: 15 * BATCH, least: Duration::from_micros(200) }
    }
}

/// A part of a row group.
#[derive(Clone)]
pub struct Part {
    /// Its number in the row group.
    pub number: usize,
    /// The rows that are needed, if there are any.
    pub stretches: Vec<Stretch>,
}

impl Part {
    pub fn rows(&self) -> usize {
        self.stretches.iter().map(|stretch| stretch.rows.len()).sum()
    }
}

/// Splits the needed rows of a row group that has `count` parts with `size` rows each. Those that have the best rows come first, if it's known which ones these are.
pub fn split(stretches: Vec<Stretch>, count: usize, size: usize, filter: Option<&PageFilter>) -> VecDeque<Part> {
    let mut parts: Vec<Part> = (0..count).map(|number| Part { number, stretches: vec![] }).collect();
    for Stretch { rows, least } in stretches {
        for number in rows.start / size..rows.end.div_ceil(size) {
            let rows = rows.start.max(number * size)..rows.end.min((number + 1) * size);
            parts[number].stretches.push(Stretch { rows, least: least.clone() });
        }
    }
    let Some(key) = filter.and_then(PageFilter::only_key) else { return parts.into() };
    let descending = key.text.is_some_and(|text| text.descending);
    let least = |part: &Part| part.stretches.iter().filter_map(|stretch| stretch.least.first()).map(|least| (least.word, least.text_in_order(descending))).min();
    if parts.iter().all(|part| least(part).is_none()) {
        return parts.into();
    }
    // Those without any rows come last.
    parts.sort_by_cached_key(|part| least(part).map_or((true, None), |least| (false, Some(least))));
    // Readers only go forward, and opening them again takes some time. So there are more and more parts before that.
    let (mut sorted, mut next) = (0, 1);
    while sorted < parts.len() {
        let end = parts.len().min(sorted + next);
        parts[sorted..end].sort_by_key(|part| part.number);
        (sorted, next) = (end, 2 * next);
    }
    parts.into()
}

/// How many bytes a thread has to decompress before it gets to a row in the middle of a page. Others have done that already, so it's only worth it if there's enough to do after it.
pub struct Opening {
    /// Those of all dictionaries.
    dictionaries: usize,
    /// For each column: how many values come before each page, and how many bytes it has. At the end, there's the number of all values.
    columns: Vec<Vec<(usize, usize)>>,
}

/// About how many bytes a thread decompresses in a second.
const SPEED: f64 = 2e9;

impl Opening {
    pub fn new<'p, 'a: 'p>(columns: impl Iterator<Item = &'p [Page<'a>]>) -> Self {
        let mut opening = Opening { dictionaries: 0, columns: vec![] };
        for pages in columns {
            let (mut all, mut values) = (vec![], 0);
            for page in pages {
                if matches!(page.kind, PageKind::Dictionary) {
                    opening.dictionaries += page.uncompressed_len;
                    continue;
                }
                // Values with a fixed size can be skipped right away.
                let is_free = page.codec.is_none() && matches!(page.kind, PageKind::V1(Encoding::Plain) | PageKind::V2(Encoding::Plain, _) | PageKind::Missing);
                all.push((values, if is_free { 0 } else { page.uncompressed_len }));
                values += page.values;
            }
            all.push((values, 0));
            opening.columns.push(all);
        }
        opening
    }

    /// About how many seconds that takes before a row, given by which part of all rows comes before it.
    fn seconds(&self, before: f64) -> f64 {
        let of_column = |pages: &Vec<(usize, usize)>| {
            let at = before * pages[pages.len() - 1].0 as f64;
            let next = pages.partition_point(|(values, _)| *values as f64 <= at);
            let ([.., (start, bytes)], [(end, _), ..]) = pages.split_at(next) else { return 0.0 };
            *bytes as f64 * (at - *start as f64) / (end - start) as f64
        };
        (self.dictionaries as f64 + self.columns.iter().map(of_column).sum::<f64>()) / SPEED
    }
}

/// Decides when a thread gives away parts of its row group.
pub struct Sharing<'a> {
    pub helpers: &'a Helpers<'a>,
    /// Puts a morsel into the queue.
    pub give: &'a dyn Fn(Morsel),
    pub least: Duration,
    /// How often that has happened, for the record.
    pub given: &'a AtomicUsize,
}

/// For the record of a statement, see [`Sharing::given`].
pub fn note_given(given: &AtomicUsize, stop: &Stop) {
    let given = given.load(Relaxed);
    if given > 0 {
        stop.note(|| format!("parts of row groups went to {given} other thread{}", if given == 1 { "" } else { "s" }));
    }
}

/// What a thread still has of its row group.
pub struct Work {
    pub parts: VecDeque<Part>,
    /// How many rows are in these.
    left: usize,
    /// How many parts the whole row group has.
    count: usize,
    /// When the thread has looked at the time before, and how many batches and rows came since then. It starts when that's needed for the first time, because the first
    /// batch of a query also has to wait for generated code.
    since: Option<Duration>,
    batches: usize,
    rows: usize,
    /// How long it took for each row between the last two times, in seconds, or 0 if it hasn't looked twice yet.
    of_row: f64,
    opening: Option<Opening>,
}

impl Work {
    pub fn new(parts: VecDeque<Part>, count: usize) -> Self {
        let left = parts.iter().map(Part::rows).sum();
        Work { parts, left, count, since: None, batches: 0, rows: 0, of_row: 0.0, opening: None }
    }

    /// The next part, if it comes after others that were read already.
    pub fn next(&mut self, after: usize) -> Option<Part> {
        let part = self.parts.pop_front_if(|part| part.number >= after)?;
        self.left -= part.rows();
        Some(part)
    }
}

impl Sharing<'_> {
    /// Gives away some of the parts that a thread has left, after a batch with this many rows. `opening` looks at all pages, and `with` makes a morsel of some parts.
    pub fn share(&self, work: &mut Work, rows: usize, opening: impl FnOnce() -> Result<Opening>, with: impl Fn(VecDeque<Part>) -> Morsel) -> Result<()> {
        let mut helpers = self.helpers.count();
        if work.parts.is_empty() || helpers == 0 {
            work.since = None;
            return Ok(());
        }
        if self.least.is_zero() {
            self.give_to(helpers, work, with);
            return Ok(());
        }
        let Some(since) = work.since else {
            (work.since, work.batches, work.rows, work.of_row) = (Some(time_of_thread()), 0, 0, 0.0);
            return Ok(());
        };
        (work.rows, work.batches) = (work.rows + rows, work.batches + 1);
        // Asking for the time takes about as long as a batch of the fastest queries.
        if !work.batches.is_multiple_of(INTERVAL) {
            return Ok(());
        }
        let now = time_of_thread();
        let latest = (now - since).as_secs_f64() / work.rows as f64;
        (work.since, work.rows) = (Some(now), 0);
        // A single batch can take very long, because it opened a large page. That doesn't happen again for the others, so it has to be as slow twice in a row. An average over
        // more batches wouldn't notice early enough if a filter keeps all of its rows in one place.
        let of_row = std::mem::replace(&mut work.of_row, latest).min(latest);
        let least = self.least.as_secs_f64();
        helpers = helpers.min((of_row * work.left as f64 / least) as usize);
        if helpers > 0 {
            let opening = match &work.opening {
                Some(opening) => opening,
                None => work.opening.insert(opening()?),
            };
            // With fewer of them, each one gets more.
            let is_worth_it = |helpers: &usize| {
                let mut end = work.parts.len();
                (0..*helpers).all(|_| {
                    let given = end - each(work.parts.len(), *helpers)..end;
                    end = given.start;
                    let rows: usize = work.parts.range(given.clone()).map(Part::rows).sum();
                    of_row * rows as f64 >= least + 2.0 * opening.seconds(work.parts[given.start].number as f64 / work.count as f64)
                })
            };
            helpers = (1..=helpers.min(work.parts.len())).rev().find(is_worth_it).unwrap_or(0);
        }
        self.give_to(helpers, work, with);
        Ok(())
    }

    fn give_to(&self, helpers: usize, work: &mut Work, with: impl Fn(VecDeque<Part>) -> Morsel) {
        let helpers = helpers.min(work.parts.len());
        let each = each(work.parts.len(), helpers);
        for _ in 0..helpers {
            let given = work.parts.split_off(work.parts.len() - each);
            work.left -= given.iter().map(Part::rows).sum::<usize>();
            (self.give)(with(given));
        }
        if helpers > 0 {
            self.given.fetch_add(helpers, Relaxed);
            self.helpers.call();
        }
    }
}

/// How many batches a thread processes before it looks at the time again.
const INTERVAL: usize = 4;

/// How long this thread has worked so far. Other programs may take time as well, but nobody can help with that.
fn time_of_thread() -> Duration {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// How many parts each helper gets, if there are at least as many. The thread itself keeps as much, together with the part that it's at.
fn each(parts: usize, helpers: usize) -> usize {
    ((parts + 1) / (helpers + 1)).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_of_stretches() {
        let numbers = |stretches: &[std::ops::Range<usize>]| -> Vec<(usize, Vec<std::ops::Range<usize>>)> {
            split(stretches.iter().cloned().map(Stretch::from).collect(), 3, 100, None).into_iter().map(|part| (part.number, part.stretches.into_iter().map(|stretch| stretch.rows).collect())).collect()
        };
        assert_eq!(numbers(&[0..250]), [(0, vec![0..100]), (1, vec![100..200]), (2, vec![200..250])]);
        assert_eq!(numbers(&[5..7, 90..100, 210..220]), [(0, vec![5..7, 90..100]), (1, vec![]), (2, vec![210..220])]);
    }

    #[test]
    fn very_large_tables() {
        assert_eq!(rows_of_part(&[122_880; 1000], 30_720), 30_720);
        assert_eq!(rows_of_part(&[1 << 46, 5], 30_720), 30_720 << 12);
        assert_eq!(rows_of_part(&vec![1; MOST_PARTS + 1], 64), 64);
    }

    #[test]
    fn everybody_gets_as_much() {
        assert_eq!([each(7, 1), each(7, 3), each(7, 7), each(3, 2), each(1, 1)], [4, 2, 1, 1, 1]);
        for (parts, helpers) in (1..50).flat_map(|parts| (1..=parts).map(move |helpers| (parts, helpers))) {
            assert!(helpers * each(parts, helpers) <= parts);
        }
    }

    #[test]
    fn opening_pages() {
        let page = |kind: PageKind<'static>, values: usize, len: usize| Page { kind, repetition: &[], values, data: &[], before: 0, after: 0, codec: Some(crate::parquet::metadata::Codec::Snappy), uncompressed_len: len, is_sampled: false };
        let codes = || PageKind::V1(Encoding::Dictionary);
        let columns = [vec![page(PageKind::Dictionary, 10, 1000), page(codes(), 60, 6000), page(codes(), 40, 4000)], vec![page(codes(), 100, 50_000)]];
        let opening = Opening::new(columns.iter().map(|pages| &pages[..]));
        let bytes = |before: f64| (opening.seconds(before) * SPEED).round();
        // The dictionary is always needed, and half of the second column.
        assert_eq!([bytes(0.0), bytes(0.5), bytes(0.6), bytes(0.7)], [1000.0, 1000.0 + 5000.0 + 25_000.0, 1000.0 + 30_000.0, 1000.0 + 1000.0 + 35_000.0]);
    }
}
