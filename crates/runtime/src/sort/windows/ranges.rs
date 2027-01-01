//! Window functions without `PARTITION BY`, such as `row_number() OVER (ORDER BY x)` or a running total over everything, if the rows don't fit into memory.
//!
//! The rows are in ranges by their order, as for `ORDER BY`. One range after the other is read, sorted, and goes to its place among all rows. So each row has the same number as if all of them were
//! there, and the kernels are the same. But only a few of the places really have memory:
//!
//! ```text
//! all rows  │first│ ... gone ... │the last ones of before│ this range │ ... not there yet ...
//! ```
//!
//! That's enough if a function only needs the first row, a few others next to its own one, and sums up to a row, see [`Windows::reach`].

use super::{Calculation, Chunk, Frames, Large, Made, Rows, Segment, group_size};
use crate::{
    Error, Result,
    limit::{QueryMemory, Reservation},
    result::Piece,
    rows::{PassingOn, Results},
    schedule::{Cancel, in_parallel},
    sort::{SortOptions, on_disk::{RangeWriter, SortOnDisk, each_range, ranges_of}, part::Sorting, with_tasks},
    text::Texts,
};
use compiler::{MOST_LEVELS, WindowState, add_records};
use std::{io, ops::Range, ptr::{NonNull, null_mut}};

/// Room for something about all rows, of which only a part has memory at any time. Until something is written there, it's zero.
struct Places<T> {
    start: NonNull<T>,
    bytes: usize,
}

// It owns the memory, and threads only change different parts of it.
unsafe impl<T> Send for Places<T> {}
unsafe impl<T> Sync for Places<T> {}

impl<T> Places<T> {
    fn new(len: usize) -> Result<Self> {
        // Kernels read some more after the end.
        let bytes = (len * size_of::<T>()).next_multiple_of(page_size()) + page_size();
        let start = map(null_mut(), bytes, 0)?;
        Ok(Places { start, bytes })
    }

    fn at(&self, number: usize) -> *mut T {
        self.start.as_ptr().wrapping_add(number)
    }

    /// Gives back the memory of all before this one, except for the first page, which has what belongs to the first row. The page with this one also stays.
    fn forget_before(&self, number: usize) -> Result<()> {
        let end = number * size_of::<T>() / page_size() * page_size();
        if end > page_size() {
            // Those that are gone already have no memory, so it doesn't matter that they're a part of this each time.
            map::<u8>(self.start.as_ptr().cast::<u8>().wrapping_add(page_size()), end - page_size(), libc::MAP_FIXED)?;
        }
        Ok(())
    }
}

impl<T> Drop for Places<T> {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.start.as_ptr().cast(), self.bytes) };
    }
}

/// Reserves addresses, which only get memory once something is written there.
fn map<T>(at: *mut u8, bytes: usize, flags: i32) -> Result<NonNull<T>> {
    let start = unsafe { libc::mmap(at.cast(), bytes, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE | flags, -1, 0) };
    if start == libc::MAP_FAILED { Err(Error::Io { name: "room for window functions".into(), source: io::Error::last_os_error() }) } else { Ok(NonNull::new(start.cast()).expect("it's never at zero")) }
}

/// How many rows a thread works on at once.
fn at_once(options: &SortOptions, words: usize) -> usize {
    options.part_size.div_ceil(words)
}

/// What's known about all rows, as far as they're there. Threads only change different ones of them.
struct Known {
    rows: Places<i64>,
    flags: Places<u8>,
    /// Starts with a record that only has zeros.
    records: Places<i64>,
    /// For each level.
    groups: Vec<Places<u64>>,
    /// How many numbers a row and a record have.
    words: usize,
    fields: usize,
}

impl Known {
    fn base(&self) -> Rows {
        Rows { first: self.rows.at(0), words: self.words }
    }

    fn record(&self, row: usize) -> *mut i64 {
        self.records.at((row + 1) * self.fields)
    }

    /// The number at this place of a group.
    fn group(&self, level: usize, number: usize) -> *mut u64 {
        self.groups[level].at(number * group_size(level, self.groups.len()))
    }

    /// At each level, how many groups start before a row, given how many there are before a later one.
    fn counts_before(&self, row: usize, later: usize, mut counts: [u64; MOST_LEVELS]) -> [u64; MOST_LEVELS] {
        for other in row..later {
            let flag = unsafe { *self.flags.at(other) };
            (0..self.groups.len()).for_each(|level| counts[level] -= (flag >> level & 1) as u64);
        }
        counts
    }

    /// How much memory so many rows take.
    fn bytes_of(&self, rows: usize) -> usize {
        let of_groups: usize = (1..self.groups.len()).map(|level| group_size(level, self.groups.len())).sum();
        rows * ((self.words + self.fields + of_groups) * 8 + 1)
    }
}

/// All rows, one range after the other.
struct Ranges<'s, 'a, 'q> {
    calculation: &'s Calculation<'a, 'q>,
    options: &'s SortOptions,
    threads: usize,
    cancel: &'s Cancel,
    /// How many there are, how many were read so far, and how many of these are in the result.
    all: usize,
    read: usize,
    done: usize,
    /// The first one that still has memory, apart from the very first one.
    kept_from: usize,
    known: Known,
    /// What's known about all rows that were read: how many groups there are, and what the records add up to.
    counts: [u64; MOST_LEVELS],
    sums: Vec<i64>,
    /// The strings of the first row, and of those that are still needed of the ranges before.
    of_first: Texts<'a>,
    of_last: Texts<'a>,
    reservation: Reservation<'a>,
    passing_on: PassingOn<'s, 'a>,
}

/// The result of all rows, in several parts, and their texts. It's empty if the rows [go somewhere else](Results::windows_to). Each thread's rows have to be in its writer.
pub fn windows_in_ranges<'a>(calculation: &Calculation<'a, '_>, on_disk: &SortOnDisk<'a>, writers: Vec<RangeWriter<'_, 'a>>, cancel: &Cancel) -> Result<(Vec<Vec<i64>>, Vec<Texts<'a>>)> {
    let Calculation { shared, windows, partition, fields, .. } = calculation;
    let (shared, words): (&Results, usize) = (shared, partition.order.words);
    let Some((splitters, parts)) = ranges_of(on_disk, writers, "rows for window functions", cancel) else { return Ok((vec![], vec![])) };
    let (all, memory): (usize, &QueryMemory) = (parts.iter().map(|part| part.bytes().0).sum::<usize>() / 8 / words, shared.memory);
    let levels = calculation.levels();
    let mut ranges = Ranges {
        calculation,
        options: &on_disk.rows.options.sort,
        threads: on_disk.rows.options.threads,
        cancel,
        all,
        read: 0,
        done: 0,
        kept_from: 0,
        known: Known {
            rows: Places::new(all * words)?,
            flags: Places::new(all)?,
            records: Places::new((all + 1) * fields)?,
            groups: (0..levels).map(|level| Places::new((all + 1) * group_size(level, levels))).collect::<Result<_>>()?,
            words,
            fields: *fields,
        },
        counts: [0; MOST_LEVELS],
        sums: vec![0; *fields],
        of_first: Texts::new(memory),
        of_last: Texts::new(memory),
        reservation: memory.nothing(),
        passing_on: PassingOn::new(shared, shared.windows_to, cancel),
    };
    // If nothing depends on which rows have the same place, these don't have to be there at the same time.
    let in_blocks = windows.levels.len() == 1;
    // What was read, a copy while it's sorted, everything that's known about these rows, and the result.
    let for_each = ranges.known.bytes_of(1) + shared.query.width * 8;
    let needs = |of_rows: usize, bytes: usize| bytes + of_rows + of_rows / 8 / words * for_each;
    each_range(on_disk, splitters, parts, 1, (in_blocks, &needs), &mut |rows| ranges.add(rows), cancel)?;
    Ok(ranges.passing_on.finish())
}

impl<'a> Ranges<'_, 'a, '_> {
    /// The next rows, which aren't sorted yet. All of them come after those before, and no other ones have the same place as any of these. Strings are right after their rows.
    fn add(&mut self, rows: Vec<Chunk<'a>>) -> Result<()> {
        let (calculation, options, threads, cancel) = (self.calculation, self.options, self.threads, self.cancel);
        let (order, words) = (calculation.partition.order, self.known.words);
        let range = self.read..self.read + rows.iter().map(|rows| rows.numbers.len()).sum::<usize>() / words;
        self.reservation.grow_to(self.known.bytes_of(range.end - self.kept_from))?;
        let (place, mut kept) = (self.known.base().from(range.start), vec![]);
        let keep = (!order.strings.is_empty()).then_some(&mut kept);
        with_tasks(calculation.shared, order, options, (rows, keep), threads, cancel, |tasks| {
            in_parallel(threads.min(tasks.len()), tasks.into_iter(), cancel, || Ok((Sorting::new(order, options, calculation.shared.memory), vec![])), |(sorting, gathered), task| {
                sorting.run(task, &|_, _| true, &mut |start, sorted| {
                    super::put(sorted, place.from(start), gathered);
                    Ok(())
                })
            })
        })?;
        self.read = range.end;
        if range.start == 0 {
            self.keep_texts_of_first()?;
        }
        let segments = self.look_at(range)?;
        self.pass_on(&segments)?;
        self.forget()
    }

    /// Finds the groups of new rows, and adds them up. Returns what's known before each segment.
    fn look_at(&mut self, range: Range<usize>) -> Result<Vec<Segment>> {
        let (calculation, known, threads, cancel) = (self.calculation, &self.known, self.threads, self.cancel);
        let rows = known.base();
        let size = at_once(self.options, rows.words);
        let tasks: Vec<Range<usize>> = range.clone().step_by(size).map(|start| start..range.end.min(start + size)).collect();
        let found = in_parallel(threads.min(tasks.len()), tasks.into_iter(), cancel, || Ok(vec![]), |found, range| {
            let (mut groups, mut sums) = (vec![], vec![0; calculation.fields]);
            let counts = unsafe { calculation.find_groups(rows, range.clone(), range.start == 0, known.flags.at(0), &mut groups) };
            unsafe {
                calculation.records(rows, range.clone(), known.record(range.start))?;
                calculation.add_up(known.record(range.start), range.clone(), known.flags.at(0), &mut sums, false);
            }
            found.push(Segment { rows: range, groups, counts, lists: vec![], sums, blocks: vec![] });
            Ok(())
        })?;
        let mut segments: Vec<Segment> = found.into_iter().flatten().collect();
        segments.sort_by_key(|segment| segment.rows.start);
        for segment in &mut segments {
            Large::count_from(&mut segment.groups, &self.counts);
            for (level, groups) in segment.groups.iter_mut().enumerate() {
                unsafe { known.group(level, self.counts[level] as usize).copy_from_nonoverlapping(groups.as_ptr(), groups.len()) };
                groups.clear();
            }
            let own = std::mem::replace(&mut segment.counts, self.counts);
            self.counts.iter_mut().zip(own).for_each(|(all, own)| *all += own);
            let before = self.sums.clone();
            // The partition only starts once, and nothing comes before that.
            add_records(&calculation.windows.fields, |_| false, &mut self.sums, &segment.sums);
            segment.sums = before;
        }
        // Where the last group ends, and the partition.
        for level in 0..known.groups.len() {
            unsafe { *known.group(level, self.counts[level] as usize) = if level == 0 { self.all } else { range.end } as u64 };
        }
        in_parallel(threads.min(segments.len()), segments.iter(), cancel, || Ok(()), |(), Segment { rows, sums, .. }| {
            unsafe { calculation.add_up(known.record(rows.start), rows.clone(), known.flags.at(0), &mut sums.clone(), true) };
            Ok(())
        })?;
        Ok(segments)
    }

    /// Makes the result of all rows for which everything is there.
    fn pass_on(&mut self, segments: &[Segment]) -> Result<()> {
        let [_, after] = self.reach();
        let end = if self.read == self.all { self.all } else { self.read.saturating_sub(after).max(self.done) };
        // If a function looks ahead, all of them start and end a bit earlier.
        let starts: Vec<usize> = segments.iter().map(|segment| segment.rows.start.saturating_sub(after).clamp(self.done, end)).collect();
        let tasks: Vec<(Range<usize>, [u64; MOST_LEVELS])> = segments.iter().enumerate().map(|(number, segment)| {
            (starts[number]..starts.get(number + 1).copied().unwrap_or(end), self.known.counts_before(starts[number], segment.rows.start, segment.counts))
        }).filter(|(rows, _)| !rows.is_empty()).collect();
        let (calculation, known) = (self.calculation, &self.known);
        let made = in_parallel(self.threads.min(tasks.len()).max(1), tasks.into_iter(), self.cancel, || Ok((Frames::default(), Made::default())), |(own, made), (rows, counts)| {
            let mut groups = [null_mut(); MOST_LEVELS];
            groups.iter_mut().zip(&known.groups).for_each(|(pointer, groups)| *pointer = groups.at(0));
            let state = WindowState { flags: known.flags.at(0), groups, counts, records: known.record(0), ..super::NO_WINDOW_STATE };
            calculation.output(0, known.base(), rows, state, &[], None, own, made)
        })?;
        let mut all = Made::default();
        made.into_iter().for_each(|(_, made)| all.append(made));
        let (chunks, pieces): (Vec<Chunk>, Vec<Piece>) = all.in_order();
        self.passing_on.add(chunks, pieces, false, self.threads)?;
        self.done = end;
        Ok(())
    }

    fn reach(&self) -> [usize; 2] {
        self.calculation.windows.reach.expect("otherwise, all rows have to be there")
    }

    /// Gives back the memory of rows that nothing needs anymore.
    fn forget(&mut self) -> Result<()> {
        if self.done == 0 {
            // They still need strings of their own.
            return self.keep_texts_of_last();
        }
        // Rows that come next can have the same place as some of before.
        let (counts, levels) = (self.known.counts_before(self.done, self.read, self.counts), self.known.groups.len());
        let first_of_group = if levels == 1 { usize::MAX } else { unsafe { *self.known.group(1, counts[1] as usize - 1) as usize } };
        // A sum can also end right before the first one that it's about.
        self.kept_from = (self.done - 1).saturating_sub(self.reach()[0] + 1).min(first_of_group).max(self.kept_from);
        let (Known { rows, flags, records, groups, words, fields }, kept_from) = (&self.known, self.kept_from);
        rows.forget_before(kept_from * words)?;
        flags.forget_before(kept_from)?;
        records.forget_before(kept_from * fields)?;
        for level in 1..levels {
            groups[level].forget_before((counts[level] as usize - 1) * group_size(level, levels))?;
        }
        self.keep_texts_of_last()?;
        self.reservation.shrink_to(self.known.bytes_of(self.read - self.kept_from));
        Ok(())
    }

    fn keep_texts_of_first(&mut self) -> Result<()> {
        let (order, words) = (self.calculation.partition.order, self.known.words);
        let first = unsafe { std::slice::from_raw_parts_mut(self.known.rows.at(0), words) };
        order.strings.iter().try_for_each(|text| unsafe { self.of_first.keep_all(first, words, *text) })
    }

    /// The memory with the strings of this range is gone after that.
    fn keep_texts_of_last(&mut self) -> Result<()> {
        let (order, words) = (self.calculation.partition.order, self.known.words);
        if order.strings.is_empty() {
            return Ok(());
        }
        let mut texts = Texts::new(self.calculation.shared.memory);
        // The very first one has its own.
        let from = self.kept_from.max(1);
        let rows = unsafe { std::slice::from_raw_parts_mut(self.known.rows.at(from * words), (self.read - from) * words) };
        order.strings.iter().try_for_each(|text| unsafe { texts.keep_all(rows, words, *text) })?;
        self.of_last = texts;
        Ok(())
    }
}

fn page_size() -> usize {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}
