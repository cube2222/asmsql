//! Sorts the rows of a part, which fit in the cache, by the first digits of their keys that differ. Rows with the same key stay in their order.

use super::{Known, NO_SORT_STATE, SortOptions, Task, texts::TextKernels, parts::split, run, tasks};
use crate::{Result, kernels::sorter, limit::QueryMemory, rows::Chunk, schedule::Cancel};
use compiler::{MOST_WORDS_TO_MOVE, Order, Place, SortFn, SortState, Sorter};
use std::{ops::Range, ptr::null_mut, slice::from_raw_parts};

/// What a thread needs for sorting parts.
pub struct Sorting<'a> {
    pub order: &'a Order,
    /// How many of the first bits of a row or pair are compared.
    pub key_bits: usize,
    options: &'a SortOptions,
    memory: &'a QueryMemory,
    /// Whether it sorts pairs of a word and a pointer, because rows are too large to be moved.
    pairs: bool,
    /// The size of what is moved: a row, or a pair.
    words: usize,
    pub kernels: Kernels,
    pub texts: Option<TextKernels>,
    counts: Vec<u32>,
    ends: Vec<*mut u64>,
    /// As large as the largest part so far.
    scratch: Option<Chunk<'a>>,
}

pub struct Kernels {
    inspect: SortFn,
    count: SortFn,
    scatter: SortFn,
    insert: SortFn,
    pub count_same: SortFn,
    pub count_different: SortFn,
}

// The pointers are only used during a call of a kernel.
unsafe impl Send for Sorting<'_> {}

/// Rows in the right order.
pub enum Sorted<'r> {
    Rows(&'r [i64]),
    /// Pairs of a word and a pointer to the row.
    Pairs(&'r [i64]),
}

/// Up to this many rows are sorted by moving them one by one.
const FEW_ROWS: usize = 32;
/// A part is split again if it's this many times larger than it should be.
const TOO_LARGE: usize = 4;

/// Which bits of a word are the same in neighboring rows.
struct Same {
    word: usize,
    /// All bits from this one on, of the distance to `base`.
    from: usize,
    base: u64,
    /// How many bits don't count when comparing rows, in the last word that's compared.
    ignored: usize,
}

impl<'a> Sorting<'a> {
    pub fn new(order: &'a Order, options: &'a SortOptions, memory: &'a QueryMemory) -> Self {
        let pairs = order.words > MOST_WORDS_TO_MOVE;
        let words = order.words.min(2);
        let compared = if pairs { 1 } else { order.key_bits.div_ceil(64).max(1) };
        let kernels = Kernels {
            inspect: sorter(Sorter::Inspect { words }),
            count: sorter(Sorter::Count { words }),
            scatter: sorter(Sorter::Scatter { words }),
            insert: sorter(Sorter::Insert { words, compared }),
            count_same: sorter(Sorter::CountSame { words }),
            count_different: sorter(Sorter::CountDifferent { words }),
        };
        let digits = 1 << options.digit_bits;
        let (counts, ends) = (vec![0; 2 * digits], vec![null_mut(); digits]);
        let texts = (!order.texts.is_empty()).then(TextKernels::new);
        Sorting { order, texts, key_bits: order.key_bits, options, memory, pairs, words, kernels, counts, ends, scratch: None }
    }

    /// Sorts the rows of a task, and passes on all that are wanted, in one or more pieces. `is_wanted` says that for the number of a first row, and how many there are.
    pub fn run(&mut self, task: Task, is_wanted: &dyn Fn(usize, usize) -> bool, done: &mut dyn FnMut(usize, Sorted) -> Result<()>) -> Result<()> {
        let Task { start, rows, known, place } = task;
        let words = self.order.words;
        // The part of a tree that has fewer splitters than it could have can be empty.
        if rows.is_empty() || !is_wanted(start, rows.len() / words) {
            return Ok(());
        }
        if known == Known::Constant && !self.pairs {
            return done(start, Sorted::Rows(rows));
        }
        if known == Known::Nothing && rows.len() > TOO_LARGE * self.options.part_size {
            let (mut all, parts) = split(&[rows], self.order, place, self.options, self.memory, 1, &Cancel::new())?;
            // Unless they can't be told apart by the words that splitters look at.
            if parts.iter().all(|part| part.size < rows.len()) {
                return tasks(start, &mut all.numbers, words, parts).try_for_each(|task| self.run(task, is_wanted, done));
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
            Sorted::Pairs(match known {
                Known::Constant | Known::Sorted => pairs,
                Known::Reversed => {
                    pairs.as_chunks_mut::<2>().0.reverse();
                    let row = |pair: &[i64; 2]| unsafe { from_raw_parts(pair[1] as *const i64, words) };
                    let is_same = |a: &[i64; 2], b: &[i64; 2]| unsafe { self.order.compare(Place::START, row(a), row(b)) }.is_eq();
                    // Rows with the same key stay in their order.
                    pairs.as_chunks_mut::<2>().0.chunk_by_mut(is_same).for_each(|same| same.reverse());
                    pairs
                }
                Known::Nothing if self.order.texts.is_empty() => self.sort(pairs, other, 0),
                Known::Nothing => {
                    self.sort_texts(pairs, other, place);
                    pairs
                }
            })
        } else {
            Sorted::Rows(self.sort(rows, free, 0))
        };
        let result = done(start, sorted);
        self.scratch = Some(scratch);
        result
    }

    /// Sorts rows or pairs by this word and the ones after it. All words before it are the same. The result is in
    /// one of the two slices.
    pub fn sort<'r>(&mut self, rows: &'r mut [i64], other: &'r mut [i64], word: usize) -> &'r mut [i64] {
        let count = rows.len() / self.words;
        let is_last = word + 1 == self.key_bits.div_ceil(64);
        // Pairs only have one word at a time, but others are compared as a whole.
        let compares_all = is_last || !self.pairs;
        // The last bits of the last word aren't part of the key.
        let ignored = self.key_bits.next_multiple_of(64) - self.key_bits;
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
            if is_last {
                return rows;
            }
            if self.pairs {
                rows.chunks_exact_mut(2).for_each(|pair| pair[0] = unsafe { *(pair[1] as *const i64).add(word + 1) });
            }
            return self.sort(rows, other, word + 1);
        }
        // Rows where this word is the same could still be out of order.
        if is_last || found.smaller + found.larger + 1 == count as u64 {
            if found.smaller == 0 {
                return rows;
            }
            if found.larger == 0 {
                rows.chunks_exact(self.words).zip(other.rchunks_exact_mut(self.words)).for_each(|(row, to)| to.copy_from_slice(row));
                if found.smaller + 1 < count as u64 {
                    self.reverse_same(other, at, lowest);
                }
                return other;
            }
        }

        // Starts with the first two digits of the bits that differ. That's often enough to tell most rows apart.
        let base = least << lowest;
        let end = lowest + 64 - (largest - least).leading_zeros() as usize;
        // The bytes of text have fewer different values than they could have.
        let extra = if self.order.texts.is_empty() { 0 } else { 2 };
        let digit_bits = (count.ilog2() as usize / 2 + 2 + extra).min(self.options.digit_bits);
        let start = lowest.max(end.saturating_sub(2 * digit_bits));
        let (rows, other) = self.scatter(rows, other, at, base, start..end, digit_bits);
        if is_last && start == lowest {
            return rows;
        }
        let few_moves = self.insert(rows, ignored, (count * self.options.moves / 100) as u64 + 1);
        if few_moves && compares_all {
            return rows;
        }

        // Pairs are in the order of this word now, but others are only sure to be in that of the bits so far.
        let same = Same { word, base, from: if few_moves { lowest } else { start }, ignored };
        self.sort_same(rows, other, same);
        rows
    }

    /// Rows with the same key stay in their order. So if the order of all rows was reversed, these have to be reversed again.
    fn reverse_same(&self, rows: &mut [i64], word: usize, ignored: usize) {
        for same in rows.chunks_exact_mut(self.words).collect::<Vec<_>>().chunk_by_mut(|a, b| (a[word] ^ b[word]) as u64 >> ignored == 0) {
            let count = same.len();
            let (first, last) = same.split_at_mut(count / 2);
            first.iter_mut().zip(last.iter_mut().rev()).for_each(|(a, b)| a.swap_with_slice(b));
        }
    }

    /// Sorts those rows where the bits so far are the same by the ones after them, which can be in the next word.
    fn sort_same(&mut self, rows: &mut [i64], other: &mut [i64], same: Same) {
        let Same { word, base, from, ignored } = same;
        let at = if self.pairs { 0 } else { word };
        let compares_all = !self.pairs || word + 1 == self.key_bits.div_ceil(64);
        // If only a few are the same, they are moved one by one, together with their neighbors. That's where they start.
        let (mut few, mut first) = (0, 0);
        while first < rows.len() {
            let output = rows[first + at..].as_mut_ptr().cast();
            let mut state = SortState { base, shifts: [from as u64, 0], output, ..NO_SORT_STATE };
            let count = self.call(self.kernels.count_same, &rows[first + at..], &mut state) as usize;
            let next = first + count * self.words;
            if count > FEW_ROWS || count > 1 && !compares_all {
                self.insert(&mut rows[few..first], ignored, u64::MAX);
                let (rows, other) = (&mut rows[first..next], &mut other[first..next]);
                let in_place = rows.as_ptr();
                if self.sort(rows, other, word).as_ptr() != in_place {
                    rows.copy_from_slice(other);
                }
                few = next;
            }
            first = next;
        }
        self.insert(&mut rows[few..], ignored, u64::MAX);
    }

    /// The slice may start at some other word of the first row.
    pub fn call(&self, kernel: SortFn, rows: &[i64], state: &mut SortState) -> u64 {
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
