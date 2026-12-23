//! Sorts rows. Each one is a large number of one or more words, whose first bits are the key. See
//! [`Order`].
//!
//! 1. If there are more rows than fit in the cache, a sample of them gives the splitters, which cut the range
//!    of keys into many parts of about the same size. Then all threads move the rows to their parts.
//! 2. Each part is sorted by one thread. If its rows aren't in order already, or in the opposite one, they
//!    are scattered by the first bits in which their keys differ, just as many as it takes to tell most rows
//!    apart. The few that are still out of place are moved one by one.
//!
//! Generated code does all of the work on rows. Those with more than two words are only moved to their part.
//! From then on, it's about pairs of their first word and a pointer to them.

use crate::{
    Result,
    kernels::sorter,
    limit::QueryMemory,
    rows::{Chunk, Results},
    schedule::{Cancel, Stop, run_workers},
    sink::{BATCH, GroupKernel, NO_STATE, check},
};
use compiler::{GroupState, MOST_WORDS_TO_MOVE, Order, SortState, Sorter};
use std::{ops::Range, ptr::null_mut, sync::Mutex};

/// How rows are sorted. Anything but the default is only for tests and experiments.
#[derive(Clone, Debug)]
pub struct SortOptions {
    /// The size of a part, in 64-bit numbers. Sorting it needs as much again.
    pub part_size: usize,
    /// The most bits of a digit.
    pub digit_bits: usize,
    /// How far rows can be moved one by one, on average, before a part is sorted by all bits of the key.
    pub moves: usize,
}

impl Default for SortOptions {
    fn default() -> Self {
        SortOptions { part_size: 1 << 15, digit_bits: 10, moves: 8 }
    }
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
pub fn select(numbers: &mut Vec<i64>, words: usize, rows: usize) {
    fn first<const WORDS: usize>(numbers: &mut [i64], rows: usize) {
        let numbers = unsafe { std::slice::from_raw_parts_mut(numbers.as_mut_ptr().cast::<[u64; WORDS]>(), numbers.len() / WORDS) };
        numbers.select_nth_unstable(rows - 1);
    }
    match words {
        1 => first::<1>(numbers, rows),
        2 => first::<2>(numbers, rows),
        _ => {
            let unsigned = |row: &[i64]| row.iter().map(|word| *word as u64).collect::<Vec<_>>();
            let mut sorted: Vec<&[i64]> = numbers.chunks_exact(words).collect();
            sorted.select_nth_unstable_by_key(rows - 1, |row| unsigned(row));
            let best = sorted[..rows].concat();
            numbers[..best.len()].copy_from_slice(&best);
        }
    }
    numbers.truncate(rows * words);
}

const NO_SORT_STATE: SortState = SortState {
    splitters: null_mut(),
    parts: null_mut(),
    counts: null_mut(),
    ends: null_mut(),
    output: null_mut(),
    ignored: 0,
    least: u64::MAX,
    largest: 0,
    previous: 0,
    smaller: 0,
    larger: 0,
    digit_word: 0,
    base: 0,
    shifts: [0; 2],
    mask: 0,
    moves: 0,
};

/// # Safety
/// The kernel must be able to access everything that it needs for these rows, see [`SortState`].
unsafe fn run(kernel: Sorter, rows: &[i64], words: usize, state: &mut SortState) -> u64 {
    unsafe { sorter(kernel)(rows.as_ptr().cast(), rows.len() / words, state) }
}

// ---- Moving rows to their parts ----

/// Cuts the range of all rows into parts.
struct Splitters {
    /// The first two words of rows, or 0 in place of the second one. In order, and one less than there are parts.
    all: Vec<u128>,
    /// How many words of a row are compared with them.
    compared: usize,
    /// The number of parts is 2 to the power of this.
    levels: usize,
    /// All of them as generated code needs them, see [`SortState::splitters`].
    tree: Vec<u64>,
}

/// With more parts, there are too many places to write to at once.
const MOST_LEVELS: usize = 10;
/// How many rows to look at for each part.
const SAMPLES: usize = 16;

impl Splitters {
    /// For about this many parts of similar size.
    fn new(pieces: &[&[i64]], words: usize, parts: usize) -> Self {
        let levels = (parts.next_power_of_two().ilog2() as usize).clamp(1, MOST_LEVELS);
        let mut samples = sample(pieces, words, SAMPLES << levels);
        samples.sort_unstable();
        // Rows that are the same can't be told apart, so if there are many of them, they get a part of their own.
        let unit = if words == 1 { 1 << 64 } else { 1 };
        let mut all: Vec<u128> = vec![];
        for part in 1..1 << levels {
            let splitter = samples[part * SAMPLES];
            all.push(match all.last() {
                Some(last) if *last >= splitter => splitter.saturating_add(unit).max(*last),
                _ => splitter,
            });
        }
        // The first word is enough if it tells all parts apart.
        let compared = if all.windows(2).all(|pair| pair[0] >> 64 < pair[1] >> 64) { 1 } else { words.min(2) };
        let mut tree = vec![0; compared << levels];
        plant(&all, 1, compared, &mut tree);
        Splitters { all, compared, levels, tree }
    }

    /// Whether all rows of a part are the same, as far as they are compared.
    fn is_constant(&self, part: usize) -> bool {
        let shift = if self.compared == 1 { 64 } else { 0 };
        let (Some(first), Some(end)) = (part.checked_sub(1).map(|i| self.all[i] >> shift), self.all.get(part)) else { return false };
        first + 1 == end >> shift
    }
}

/// The first words of random rows.
fn sample(pieces: &[&[i64]], words: usize, count: usize) -> Vec<u128> {
    let rows: usize = pieces.iter().map(|piece| piece.len() / words).sum();
    let mut samples = Vec::with_capacity(count);
    let (mut piece, mut start) = (0, 0);
    for i in 0..count {
        // One in each of as many ranges of the same size.
        let random = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let random = (random ^ random >> 32).wrapping_mul(0x94d0_49bb_1331_11eb) >> 32;
        let position = (((i as u128) << 32) + random as u128) * rows as u128 / count as u128;
        let row = (position >> 32) as usize;
        while row - start >= pieces[piece].len() / words {
            start += pieces[piece].len() / words;
            piece += 1;
        }
        let row = &pieces[piece][(row - start) * words..][..words];
        samples.push((row[0] as u64 as u128) << 64 | row.get(1).map_or(0, |word| *word as u64 as u128));
    }
    samples
}

/// Stores the middle splitter at a position of the tree, and the ones on both sides below that.
fn plant(splitters: &[u128], at: usize, compared: usize, tree: &mut [u64]) {
    if splitters.is_empty() {
        return;
    }
    let middle = splitters.len() / 2;
    let words = [(splitters[middle] >> 64) as u64, splitters[middle] as u64];
    tree[at * compared..][..compared].copy_from_slice(&words[..compared]);
    plant(&splitters[..middle], 2 * at, compared, tree);
    plant(&splitters[middle + 1..], 2 * at + 1, compared, tree);
}

/// Which parts the rows of a piece belong to.
struct Assigned {
    /// See [`SortState::parts`] and [`SortState::counts`].
    parts: Vec<u16>,
    counts: Vec<u32>,
}

impl Assigned {
    fn new(rows: &[i64], words: usize, splitters: &Splitters) -> Self {
        let &Splitters { compared, levels, ref tree, .. } = splitters;
        let mut assigned = Assigned { parts: Vec::with_capacity(rows.len() / words), counts: vec![0; 2 << levels] };
        let (parts, counts) = (assigned.parts.as_mut_ptr(), assigned.counts.as_mut_ptr());
        let mut state = SortState { splitters: tree.as_ptr(), parts, counts, ..NO_SORT_STATE };
        unsafe {
            run(Sorter::Assign { words, compared, levels }, rows, words, &mut state);
            assigned.parts.set_len(rows.len() / words);
        }
        assigned
    }

    /// Moves the rows, given where the first one of each part goes.
    ///
    /// # Safety
    /// There has to be room for all rows of the piece in each part.
    unsafe fn distribute(&mut self, rows: &[i64], words: usize, output: *mut i64, places: &[usize]) {
        // See `SortState::ends`.
        let mut ends = vec![null_mut(); places.len()];
        ends.extend(places.iter().map(|place| unsafe { output.add(*place).cast::<u64>() }));
        let mut state = SortState { parts: self.parts.as_mut_ptr(), ends: ends.as_mut_ptr(), ..NO_SORT_STATE };
        unsafe { run(Sorter::Distribute { words }, rows, words, &mut state) };
    }
}

/// Where the rows of each piece go in each part, and the range of each part. All of it counts numbers, not
/// rows. The parts come one after the other, and so do the pieces within a part.
fn places(assigned: &[Assigned], words: usize) -> (Vec<Vec<usize>>, Vec<Range<usize>>) {
    let parts = assigned[0].counts.len() / 2;
    let mut places = vec![Vec::with_capacity(parts); assigned.len()];
    let (mut ranges, mut end) = (Vec::with_capacity(parts), 0);
    for part in 0..parts {
        let start = end;
        for (piece, places) in assigned.iter().zip(&mut places) {
            places.push(end);
            end += piece.counts[parts + part] as usize * words;
        }
        ranges.push(start..end);
    }
    (places, ranges)
}

// ---- Sorting a part ----

/// What a thread needs for sorting parts.
struct Sorting<'a> {
    order: &'a Order,
    options: &'a SortOptions,
    memory: &'a QueryMemory,
    counts: Vec<u32>,
    ends: Vec<*mut u64>,
    /// As large as the largest part so far.
    scratch: Option<Chunk<'a>>,
}

// The pointers are only used during a call of a kernel.
unsafe impl Send for Sorting<'_> {}

/// Rows in the right order.
enum Sorted<'r> {
    Rows(&'r [i64]),
    /// Pairs of a word and a pointer to the row.
    Pairs(&'r [i64]),
}

/// Up to this many rows are sorted by moving them one by one.
const FEW_ROWS: usize = 32;
/// A part is split again if it's this many times larger than it should be.
const TOO_LARGE: usize = 4;

impl<'a> Sorting<'a> {
    fn new(order: &'a Order, options: &'a SortOptions, memory: &'a QueryMemory) -> Self {
        let digits = 1 << options.digit_bits;
        Sorting { order, options, memory, counts: vec![0; 2 * digits], ends: vec![null_mut(); digits], scratch: None }
    }

    /// Sorts the rows of a task, and passes on all that are wanted, in one or more pieces.
    fn run(&mut self, task: Task, wanted: &Range<usize>, done: &mut dyn FnMut(usize, Sorted) -> Result<()>) -> Result<()> {
        let Task { start, rows, is_constant } = task;
        let words = self.order.words;
        if !overlap(wanted, start, rows.len() / words) {
            return Ok(());
        }
        if is_constant && words <= MOST_WORDS_TO_MOVE {
            return done(start, Sorted::Rows(rows));
        }
        if !is_constant && rows.len() > TOO_LARGE * self.options.part_size {
            let (mut all, parts) = split(&[rows], self.order, self.options, self.memory, 1, &Cancel::new())?;
            // Unless they can't be told apart by the words that splitters look at.
            if parts.iter().all(|(size, _)| *size < rows.len()) {
                return tasks(start, &mut all.numbers, words, parts).try_for_each(|task| self.run(task, wanted, done));
            }
        }

        let pairs = words > MOST_WORDS_TO_MOVE;
        let size = if pairs { rows.len() / words * 4 } else { rows.len() };
        if self.scratch.as_ref().is_none_or(|scratch| scratch.numbers.capacity() < size) {
            self.scratch = None;
            self.scratch = Some(Chunk::new(size, self.memory)?);
        }
        let mut scratch = self.scratch.take().expect("it was just made");
        let free = unsafe { std::slice::from_raw_parts_mut(scratch.numbers.as_mut_ptr(), size) };
        let sorted = if pairs {
            let (pairs, other) = free.split_at_mut(size / 2);
            let mut state = SortState { output: pairs.as_mut_ptr().cast(), ..NO_SORT_STATE };
            unsafe { run(Sorter::Refer { words }, rows, words, &mut state) };
            Sorted::Pairs(self.sort_pairs(pairs, other, 0))
        } else {
            let compared = self.order.key_bits.div_ceil(64);
            let ignored = compared * 64 - self.order.key_bits;
            Sorted::Rows(self.sort_by_digits(rows, free, words, compared, ignored))
        };
        let result = done(start, sorted);
        self.scratch = Some(scratch);
        result
    }

    /// Sorts pairs by a word of their rows, which has to be the first one of the pair, and those where it's the
    /// same by the next words. The result is in one of the two slices.
    fn sort_pairs<'r>(&mut self, pairs: &'r mut [i64], other: &'r mut [i64], word: usize) -> &'r [i64] {
        let last = self.order.key_bits.div_ceil(64) - 1;
        let ignored = if word == last { (last + 1) * 64 - self.order.key_bits } else { 0 };
        let start = pairs.as_ptr();
        let is_in_place = self.sort_by_digits(pairs, other, 2, 1, ignored).as_ptr() == start;
        let (sorted, other) = if is_in_place { (pairs, other) } else { (other, pairs) };
        if word == last {
            return sorted;
        }
        let mut start = 0;
        while start < sorted.len() {
            let same = sorted[start..].chunks_exact(2).take_while(|pair| pair[0] == sorted[start]).count() * 2;
            if same > 2 {
                let (rows, other) = (&mut sorted[start..start + same], &mut other[start..start + same]);
                for pair in rows.chunks_exact_mut(2) {
                    pair[0] = unsafe { *(pair[1] as *const i64).add(word + 1) };
                }
                let first = rows.as_ptr();
                if self.sort_pairs(rows, other, word + 1).as_ptr() != first {
                    rows.copy_from_slice(other);
                }
            }
            start += same;
        }
        sorted
    }

    /// Sorts rows of one or two words by the first ones of these, without the last bits of the last one that is
    /// compared. The result is in one of the two slices.
    fn sort_by_digits<'r>(&mut self, rows: &'r mut [i64], other: &'r mut [i64], words: usize, compared: usize, ignored: usize) -> &'r [i64] {
        let count = rows.len() / words;
        let insert = |rows: &mut [i64], moves| {
            let mut state = SortState { ignored: ignored as u64, output: rows.as_mut_ptr().cast(), moves, ..NO_SORT_STATE };
            unsafe { run(Sorter::Insert { words, compared }, rows, words, &mut state) == 0 }
        };
        if count <= FEW_ROWS {
            insert(rows, u64::MAX);
            return rows;
        }

        // For now, it's only about the first word.
        let (is_all, first_ignored) = if compared == 1 { (true, ignored) } else { (false, 0) };
        let mut found = SortState { ignored: first_ignored as u64, previous: rows[0] as u64 >> first_ignored, ..NO_SORT_STATE };
        unsafe { run(Sorter::Inspect { words }, rows, words, &mut found) };
        // If there are more words, neighbors that are the same could still be out of order.
        if is_all || found.smaller + found.larger + 1 == count as u64 {
            if found.smaller == 0 {
                return rows;
            }
            if found.larger == 0 {
                rows.chunks_exact(words).zip(other.rchunks_exact_mut(words)).for_each(|(row, to)| to.copy_from_slice(row));
                return other;
            }
        }

        // Only the last bits of the first word differ.
        let (least, largest) = (found.least >> first_ignored, found.largest >> first_ignored);
        let bits = 64 - (largest - least).leading_zeros() as usize;
        let digit_bits = (count.ilog2() as usize / 2 + 2).min(self.options.digit_bits);
        let start = first_ignored + bits.saturating_sub(2 * digit_bits);
        let digits = SortState { base: least << first_ignored, mask: (1 << digit_bits) - 1, ..NO_SORT_STATE };
        let shifts = [start as u64, (start + digit_bits) as u64];
        let (mut from, mut to) = (rows, other);
        self.count(from, words, SortState { shifts, ..digits.clone() });
        for (number, shift) in shifts.into_iter().enumerate().take(bits.div_ceil(digit_bits).min(2)) {
            self.scatter(from, to, words, number, SortState { shifts: [shift, 0], ..digits.clone() });
            (from, to) = (to, from);
        }
        if is_all && start == ignored || insert(from, (count * self.options.moves) as u64) {
            return from;
        }

        // Many rows only differ in later bits, so it takes all of them.
        for word in (0..compared).rev() {
            let ignored = if word + 1 == compared { ignored } else { 0 };
            for shift in (ignored..64).step_by(digit_bits) {
                let digits = SortState { base: 0, digit_word: word as u64, shifts: [shift as u64, 63], ..digits.clone() };
                self.count(&from[word..], words, digits.clone());
                if !self.counts[..1 << digit_bits].contains(&(count as u32)) {
                    self.scatter(from, to, words, 0, digits);
                    (from, to) = (to, from);
                }
            }
        }
        from
    }

    /// Counts the values of two digits. The digits are in the first word of the slice and every one that's as
    /// far from it as rows are from each other.
    fn count(&mut self, rows: &[i64], words: usize, digits: SortState) {
        self.counts.fill(0);
        let mut state = SortState { counts: self.counts.as_mut_ptr(), ..digits };
        unsafe { sorter(Sorter::Count { words })(rows.as_ptr().cast(), rows.len().div_ceil(words), &mut state) };
    }

    /// Moves rows to where they belong by the first digit, which was either the first or the second one when
    /// counting.
    fn scatter(&mut self, from: &[i64], to: &mut [i64], words: usize, number: usize, digits: SortState) {
        let values = digits.mask as usize + 1;
        let mut end = to.as_mut_ptr().cast::<u64>();
        for (count, place) in self.counts[number * values..][..values].iter().zip(&mut self.ends) {
            *place = end;
            end = unsafe { end.add(*count as usize * words) };
        }
        let mut state = SortState { ends: self.ends.as_mut_ptr(), ..digits };
        unsafe { run(Sorter::Scatter { words }, from, words, &mut state) };
    }
}

// ---- All of it ----

/// Rows that are next to each other in the result.
struct Task<'r> {
    /// Where they start among all sorted rows.
    start: usize,
    rows: &'r mut [i64],
    /// Whether all of them have the same key.
    is_constant: bool,
}

/// Whether some of these rows are in the range.
fn overlap(range: &Range<usize>, start: usize, count: usize) -> bool {
    start < range.end && start + count > range.start
}

/// Several threads write to different parts of what it points to.
struct Shared(*mut i64);

unsafe impl Sync for Shared {}

impl Shared {
    fn pointer(&self) -> *mut i64 {
        self.0
    }
}

/// The result, in several parts.
pub fn sort(shared: &Results, order: &Order, options: &SortOptions, chunks: Vec<Chunk>, threads: usize, cancel: &Cancel) -> Result<Vec<Vec<i64>>> {
    let words = order.words;
    let count = chunks.iter().map(|chunk| chunk.numbers.len()).sum::<usize>() / words;
    let end = shared.query.limit.map_or(count, |limit| limit.saturating_add(shared.query.offset).min(count));
    let wanted = shared.query.offset.min(end)..end;
    if wanted.is_empty() {
        return Ok(vec![]);
    }

    let mut pieces: Vec<&[i64]> = chunks.iter().flat_map(|chunk| chunk.pieces(options.part_size.next_multiple_of(words))).collect();
    // If the table is in this order already, or in the opposite one, then so are the parts.
    pieces.sort_unstable_by_key(|piece| piece.first().map(|word| *word as u64));
    let (mut all, parts) = split(&pieces, order, options, shared.memory, threads, cancel)?;
    drop(chunks);

    let mut tasks: Vec<Task> = tasks(0, &mut all.numbers, words, parts).flat_map(|task| task.divide(options.part_size.next_multiple_of(words), words)).collect();
    tasks.retain(|task| overlap(&wanted, task.start, task.rows.len() / words));
    tasks.sort_by_key(|task| std::cmp::Reverse(task.rows.len()));
    let kernel = GroupKernel::new(&order.output);
    let threads = threads.min(tasks.len());
    let start = || Ok((Sorting::new(order, options, shared.memory), vec![]));
    let done = in_parallel(threads, tasks.into_iter(), cancel, start, |(sorting, done), task| {
        sorting.run(task, &wanted, &mut |start, sorted| {
            let wanted = wanted.start.saturating_sub(start)..wanted.end - start;
            done.push((start, output(shared, &kernel, sorted, words, wanted)?));
            Ok(())
        })
    })?;
    let mut done: Vec<(usize, Chunk)> = done.into_iter().flat_map(|(_, done)| done).collect();
    done.sort_unstable_by_key(|(start, _)| *start);
    Ok(done.into_iter().map(|(_, chunk)| chunk.numbers).collect())
}

/// Makes a task for each part.
fn tasks(mut start: usize, mut rest: &mut [i64], words: usize, parts: Vec<(usize, bool)>) -> impl Iterator<Item = Task<'_>> {
    parts.into_iter().map(move |(size, is_constant)| {
        let (rows, after) = std::mem::take(&mut rest).split_at_mut(size);
        rest = after;
        start += size / words;
        Task { start: start - size / words, rows, is_constant }
    })
}

impl<'r> Task<'r> {
    /// If the order of the rows doesn't matter, several threads can take some of them.
    fn divide(self, most: usize, words: usize) -> impl Iterator<Item = Task<'r>> {
        let Task { start, rows, is_constant } = self;
        let most = if is_constant { most } else { rows.len().max(1) };
        rows.chunks_mut(most).enumerate().map(move |(i, rows)| Task { start: start + i * most / words, rows, is_constant })
    }
}

/// Moves all rows into one chunk, in parts that can be sorted on their own. Also returns the size of each, and
/// whether all of its rows have the same key.
fn split<'a>(
    pieces: &[&[i64]],
    order: &Order,
    options: &SortOptions,
    memory: &'a QueryMemory,
    threads: usize,
    cancel: &Cancel,
) -> Result<(Chunk<'a>, Vec<(usize, bool)>)> {
    let words = order.words;
    let numbers: usize = pieces.iter().map(|piece| piece.len()).sum();
    let mut all = Chunk::new(numbers, memory)?;
    if numbers <= options.part_size {
        pieces.iter().for_each(|piece| all.numbers.extend(*piece));
        return Ok((all, vec![(numbers, false)]));
    }
    let splitters = Splitters::new(pieces, words, numbers.div_ceil(options.part_size));
    let assigned: Vec<Mutex<Option<Assigned>>> = pieces.iter().map(|_| Mutex::new(None)).collect();
    in_parallel(threads, pieces.iter().zip(&assigned), cancel, || Ok(()), |(), (piece, assigned)| {
        *assigned.lock().unwrap() = Some(Assigned::new(piece, words, &splitters));
        Ok(())
    })?;
    let assigned: Vec<Assigned> = assigned.into_iter().map(|a| a.into_inner().unwrap().expect("all tasks are done")).collect();
    let (places, ranges) = places(&assigned, words);
    let output = Shared(all.numbers.as_mut_ptr());
    let tasks = pieces.iter().zip(assigned).zip(places);
    in_parallel(threads, tasks, cancel, || Ok(()), |(), ((piece, mut assigned), places)| {
        unsafe { assigned.distribute(piece, words, output.pointer(), &places) };
        Ok(())
    })?;
    unsafe { all.numbers.set_len(numbers) };
    let has_whole_key = order.key_bits <= splitters.compared * 64;
    let parts = ranges.into_iter().enumerate().map(|(part, range)| (range.len(), has_whole_key && splitters.is_constant(part)));
    Ok((all, parts.collect()))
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
        check(unsafe { kernel.run(rows.as_ptr().cast(), rows.len() / size, &mut state) })?;
        unsafe { chunk.numbers.set_len(chunk.numbers.len() + rows.len() / size * width) };
    }
    Ok(chunk)
}

/// Runs a function for each task on several threads, and returns what each thread has at the end.
fn in_parallel<T: Send, S: Send>(
    threads: usize,
    tasks: impl Iterator<Item = T>,
    cancel: &Cancel,
    start: impl Fn() -> Result<S> + Sync,
    run: impl Fn(&mut S, T) -> Result<()> + Sync,
) -> Result<Vec<S>> {
    let (sender, ready) = crossbeam_channel::unbounded();
    tasks.for_each(|task| sender.send(Ok(task)).expect("the queue is open"));
    drop(sender);
    run_workers(threads, ready, &Stop::new(cancel), start, run)
}
