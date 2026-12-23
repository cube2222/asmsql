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

use crate::{
    Result,
    kernels::sorter,
    limit::QueryMemory,
    rows::{Chunk, Results},
    schedule::{Cancel, Stop, run_workers},
    sink::{BATCH, GroupKernel, NO_STATE, check},
};
use compiler::{GroupState, MOST_WORDS_TO_MOVE, Order, SortFn, SortState, Sorter, logarithm};
use std::{ops::Range, ptr::null_mut, sync::Mutex};

/// How rows are sorted. Anything but the default is only for tests and experiments.
#[derive(Clone, Debug)]
pub struct SortOptions {
    /// The size of a part, in 64-bit numbers. Sorting it needs as much again.
    pub part_size: usize,
    /// The most bits of a digit.
    pub digit_bits: usize,
    /// How far rows can be moved one by one, in total and per 100 rows, before it looks at more bits instead.
    pub moves: usize,
}

impl Default for SortOptions {
    fn default() -> Self {
        SortOptions { part_size: 1 << 16, digit_bits: 10, moves: 50 }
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
    ranges: null_mut(),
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
    /// The first two words of rows, or 0 in place of the second one, without any bits after the key. In order, and
    /// one less than there are parts.
    all: Vec<u128>,
    /// The distance between a key and the next one.
    unit: u128,
    /// How many words of a row are compared with them.
    compared: usize,
    search: Search,
}

/// How to find the part of a row. See [`SortState`] for what this needs.
enum Search {
    /// Works for all splitters. The number of parts is 2 to the power of `levels`.
    Tree { levels: usize, tree: Vec<u64> },
    /// Looks at the first bits of a row, which is faster if no range of rows has more than a few splitters.
    Direct { splitters: usize, logarithmic: bool, before: Vec<u64>, ranges: Vec<u16>, base: u64, shift: usize },
}

/// With more parts, there are too many places to write to at once.
const MOST_LEVELS: usize = 10;
/// How many rows to look at for each part.
const SAMPLES: usize = 16;
/// How many bits of a row to look at, and the most splitters to compare with after that.
const RANGE_BITS: usize = 13;
const MOST_IN_RANGE: usize = 3;

impl Splitters {
    /// For about this many parts of similar size.
    fn new(pieces: &[&[i64]], order: &Order, parts: usize) -> Self {
        let words = order.words;
        let levels = (parts.next_power_of_two().ilog2() as usize).clamp(1, MOST_LEVELS);
        let mut samples = sample(pieces, words, SAMPLES << levels);
        samples.sort_unstable();
        // The order of rows with the same key doesn't matter. So if there are many of them, they get a part of
        // their own, which doesn't have to be sorted.
        let unit = 1 << 128usize.saturating_sub(order.key_bits);
        let mut all: Vec<u128> = vec![];
        for part in 1..1 << levels {
            let key = samples[part * SAMPLES] & !(unit - 1);
            let last = all.last().copied().unwrap_or(0);
            let splitter = if key > last { key } else { key.saturating_add(unit) };
            if splitter > last {
                all.push(splitter);
            }
        }
        // The first word is enough if it tells all parts apart.
        let compared = if all.windows(2).all(|pair| pair[0] >> 64 < pair[1] >> 64) { 1 } else { words.min(2) };
        let direct = || if compared == 1 { Search::direct(&all, false).or_else(|| Search::direct(&all, true)) } else { None };
        let search = direct().unwrap_or_else(|| {
            // A tree has a fixed size, so the last parts may stay empty.
            all.resize((1 << levels) - 1, *all.last().expect("the first splitter is larger than 0"));
            let mut tree = vec![0; compared << levels];
            plant(&all, 1, compared, &mut tree);
            Search::Tree { levels, tree }
        });
        Splitters { all, unit, compared, search }
    }

    fn parts(&self) -> usize {
        self.all.len() + 1
    }

    /// Whether all rows of a part have the same key.
    fn is_constant(&self, part: usize, key_bits: usize) -> bool {
        let first = if part == 0 { 0 } else { self.all[part - 1] };
        key_bits <= self.compared * 64 && self.all.get(part).is_some_and(|end| end - first == self.unit)
    }
}

impl Search {
    /// Only if the first words of the splitters are spread evenly enough.
    fn direct(all: &[u128], logarithmic: bool) -> Option<Search> {
        // The largest row before each splitter.
        let before: Vec<u64> = all.iter().map(|splitter| ((splitter >> 64) as u64).checked_sub(1)).collect::<Option<_>>()?;
        let base = before[0];
        let scaled = |row: u64| if logarithmic { logarithm(row - base) } else { row - base };
        let last = scaled(before[before.len() - 1]);
        let shift = (64 - last.leading_zeros() as usize).saturating_sub(RANGE_BITS);
        let mut in_ranges = vec![0; (last >> shift) as usize + 1];
        before.iter().for_each(|row| in_ranges[(scaled(*row) >> shift) as usize] += 1);
        let splitters = *in_ranges.iter().max().expect("there is at least one splitter");
        if splitters > MOST_IN_RANGE {
            return None;
        }
        let parts = all.len() + 1;
        let first_parts = in_ranges.iter().scan(parts, |part, count| Some(std::mem::replace(part, *part + count) as u16));
        let ranges = first_parts.collect();
        let before = std::iter::repeat_n(0, parts).chain(before).chain([u64::MAX]).collect();
        Some(Search::Direct { splitters, logarithmic, before, ranges, base, shift })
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
        let mut assigned = Assigned { parts: Vec::with_capacity(rows.len() / words), counts: vec![0; 2 * splitters.parts()] };
        let (parts, counts) = (assigned.parts.as_mut_ptr(), assigned.counts.as_mut_ptr());
        let state = SortState { parts, counts, ..NO_SORT_STATE };
        let (kernel, mut state) = match splitters.search {
            Search::Tree { levels, ref tree } => {
                (Sorter::Assign { words, compared: splitters.compared, levels }, SortState { splitters: tree.as_ptr(), ..state })
            }
            Search::Direct { splitters, logarithmic, ref before, ref ranges, base, shift } => {
                let (last, shifts) = (ranges.len() as u64 - 1, [shift as u64, 0]);
                let state = SortState { splitters: before.as_ptr(), ranges: ranges.as_ptr(), base, shifts, mask: last, ..state };
                (Sorter::AssignDirectly { words, splitters, logarithmic }, state)
            }
        };
        unsafe {
            run(kernel, rows, words, &mut state);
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
    /// Whether it sorts pairs of a word and a pointer, because rows are too large to be moved.
    pairs: bool,
    /// The size of what is moved: a row, or a pair.
    words: usize,
    kernels: Kernels,
    counts: Vec<u32>,
    ends: Vec<*mut u64>,
    /// As large as the largest part so far.
    scratch: Option<Chunk<'a>>,
}

struct Kernels {
    inspect: SortFn,
    count: SortFn,
    scatter: SortFn,
    insert: SortFn,
    count_same: SortFn,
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
        let pairs = order.words > MOST_WORDS_TO_MOVE;
        let words = order.words.min(2);
        let compared = if pairs { 1 } else { order.key_bits.div_ceil(64) };
        let kernels = Kernels {
            inspect: sorter(Sorter::Inspect { words }),
            count: sorter(Sorter::Count { words }),
            scatter: sorter(Sorter::Scatter { words }),
            insert: sorter(Sorter::Insert { words, compared }),
            count_same: sorter(Sorter::CountSame { words }),
        };
        let digits = 1 << options.digit_bits;
        let (counts, ends) = (vec![0; 2 * digits], vec![null_mut(); digits]);
        Sorting { order, options, memory, pairs, words, kernels, counts, ends, scratch: None }
    }

    /// Sorts the rows of a task, and passes on all that are wanted, in one or more pieces.
    fn run(&mut self, task: Task, wanted: &Range<usize>, done: &mut dyn FnMut(usize, Sorted) -> Result<()>) -> Result<()> {
        let Task { start, rows, is_constant } = task;
        let words = self.order.words;
        if !overlap(wanted, start, rows.len() / words) {
            return Ok(());
        }
        if is_constant && !self.pairs {
            return done(start, Sorted::Rows(rows));
        }
        if !is_constant && rows.len() > TOO_LARGE * self.options.part_size {
            let (mut all, parts) = split(&[rows], self.order, self.options, self.memory, 1, &Cancel::new())?;
            // Unless they can't be told apart by the words that splitters look at.
            if parts.iter().all(|(size, _)| *size < rows.len()) {
                return tasks(start, &mut all.numbers, words, parts).try_for_each(|task| self.run(task, wanted, done));
            }
        }

        let size = if self.pairs { rows.len() / words * 4 } else { rows.len() };
        if self.scratch.as_ref().is_none_or(|scratch| scratch.numbers.capacity() < size) {
            self.scratch = None;
            self.scratch = Some(Chunk::new(size, self.memory)?);
        }
        let mut scratch = self.scratch.take().expect("it was just made");
        let free = unsafe { std::slice::from_raw_parts_mut(scratch.numbers.as_mut_ptr(), size) };
        let sorted = if self.pairs {
            let (pairs, other) = free.split_at_mut(size / 2);
            let mut state = SortState { output: pairs.as_mut_ptr().cast(), ..NO_SORT_STATE };
            unsafe { run(Sorter::Refer { words }, rows, words, &mut state) };
            Sorted::Pairs(if is_constant { pairs } else { self.sort(pairs, other, 0) })
        } else {
            Sorted::Rows(self.sort(rows, free, 0))
        };
        let result = done(start, sorted);
        self.scratch = Some(scratch);
        result
    }

    /// Sorts rows or pairs by this word and the ones after it. All words before it are the same. The result is in
    /// one of the two slices.
    fn sort<'r>(&mut self, rows: &'r mut [i64], other: &'r mut [i64], word: usize) -> &'r mut [i64] {
        let count = rows.len() / self.words;
        let is_last = word + 1 == self.order.key_bits.div_ceil(64);
        // Pairs only have one word at a time, but others are compared as a whole.
        let compares_all = is_last || !self.pairs;
        // The last bits of the last word aren't part of the key.
        let ignored = self.order.key_bits.next_multiple_of(64) - self.order.key_bits;
        let lowest = if is_last { ignored } else { 0 };
        let ignored = if self.pairs { lowest } else { ignored };
        if count <= FEW_ROWS && compares_all {
            self.insert(rows, ignored, u64::MAX);
            return rows;
        }

        let at = if self.pairs { 0 } else { word };
        let mut found = SortState { ignored: lowest as u64, previous: rows[at] as u64 >> lowest, ..NO_SORT_STATE };
        self.call(self.kernels.inspect, &rows[at..], &mut found);
        let (least, largest) = (found.least >> lowest, found.largest >> lowest);
        if least == largest {
            return if is_last { rows } else { self.sort_by_next(rows, other, word + 1) };
        }
        // Rows where this word is the same could still be out of order.
        if is_last || found.smaller + found.larger + 1 == count as u64 {
            if found.smaller == 0 {
                return rows;
            }
            if found.larger == 0 {
                rows.chunks_exact(self.words).zip(other.rchunks_exact_mut(self.words)).for_each(|(row, to)| to.copy_from_slice(row));
                return other;
            }
        }

        // Starts with the first two digits of the bits that differ. That's often enough to tell most rows apart.
        let base = least << lowest;
        let end = lowest + 64 - (largest - least).leading_zeros() as usize;
        let digit_bits = (count.ilog2() as usize / 2 + 2).min(self.options.digit_bits);
        let start = lowest.max(end.saturating_sub(2 * digit_bits));
        let (rows, other) = self.scatter(rows, other, at, base, start..end, digit_bits);
        if is_last && start == lowest {
            return rows;
        }
        let few_moves = self.insert(rows, ignored, (count * self.options.moves / 100) as u64 + 1);
        if few_moves && compares_all {
            return rows;
        }

        // Sorts those where the bits so far are the same by the ones after them.
        let same_from = if few_moves { lowest } else { start };
        // Where the rows start that are still to be moved one by one.
        let (mut few, mut first) = (0, 0);
        while first < rows.len() {
            let output = rows[first + at..].as_mut_ptr().cast();
            let mut state = SortState { base, shifts: [same_from as u64, 0], output, ..NO_SORT_STATE };
            let same = self.call(self.kernels.count_same, &rows[first + at..], &mut state) as usize;
            let next = first + same * self.words;
            if same > FEW_ROWS || same > 1 && !compares_all {
                self.insert(&mut rows[few..first], ignored, u64::MAX);
                let (rows, other) = (&mut rows[first..next], &mut other[first..next]);
                let in_place = rows.as_ptr();
                let sorted = if same_from > lowest { self.sort(rows, other, word) } else { self.sort_by_next(rows, other, word + 1) };
                if sorted.as_ptr() != in_place {
                    rows.copy_from_slice(other);
                }
                few = next;
            }
            first = next;
        }
        self.insert(&mut rows[few..], ignored, u64::MAX);
        rows
    }

    fn sort_by_next<'r>(&mut self, rows: &'r mut [i64], other: &'r mut [i64], word: usize) -> &'r mut [i64] {
        if self.pairs {
            rows.chunks_exact_mut(2).for_each(|pair| pair[0] = unsafe { *(pair[1] as *const i64).add(word) });
        }
        self.sort(rows, other, word)
    }

    /// The slice may start at some other word of the first row.
    fn call(&self, kernel: SortFn, rows: &[i64], state: &mut SortState) -> u64 {
        unsafe { kernel(rows.as_ptr().cast(), rows.len().div_ceil(self.words), state) }
    }

    /// Moves rows that are smaller than the ones before them. Returns whether this many moves were enough.
    fn insert(&self, rows: &mut [i64], ignored: usize, moves: u64) -> bool {
        let mut state = SortState { ignored: ignored as u64, output: rows.as_mut_ptr().cast(), moves, ..NO_SORT_STATE };
        self.call(self.kernels.insert, rows, &mut state) == 0
    }

    /// Sorts rows by some bits of a word, from the last digit to the first. If these are the same, rows stay in
    /// their order. What counts is the distance to `base`. Returns the slice with the result first.
    fn scatter<'r>(
        &mut self,
        mut from: &'r mut [i64],
        mut to: &'r mut [i64],
        word: usize,
        base: u64,
        bits: Range<usize>,
        digit_bits: usize,
    ) -> (&'r mut [i64], &'r mut [i64]) {
        let values = 1 << digit_bits;
        let digits = SortState { base, mask: values as u64 - 1, digit_word: word as u64, ..NO_SORT_STATE };
        let shifts = [bits.start as u64, (bits.start + digit_bits) as u64];
        self.counts.fill(0);
        let mut state = SortState { counts: self.counts.as_mut_ptr(), shifts, ..digits.clone() };
        self.call(self.kernels.count, &from[word..], &mut state);
        for (number, shift) in shifts.into_iter().enumerate().take(bits.len().div_ceil(digit_bits)) {
            let mut end = to.as_mut_ptr().cast::<u64>();
            for (count, place) in self.counts[number * values..][..values].iter().zip(&mut self.ends) {
                *place = end;
                end = unsafe { end.add(*count as usize * self.words) };
            }
            let mut state = SortState { ends: self.ends.as_mut_ptr(), shifts: [shift, 0], ..digits.clone() };
            self.call(self.kernels.scatter, from, &mut state);
            (from, to) = (to, from);
        }
        (from, to)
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
    count > 0 && start < range.end && start + count > range.start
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
pub fn sort(shared: &Results, order: &Order, options: &SortOptions, mut chunks: Vec<Chunk>, threads: usize, cancel: &Cancel) -> Result<Vec<Vec<i64>>> {
    let words = order.words;
    let count = chunks.iter().map(|chunk| chunk.numbers.len()).sum::<usize>() / words;
    let end = shared.query.limit.map_or(count, |limit| limit.saturating_add(shared.query.offset).min(count));
    let wanted = shared.query.offset.min(end)..end;
    if wanted.is_empty() {
        return Ok(vec![]);
    }

    let piece_size = options.part_size.next_multiple_of(words);
    let mut pieces: Vec<&mut [i64]> = chunks.iter_mut().flat_map(|chunk| chunk.pieces(piece_size)).collect();
    // If the table is in this order already, or in the opposite one, then so are the parts.
    pieces.sort_unstable_by_key(|piece| piece[0] as u64);
    let mut all;
    let mut tasks: Vec<Task> = if are_apart(&pieces, order, threads, cancel)? {
        let mut start = 0;
        pieces.into_iter().map(|rows| {
            start += rows.len() / words;
            Task { start: start - rows.len() / words, rows, is_constant: false }
        }).collect()
    } else {
        let pieces: Vec<&[i64]> = pieces.into_iter().map(|piece| &*piece).collect();
        let parts;
        (all, parts) = split(&pieces, order, options, shared.memory, threads, cancel)?;
        drop(chunks);
        tasks(0, &mut all.numbers, words, parts).flat_map(|task| task.divide(piece_size, words)).collect()
    };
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

/// Whether all keys of a piece come before those of the next one, so that they can be sorted on their own.
fn are_apart(pieces: &[&mut [i64]], order: &Order, threads: usize, cancel: &Cancel) -> Result<bool> {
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
    let some_rows = |piece: &&mut [i64]| {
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
    let splitters = Splitters::new(pieces, order, numbers.div_ceil(options.part_size));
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
    let parts = ranges.into_iter().enumerate().map(|(part, range)| (range.len(), splitters.is_constant(part, order.key_bits)));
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
