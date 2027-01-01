//! Sorts rows. Each one is a large number of one or more words, whose first bits are the key. See
//! [`Order`].
//!
//! 1. If there are more rows than fit in the cache, a sample of them gives the splitters, which cut the range
//!    of keys into many parts of about the same size. Then all threads move the rows to their parts.
//! 2. Each part is sorted by one thread. If its rows aren't in order already, or in the opposite one, they
//!    are scattered by the first bits in which their keys differ, just as many as it takes to tell most rows
//!    apart. The few that are still out of place are moved one by one. If there are more, those with the same
//!    first bits are sorted on their own, by the bits after these.
//!
//! Generated code does all of the work on rows. Those with more than two words are only moved to their part.
//! From then on, it's about pairs of their first word and a pointer to them.
//!
//! If some keys are strings, pairs with the same word go on with the next bytes of their strings, see `texts.rs`.

pub mod by_hash;
mod firsts;
mod frame_values;
mod groups;
pub mod on_disk;
mod part;
mod parts;
mod ranks;
mod text_groups;
mod texts;
mod windows;

use crate::{
    Result,
    kernels::sorter,
    rows::{Chunk, Results},
    schedule::{Cancel, Stop, in_order, in_parallel},
    sink::{BATCH, GroupKernel, NO_STATE},
};
use compiler::{GroupState, Order, Place, SortState, Sorter};
pub use firsts::firsts;
pub use ranks::{Quantiles, ranks};
pub use text_groups::text_groups;
pub use windows::{Calculation, windows, windows_in_parts};
use part::{Sorted, Sorting};
use parts::{Part, split};
use std::{ops::Range, ptr::{null, null_mut}, sync::atomic::{AtomicUsize, Ordering::Relaxed}};

/// How rows are sorted. Anything but the default is only for tests and experiments.
#[derive(Clone, Debug)]
pub struct SortOptions {
    /// The size of a part, in 64-bit numbers. Sorting it needs as much again.
    pub part_size: usize,
    /// The most bits of a digit.
    pub digit_bits: usize,
    /// How far rows can be moved one by one, in total and per 100 rows, before it looks at more bits instead.
    pub moves: usize,
    /// How many bytes a thread copies at once, if a text is put together from large pieces.
    pub large_texts: usize,
    /// If a range that was on disk needs more bytes than this, it's split again. It always is if there's too little memory.
    pub largest_range: usize,
}

impl Default for SortOptions {
    fn default() -> Self {
        SortOptions { part_size: 1 << 16, digit_bits: 10, moves: 50, large_texts: 1 << 20, largest_range: usize::MAX }
    }
}

/// Rows that are next to each other in the result.
struct Task<'r> {
    /// Where they start among all sorted rows.
    start: usize,
    rows: &'r mut [i64],
    known: Known,
    /// All rows are the same before this place in the key.
    place: Place,
}

/// What's known about the order of some rows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Known {
    Nothing,
    /// All of them have the same key.
    Constant,
    /// They are sorted already.
    Sorted,
    /// In the opposite order.
    Reversed,
}

/// Whether some of these rows are in the range.
fn overlap(range: &Range<usize>, start: usize, count: usize) -> bool {
    count > 0 && start < range.end && start + count > range.start
}

/// The result, in several parts. It's empty if the rows [go to a file](Results::sorted_to).
pub fn sort<'a>(shared: &Results<'a>, order: &Order, options: &SortOptions, chunks: Vec<Chunk<'a>>, threads: usize, cancel: &Cancel) -> Result<Vec<Vec<i64>>> {
    let count = chunks.iter().map(|chunk| chunk.numbers.len()).sum::<usize>() / order.words;
    let end = shared.query.limit.map_or(count, |limit| limit.saturating_add(shared.query.offset).min(count));
    let wanted = shared.query.offset.min(end)..end;
    if wanted.is_empty() {
        return Ok(vec![]);
    }
    let parts = AtomicUsize::new(0);
    let to = if shared.sorted_to.is_some() { To::File(&parts) } else { To::Result };
    let done = sort_rows(shared, order, options, (chunks, None), threads, cancel, (&wanted, 0), to)?;
    Ok(done.into_iter().map(|(_, chunk)| chunk.into_numbers()).collect())
}

/// Where sorted rows go.
enum To<'t, 'a> {
    /// They're returned, with their places.
    Result,
    /// To the [file](Results::sorted_to), where so many parts went before.
    File(&'t AtomicUsize),
    /// Here, one part after the other. That's only for a single thread.
    Next(&'t mut dyn FnMut(Chunk<'a>) -> Result<()>),
}

/// Sorts rows that come after `before` others, and makes those that are `wanted` of all rows. See [`with_tasks`] for `chunks`.
#[allow(clippy::too_many_arguments)]
fn sort_rows<'a>(
    shared: &Results<'a>,
    order: &Order,
    options: &SortOptions,
    chunks: (Vec<Chunk<'a>>, Option<&mut Vec<Chunk<'a>>>),
    threads: usize,
    cancel: &Cancel,
    (wanted, before): (&Range<usize>, usize),
    to: To<'_, 'a>,
) -> Result<Vec<(usize, Chunk<'a>)>> {
    let words = order.words;
    let wanted = wanted.start.saturating_sub(before)..wanted.end.saturating_sub(before);
    let kernel = GroupKernel::new(&order.output);
    let mut done = with_tasks(shared, order, options, chunks, threads, cancel, |mut tasks| {
        tasks.retain(|task| overlap(&wanted, task.start, task.rows.len() / words));
        let threads = threads.min(tasks.len());
        let make = |start: usize, sorted: Sorted| output(shared, &kernel, sorted, words, wanted.start.saturating_sub(start)..wanted.end - start);
        if let To::Next(take) = to {
            tasks.sort_unstable_by_key(|task| task.start);
            let mut sorting = Sorting::new(order, options, shared.memory);
            let is_wanted = |start: usize, rows: usize| overlap(&wanted, start, rows);
            tasks.into_iter().try_for_each(|task| sorting.run(task, &is_wanted, &mut |start, sorted| take(make(start, sorted)?)))?;
            return Ok(vec![]);
        }
        if let To::File(parts) = to {
            let to = shared.sorted_to.expect("there's a file");
            // Each part waits for those before it, so that there are never many of them in memory.
            tasks.sort_unstable_by_key(|task| task.start);
            let first = parts.fetch_add(tasks.len(), Relaxed);
            let start = || Ok((Sorting::new(order, options, shared.memory), to.writer(Stop::new(cancel), false)));
            in_order(threads, tasks.into_iter().enumerate(), cancel, start, |(sorting, writer), (number, task)| {
                writer.start_part(first + number);
                sorting.run(task, &|start, rows| overlap(&wanted, start, rows), &mut |start, sorted| {
                    unsafe { writer.add(&make(start, sorted)?.numbers, shared.query.width, &shared.query.columns, false) }
                })?;
                writer.end_part()
            })?;
            return Ok(vec![]);
        }
        let start = || Ok((Sorting::new(order, options, shared.memory), vec![]));
        let done = in_parallel(threads, tasks.into_iter(), cancel, start, |(sorting, done), task| {
            sorting.run(task, &|start, rows| overlap(&wanted, start, rows), &mut |start, sorted| {
                done.push((start, make(start, sorted)?));
                Ok(())
            })
        })?;
        Ok(done.into_iter().flat_map(|(_, done)| done).collect::<Vec<(usize, Chunk)>>())
    })?;
    done.sort_unstable_by_key(|(start, _)| *start);
    Ok(done)
}

/// Splits rows into parts that can be sorted on their own, unless they are that already. `run` gets these, with the largest ones first. The chunks are gone as soon as possible, unless
/// there's somewhere to keep them.
fn with_tasks<'a, T>(
    shared: &Results,
    order: &Order,
    options: &SortOptions,
    (mut chunks, keep): (Vec<Chunk<'a>>, Option<&mut Vec<Chunk<'a>>>),
    threads: usize,
    cancel: &Cancel,
    run: impl FnOnce(Vec<Task>) -> Result<T>,
) -> Result<T> {
    let words = order.words;
    let piece_size = options.part_size.next_multiple_of(words);
    let mut pieces: Vec<&mut [i64]> = chunks.iter_mut().flat_map(|chunk| chunk.pieces(piece_size)).collect();
    // If the table is in this order already, or in the opposite one, then so are the parts.
    if order.texts.is_empty() {
        pieces.sort_unstable_by_key(|piece| piece[0] as u64);
    } else {
        pieces.sort_unstable_by(|a, b| unsafe { order.compare(Place::START, a, b) });
    }
    let known = if_apart(&pieces.iter().map(|piece| &**piece).collect::<Vec<_>>(), order, threads, cancel)?;
    let largest_first = |mut tasks: Vec<Task>| {
        tasks.sort_by_key(|task| std::cmp::Reverse(task.rows.len()));
        run(tasks)
    };
    let done = if let Some(known) = known {
        let mut start = 0;
        largest_first(pieces.into_iter().zip(known).map(|(rows, known)| {
            start += rows.len() / words;
            Task { start: start - rows.len() / words, rows, known, place: Place::START }
        }).collect())?
    } else {
        let pieces: Vec<&[i64]> = pieces.into_iter().map(|piece| &*piece).collect();
        let (mut all, parts) = split(&pieces, order, Place::START, options, shared.memory, threads, cancel)?;
        if keep.is_none() {
            chunks.clear();
        }
        largest_first(tasks(0, &mut all.numbers, words, parts).flat_map(|task| task.divide(piece_size, words)).collect())?
    };
    if let Some(keep) = keep {
        keep.append(&mut chunks);
    }
    Ok(done)
}

/// If all keys of a piece come before those of the next one, so that they can be sorted on their own, this is what's known about each of them.
fn if_apart(pieces: &[&[i64]], order: &Order, threads: usize, cancel: &Cancel) -> Result<Option<Vec<Known>>> {
    if order.texts.is_empty() {
        return Ok(are_apart(pieces, order, threads, cancel)?.then(|| vec![Known::Nothing; pieces.len()]));
    }
    texts::if_apart(pieces, order, threads, cancel)
}

/// The same if there's no text.
fn are_apart(pieces: &[&[i64]], order: &Order, threads: usize, cancel: &Cancel) -> Result<bool> {
    let words = order.words;
    let ignored = 64 - order.key_bits.min(64);
    // Rows with the same first word are only the same if there are no other words to compare.
    let has_whole_key = order.key_bits <= 64;
    let are_apart = |ranges: &[(u64, u64)]| {
        ranges.windows(2).all(|pair| {
            let (last, first) = (pair[0].1 >> ignored, pair[1].0 >> ignored);
            last < first || last == first && has_whole_key
        })
    };
    // For most tables, some of the rows are enough to see that they overlap.
    let some_rows = |piece: &&[i64]| {
        let last = piece.len() / words - 1;
        let words = (0..=SOME_ROWS).map(|i| piece[last * i / SOME_ROWS * words] as u64);
        words.fold((u64::MAX, 0), |(least, largest), word| (least.min(word), largest.max(word)))
    };
    if !are_apart(&pieces.iter().map(some_rows).collect::<Vec<_>>()) {
        return Ok(false);
    }
    let ranges = in_parallel(threads, pieces.iter().enumerate(), cancel, || Ok(vec![]), |ranges, (number, piece)| {
        let mut state = NO_SORT_STATE;
        unsafe { run(Sorter::Inspect { words }, piece, words, &mut state) };
        ranges.push((number, (state.least, state.largest)));
        Ok(())
    })?;
    let mut ranges = ranges.concat();
    ranges.sort_unstable();
    Ok(are_apart(&ranges.into_iter().map(|(_, range)| range).collect::<Vec<_>>()))
}

const SOME_ROWS: usize = 8;

/// Makes a task for each part.
fn tasks(mut start: usize, mut rest: &mut [i64], words: usize, parts: Vec<Part>) -> impl Iterator<Item = Task<'_>> {
    parts.into_iter().map(move |Part { size, known, place }| {
        let (rows, after) = std::mem::take(&mut rest).split_at_mut(size);
        rest = after;
        start += size / words;
        Task { start: start - size / words, rows, known, place }
    })
}

impl<'r> Task<'r> {
    /// If the order of the rows doesn't matter, several threads can take some of them.
    fn divide(self, most: usize, words: usize) -> impl Iterator<Item = Task<'r>> {
        let Task { start, rows, known, place } = self;
        let most = if known == Known::Constant { most } else { rows.len().max(1) };
        rows.chunks_mut(most).enumerate().map(move |(i, rows)| Task { start: start + i * most / words, rows, known, place })
    }
}

/// Turns a range of the rows into rows of the result. It may end after them.
fn output<'a>(shared: &Results<'a>, kernel: &GroupKernel, sorted: Sorted, words: usize, wanted: Range<usize>) -> Result<Chunk<'a>> {
    let width = shared.query.width;
    let (rows, size) = match sorted {
        Sorted::Rows(rows) => (rows, words),
        Sorted::Pairs(pairs) => (pairs, 2),
    };
    let rows = &rows[wanted.start * size..rows.len().min(wanted.end.saturating_mul(size))];
    let mut chunk = Chunk::new(rows.len() / size * width, shared.memory)?;
    for rows in rows.chunks(BATCH * size) {
        let end = unsafe { chunk.numbers.as_mut_ptr().add(chunk.numbers.len()) };
        let mut state = GroupState { output: end, ..NO_STATE };
        unsafe { kernel.run(rows.as_ptr().cast(), rows.len() / size, &mut state)? };
        unsafe { chunk.numbers.set_len(chunk.numbers.len() + rows.len() / size * width) };
    }
    Ok(chunk)
}

pub const NO_SORT_STATE: SortState = SortState {
    splitters: null_mut(),
    ranges: null_mut(),
    parts: null_mut(),
    counts: null_mut(),
    ends: null_mut(),
    output: null_mut(),
    ignored: 0,
    least: u64::MAX,
    largest: 0,
    groups: null_mut(),
    previous: 0,
    smaller: 0,
    larger: 0,
    digit_word: 0,
    base: 0,
    shifts: [0; 2],
    mask: 0,
    moves: 0,
    text: 0,
    depth: 0,
    flip: 0,
    root: null(),
    known: null_mut(),
    copies: null_mut(),
    copies_end: null_mut(),
};

/// # Safety
/// The kernel must be able to access everything that it needs for these rows, see [`SortState`].
unsafe fn run(kernel: Sorter, rows: &[i64], words: usize, state: &mut SortState) -> u64 {
    unsafe { sorter(kernel)(rows.as_ptr().cast(), rows.len() / words, state) }
}

// ---- Rows as numbers ----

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
    fn first<const WORDS: usize>(numbers: &mut [i64], rows: usize) {
        let numbers = unsafe { std::slice::from_raw_parts_mut(numbers.as_mut_ptr().cast::<[u64; WORDS]>(), numbers.len() / WORDS) };
        numbers.select_nth_unstable(rows - 1);
    }
    match order.words {
        1 => first::<1>(numbers, rows),
        2 => first::<2>(numbers, rows),
        words => {
            fn unsigned(row: &[i64]) -> impl Iterator<Item = u64> {
                row.iter().map(|word| *word as u64)
            }
            let mut sorted: Vec<&[i64]> = numbers.chunks_exact(words).collect();
            if order.texts.is_empty() {
                sorted.select_nth_unstable_by(rows - 1, |a, b| unsigned(a).cmp(unsigned(b)));
            } else {
                sorted.select_nth_unstable_by(rows - 1, |a, b| unsafe { order.compare(Place::START, a, b) });
            }
            let best = sorted[..rows].concat();
            numbers[..best.len()].copy_from_slice(&best);
        }
    }
    numbers.truncate(rows * order.words);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_large_numbers() {
        assert_eq!(key(&[-1, -1, 5], 64), [u64::MAX]);
        assert_eq!(key(&[-1, -1, 5], 67), [u64::MAX, 7 << 61]);
        let before = |mut number: [u64; 3]| decrement(&mut number).then_some(number);
        assert_eq!(before([3, 2, 1]), Some([3, 2, 0]));
        assert_eq!(before([3, 0, 0]), Some([2, u64::MAX, u64::MAX]));
        assert_eq!(before([0, 0, 0]), None);
    }
}
