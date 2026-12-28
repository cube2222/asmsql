//! What all steps of building a stored table have in common: the rows that all threads have collected, and how the threads share the
//! work on them.

use super::store::Chunk;
use crate::{
    Result,
    limit::{QueryMemory, Reservation},
    schedule::{Cancel, in_parallel},
};
use compiler::Best;
use std::{ops::Range, sync::Mutex};

/// The rows of a table while it's built.
pub struct Building<'a, 'm> {
    /// With the number of the first row of each chunk.
    pub chunks: Vec<(usize, &'a Chunk<'m>)>,
    pub rows: usize,
    /// How many more rows the table has, which come after these and can't be found, because their key is null.
    pub without_key: usize,
    /// Whether nobody asks for the rows with a key, but only whether there are some.
    pub only_keys: bool,
    /// Whether to sort rows with the same key if possible, however few they are.
    pub always_sorts: bool,
    /// A single thread sorts up to this many rows with the same key. With more, all threads do that together, unless they have enough other keys. If it's 0, they always do.
    pub most_for_thread: usize,
    /// Whether the rows with the same key have to be sorted, also if all keys are different.
    pub is_sorted: bool,
    /// If only one of the rows with a key is needed for each lookup, which one. If they are equally good, it has to be the one that comes first in the table.
    pub best: Option<Best>,
    pub threads: usize,
    pub memory: &'m QueryMemory,
    pub cancel: &'a Cancel,
}

/// Starting threads isn't worth it for fewer rows, or other things, than this.
const ENOUGH_FOR_A_THREAD: usize = 1 << 14;

impl<'a, 'm> Building<'a, 'm> {
    pub fn new(chunks: impl Iterator<Item = &'a Chunk<'m>>, threads: usize, memory: &'m QueryMemory, cancel: &'a Cancel) -> Self {
        let mut rows = 0;
        let mut first = |chunk: &'a Chunk<'m>| {
            rows += chunk.rows;
            (rows - chunk.rows, chunk)
        };
        let chunks = chunks.map(&mut first).collect();
        Building { chunks, rows, without_key: 0, only_keys: false, always_sorts: false, most_for_thread: 1 << 16, is_sorted: false, best: None, threads, memory, cancel }
    }

    /// The smallest and largest value of a number in the keys.
    pub fn key_range(&self, at: usize) -> Option<(i64, i64)> {
        self.chunks.iter().map(|(_, chunk)| chunk.ranges[at]).reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }

    /// Runs something for each task. `size` is how many rows all of them are about.
    pub fn in_parallel<T: Send>(&self, size: usize, tasks: impl ExactSizeIterator<Item = T>, run: impl Fn(T) + Sync) -> Result<()> {
        let threads = self.threads.min(tasks.len()).min(size.div_ceil(ENOUGH_FOR_A_THREAD)).max(1);
        let run = |(): &mut (), task: T| {
            run(task);
            Ok(())
        };
        in_parallel(threads, tasks, self.cancel, || Ok(()), run).map(|_| ())
    }

    /// Runs something for the numbers from 0 to a count. Returns all results in order.
    pub fn each<R: Send + Default>(&self, size: usize, count: usize, run: impl Fn(usize) -> R + Sync) -> Result<Vec<R>> {
        let results: Vec<Mutex<R>> = (0..count).map(|_| Mutex::default()).collect();
        self.in_parallel(size, results.iter().enumerate(), |(number, result)| *result.lock().unwrap() = run(number))?;
        Ok(results.into_iter().map(|result| result.into_inner().unwrap()).collect())
    }

    /// Runs something for each chunk, given the number of its first row.
    pub fn each_chunk<R: Send + Default>(&self, run: impl Fn(usize, &Chunk) -> R + Sync) -> Result<Vec<R>> {
        self.each(self.rows, self.chunks.len(), |number| {
            let (first, chunk) = self.chunks[number];
            run(first, chunk)
        })
    }

    /// Splits the numbers from 0 to a count into ranges, and runs something for each of them. The ranges are always the same for the
    /// same count.
    pub fn each_range<R: Send + Default>(&self, count: usize, run: impl Fn(usize, Range<usize>) -> R + Sync) -> Result<Vec<R>> {
        let parts = (self.threads * 4).min(count.div_ceil(ENOUGH_FOR_A_THREAD / 4)).max(1);
        let size = count.div_ceil(parts);
        self.each(count, parts, |number| run(number, (number * size).min(count)..((number + 1) * size).min(count)))
    }

    /// Splits the chunks into groups with about the same number of rows.
    pub fn groups(&self, count: usize) -> Vec<&[(usize, &'a Chunk<'m>)]> {
        let start = |group: usize| self.chunks.partition_point(|(first, _)| *first < (self.rows * group).div_ceil(count));
        (0..count).map(|group| &self.chunks[start(group)..start(group + 1)]).filter(|group| !group.is_empty()).collect()
    }

    /// A list for this many values, which several threads can fill.
    pub fn list<T: Copy>(&self, len: usize) -> Result<List<'m, T>> {
        let reservation = self.memory.reserve(len * size_of::<T>())?;
        let mut values = Vec::with_capacity(len);
        Ok(List { start: values.as_mut_ptr(), values, len, reservation })
    }

    /// The same, but they all are the default.
    pub fn defaults<T: Copy + Default + Send + Sync>(&self, len: usize) -> Result<List<'m, T>> {
        let list = self.list(len)?;
        self.each_range(len, |_, range| unsafe { list.part(range) }.fill(T::default()))?;
        Ok(list)
    }
}

/// How many come before each of them, and how many there are in total.
pub fn prefix_sums(counts: &[usize]) -> (Vec<usize>, usize) {
    let mut sum = 0;
    let before = counts.iter().map(|count| {
        sum += count;
        sum - count
    });
    (before.collect(), sum)
}

/// Values that several threads write at the same time, each one at other places.
pub struct List<'m, T> {
    values: Vec<T>,
    start: *mut T,
    len: usize,
    reservation: Reservation<'m>,
}

unsafe impl<T: Send> Send for List<'_, T> {}
unsafe impl<T: Send + Sync> Sync for List<'_, T> {}

impl<'m, T: Copy> List<'m, T> {
    /// # Safety
    /// Nobody else reads or writes this place at the same time.
    #[inline(always)]
    pub unsafe fn set(&self, at: usize, value: T) {
        debug_assert!(at < self.len);
        unsafe { self.start.add(at).write(value) };
    }

    /// # Safety
    /// This place was written before, and nobody writes it at the same time.
    #[inline(always)]
    pub unsafe fn get(&self, at: usize) -> T {
        debug_assert!(at < self.len);
        unsafe { self.start.add(at).read() }
    }

    /// # Safety
    /// Like for `set`, but for all of these places. They have to be written before they are read, unless they were zeros.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn part(&self, range: Range<usize>) -> &mut [T] {
        debug_assert!(range.start <= range.end && range.end <= self.len);
        unsafe { std::slice::from_raw_parts_mut(self.start.add(range.start), range.len()) }
    }

    /// # Safety
    /// Like for `get`, but for all of these places.
    pub unsafe fn read(&self, range: Range<usize>) -> &[T] {
        debug_assert!(range.start <= range.end && range.end <= self.len);
        unsafe { std::slice::from_raw_parts(self.start.add(range.start), range.len()) }
    }

    pub fn as_ptr(&self) -> *const T {
        self.start
    }

    pub fn len(&self) -> usize {
        self.len
    }

    /// # Safety
    /// All values were written.
    pub unsafe fn finish(mut self) -> (Vec<T>, Reservation<'m>) {
        unsafe { self.values.set_len(self.len) };
        (self.values, self.reservation)
    }
}
