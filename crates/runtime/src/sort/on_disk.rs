//! Sorts rows that don't fit into memory.
//!
//! 1. Once most of the memory limit is in use, a sample of the rows so far gives splitters, which cut the keys into many ranges. From then on, each thread moves its rows to their ranges
//!    whenever a chunk is full. Some ranges go to disk, the last ones first, and the others stay in memory. So about as much is written as doesn't fit.
//! 2. At the end, one range after the other is read and sorted by all threads, as if it was all there is. So nothing has to be merged, and ranges that the result doesn't need aren't read.
//! 3. If a range is too large for that, for example because later rows were different, it gets splitters of its own, and its rows are written once more. If all of its rows have the same
//!    key, it doesn't have to be sorted, and is passed on block by block.

use super::{Known, Task, To, output, overlap, part::Sorting, parts::{Assigned, SAMPLES, Splitters, sample}, sort_rows};
use crate::{
    Options, Result,
    limit::QueryMemory,
    rows::{Chunk, Results},
    schedule::{Cancel, Stop, in_order, in_parallel},
    sink::GroupKernel,
    spill::{Block, Chosen, Rows, Spill, TextsAt},
    text::Texts,
};
use compiler::{Order, Output, Place};
use std::{ops::Range, sync::{Mutex, OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}}};

/// Each thread keeps up to a block of each range that's on disk. All of these together can't have more than this part of the limit, so if that's small, there are fewer ranges.
const BLOCKS_SHARE: usize = 8;
const FEWEST_RANGES: usize = 16;
const MOST_RANGES: usize = 256;

/// With a `LIMIT`, threads usually only keep the best rows. If these could take more than this part of the limit, all rows are collected, because then they can go to disk.
const BEST_SHARE: usize = 4;

/// With so many percent of the limit in use, threads wait for the disk before they take any more.
const NEARLY_FULL: usize = 88;

/// The chunks that threads collect before they look how much memory is left can't have more than this part of the limit together. There's one for rows and one for texts.
const CHUNKS_SHARE: usize = 16;
const LEAST_CHUNK: usize = 64 << 10;

/// The size of the first chunk of a range, in bytes, and of the largest one, unless more rows come at once. They grow by half of what's there.
const FIRST_CHUNK: usize = 4 << 10;
const LARGEST_CHUNK: usize = 1 << 20;

/// How often the same rows are written, before a range that's still too large just has to fit.
const MOST_ROUNDS: usize = 4;

/// What all threads share for rows that are sorted, if they can go to disk.
pub struct SortOnDisk<'a> {
    spill: &'a Spill<'a>,
    order: &'a Order,
    options: &'a Options,
    memory: &'a QueryMemory,
    /// The most bytes that a chunk of rows or texts has before they are moved to ranges.
    pub collected: usize,
    /// Only once there's too little memory.
    ranges: OnceLock<Ranges>,
    starting: Mutex<()>,
}

/// How rows are split into ranges.
pub struct Ranges {
    splitters: Splitters,
    chosen: Chosen,
    /// How many bytes a thread collects for a range before it writes them.
    block: usize,
    /// The splitters have addresses of these texts.
    _texts: Vec<Vec<u8>>,
    _rows: Vec<i64>,
}

// The pointers are to memory that it owns.
unsafe impl Send for Ranges {}
unsafe impl Sync for Ranges {}

impl<'a> SortOnDisk<'a> {
    /// `None` if rows with this order can't go to disk, or don't have to because few of them are kept. Window functions need all rows of a partition at once, and errors have addresses
    /// that only this process knows.
    pub fn new(spill: &'a Spill<'a>, output: &'a Output, options: &'a Options, memory: &'a QueryMemory) -> Option<Self> {
        let order = output.order.as_ref()?;
        // Each thread keeps up to twice as many of the best rows as needed.
        let best = output.limit.map_or(usize::MAX, |limit| limit.saturating_add(output.offset)).saturating_mul(2 * order.words * 8 * options.threads);
        let keeps_few = order.keeps_best && best <= memory.limit() / BEST_SHARE;
        let can_spill = order.windows.is_none() && order.first_of_each.is_none() && order.best_of_each.is_none() && order.errors.is_empty();
        let collected = (memory.limit() / CHUNKS_SHARE / 2 / options.threads).clamp(LEAST_CHUNK, LARGEST_CHUNK);
        (can_spill && !keeps_few).then(|| SortOnDisk { spill, order, options, memory, collected, ranges: OnceLock::new(), starting: Mutex::default() })
    }

    /// How to split rows, if that's necessary by now.
    fn ranges(&self, chunks: &[Chunk<'a>]) -> Result<Option<&Ranges>> {
        let rows: Vec<&[i64]> = chunks.iter().map(|chunk| &chunk.numbers[..]).filter(|rows| !rows.is_empty()).collect();
        if self.ranges.get().is_none() && self.memory.is_over(self.options.spill.from) && !rows.is_empty() {
            // Others wait, because they would only need more memory.
            let _only_one = self.starting.lock().unwrap();
            if self.ranges.get().is_none() {
                let for_each_thread = self.memory.limit() / BLOCKS_SHARE / self.options.threads;
                let count = (for_each_thread / self.options.spill.block.start()).clamp(FEWEST_RANGES, MOST_RANGES);
                let ranges = self.split(&rows, count, self.options.spill.from)?;
                self.ranges.set(ranges).ok().expect("only one thread does that");
            }
        }
        Ok(self.ranges.get())
    }

    /// Whether any thread has moved its rows to ranges, or all have to.
    pub fn is_in_use(&self) -> bool {
        self.ranges.get().is_some() || self.options.spill.from == 0
    }

    /// Ranges for rows like these.
    fn split(&self, rows: &[&[i64]], count: usize, from: usize) -> Result<Ranges> {
        let words = self.order.words;
        let mut numbers = sample(rows, words, 2 * SAMPLES * count.next_power_of_two()).concat();
        let mut texts = Texts::new(self.memory);
        self.order.strings.iter().try_for_each(|at| unsafe { texts.keep_all(&mut numbers, words, *at) })?;
        let pieces = [&numbers[..]];
        let splitters = if self.order.texts.is_empty() {
            Splitters::new(&pieces, self.order, count)
        } else {
            Splitters::with_texts(&pieces, self.order, Place::START, &self.options.sort, self.memory, count)
        };
        let for_each_thread = self.memory.limit() / BLOCKS_SHARE / self.options.threads;
        let block = (for_each_thread / splitters.parts.len()).clamp(*self.options.spill.block.start(), *self.options.spill.block.end());
        Ok(Ranges { chosen: Chosen::new(from, splitters.parts.len()), splitters, block, _texts: texts.into_chunks(), _rows: numbers })
    }

    fn rows_of(&self, piece: Piece<'a>) -> Result<Rows<'a>> {
        piece.or_else(|block| self.spill.read(block, self.texts_at()))
    }

    fn texts_at(&self) -> TextsAt<'_> {
        TextsAt { size: self.order.words * 8, at: &self.order.strings }
    }

    /// How much memory a thread may take for texts that it only keeps for some rows.
    fn share(&self) -> usize {
        let least = self.options.spill.least.min(self.memory.limit() / 8 / self.options.threads);
        (self.memory.left() / 2 / self.options.threads).max(least)
    }
}

/// A thread's end of it.
pub struct RangeWriter<'r, 'a> {
    on_disk: &'r SortOnDisk<'a>,
    /// For each range what's in memory, how many bytes these rows have, and what's on disk.
    rows: Vec<Vec<Rows<'a>>>,
    bytes: Vec<usize>,
    blocks: Vec<Vec<Block>>,
    /// The first range that this thread knows to be on disk.
    first: usize,
}

/// Some rows in memory, or on disk.
type Piece<'a> = std::result::Result<Rows<'a>, Block>;

/// What there is of a range.
#[derive(Default)]
struct OfRange<'a> {
    rows: Vec<Rows<'a>>,
    blocks: Vec<Block>,
}

impl OfRange<'_> {
    /// How many bytes the rows have, and everything together after reading it.
    fn bytes(&self) -> (usize, usize) {
        let (in_memory, of_rows) = (self.rows.iter().map(|rows| rows.bytes).sum::<usize>(), self.blocks.iter().map(Block::rows).sum::<usize>());
        (in_memory + of_rows, in_memory + self.blocks.iter().map(Block::len).sum::<usize>())
    }
}

impl<'r, 'a> RangeWriter<'r, 'a> {
    pub fn new(on_disk: &'r SortOnDisk<'a>) -> Self {
        RangeWriter { on_disk, rows: vec![], bytes: vec![], blocks: vec![], first: usize::MAX }
    }

    /// Takes all rows of the thread if there's too little memory for them, or if there was before. `texts` are theirs, and are new after that if no row has any of their addresses.
    pub fn take(&mut self, chunks: &mut Vec<Chunk<'a>>, texts: &mut Texts<'a>) -> Result<()> {
        let on_disk = self.on_disk;
        let Some(ranges) = on_disk.ranges(chunks)? else { return Ok(()) };
        for chunk in std::mem::take(chunks) {
            self.move_rows(&chunk.numbers, ranges)?;
            drop(chunk);
            self.write_if_needed(ranges, texts)?;
        }
        if !on_disk.order.strings.is_empty() && ranges.chosen.is_in_use() && texts.bytes() > on_disk.share() {
            self.write_all(ranges)?;
            *texts = Texts::with_chunks(Some(on_disk.collected), on_disk.memory);
        }
        Ok(())
    }

    /// Copies rows to their ranges. They still have the same texts.
    fn move_rows(&mut self, rows: &[i64], ranges: &Ranges) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let (words, count) = (self.on_disk.order.words, ranges.splitters.parts.len());
        self.rows.resize_with(count, Vec::new);
        self.blocks.resize_with(count, Vec::new);
        self.bytes.resize(count, 0);
        let mut assigned = Assigned::new(rows, words, &ranges.splitters);
        let new: Vec<usize> = (0..count).map(|range| assigned.count(range) * words * 8).collect();
        if self.make_room(&new, ranges).is_err() {
            // Others can have what's left. But whatever this thread has can go to disk, and there's always some memory for that.
            self.write_all(ranges)?;
            self.make_room(&new, ranges)?;
        }
        let ends = new.into_iter().enumerate().map(|(range, bytes)| if bytes == 0 { std::ptr::null_mut() } else { self.end(range, bytes) }).collect();
        unsafe { assigned.distribute(rows, words, ends) };
        Ok(())
    }

    /// Makes sure that so many more bytes fit into the last chunk of each range.
    fn make_room(&mut self, new: &[usize], ranges: &Ranges) -> Result<()> {
        for (range, bytes) in new.iter().enumerate().filter(|(_, bytes)| **bytes > 0) {
            let all = &mut self.rows[range];
            if all.last().is_none_or(|last| last.memory.capacity() * 8 - last.bytes < *bytes) {
                let capacity = (self.bytes[range] / 2).clamp(FIRST_CHUNK, LARGEST_CHUNK).max(*bytes).div_ceil(8);
                let reservation = self.on_disk.memory.reserve(capacity * 8)?;
                let memory = Vec::with_capacity(capacity);
                ranges.chosen.in_memory[range].fetch_add(memory.capacity() * 8, Relaxed);
                all.push(Rows { memory, bytes: 0, reservation });
            }
        }
        Ok(())
    }

    /// Where the next rows of a range go, which have so many bytes.
    fn end(&mut self, range: usize, bytes: usize) -> *mut u64 {
        let last = self.rows[range].last_mut().expect("there's room");
        let start = unsafe { last.memory.as_mut_ptr().add(last.bytes / 8) };
        last.bytes += bytes;
        self.bytes[range] += bytes;
        start
    }

    fn write_if_needed(&mut self, ranges: &Ranges, texts: &Texts) -> Result<()> {
        let of_rows = self.bytes.iter().sum::<usize>().max(1);
        let first = ranges.chosen.choose(self.on_disk.memory, || 1.0 + texts.bytes() as f64 / of_rows as f64);
        let before = std::mem::replace(&mut self.first, first);
        for range in first..self.bytes.len() {
            // Those that were just chosen can have far more than a block.
            let least = if range < before { *self.on_disk.options.spill.block.start() } else { ranges.block };
            if self.bytes[range] >= least {
                self.write(range, ranges)?;
            }
        }
        self.on_disk.spill.wait_for_memory(NEARLY_FULL)
    }

    /// Writes everything of a range that's in memory. The texts have to be there.
    fn write(&mut self, range: usize, ranges: &Ranges) -> Result<()> {
        let (all, on_disk) = (std::mem::take(&mut self.rows[range]), self.on_disk);
        ranges.chosen.in_memory[range].fetch_sub(all.iter().map(|rows| rows.memory.capacity() * 8).sum(), Relaxed);
        self.bytes[range] = 0;
        let (mut next, mut bytes) = (vec![], 0);
        for rows in all.into_iter().filter(|rows| rows.bytes > 0) {
            bytes += rows.bytes;
            next.push(rows);
            if bytes >= *on_disk.options.spill.block.end() {
                self.blocks[range].push(unsafe { on_disk.spill.write(std::mem::take(&mut next), on_disk.texts_at())? });
                on_disk.spill.wait_for_memory(NEARLY_FULL)?;
                bytes = 0;
            }
        }
        if bytes > 0 {
            self.blocks[range].push(unsafe { on_disk.spill.write(next, on_disk.texts_at())? });
        }
        Ok(())
    }

    /// Writes everything, also of ranges that aren't on disk otherwise. After that, nothing needs any of the texts.
    fn write_all(&mut self, ranges: &Ranges) -> Result<()> {
        (0..self.bytes.len()).filter(|range| self.bytes[*range] > 0).collect::<Vec<_>>().into_iter().try_for_each(|range| self.write(range, ranges))
    }
}

/// What all threads have of each range.
fn by_range<'a>(writers: Vec<RangeWriter<'_, 'a>>, count: usize) -> Vec<OfRange<'a>> {
    let mut all: Vec<OfRange> = (0..count).map(|_| OfRange::default()).collect();
    for writer in writers {
        for (range, (rows, blocks)) in all.iter_mut().zip(writer.rows.into_iter().zip(writer.blocks)) {
            range.rows.extend(rows);
            range.blocks.extend(blocks);
        }
    }
    all
}

/// Where sorted rows go: to a file, or here, with copies of their texts.
struct Done<'s, 'a> {
    shared: &'s Results<'a>,
    kernel: GroupKernel<'a>,
    wanted: Range<usize>,
    /// How many parts were passed on so far.
    parts: AtomicUsize,
    rows: Vec<Chunk<'a>>,
    texts: Vec<Texts<'a>>,
}

/// The result of all rows, in several parts, and their texts. It's empty if the rows [go to a file](Results::sorted_to). Each thread's rows have to be in its writer.
pub fn sorted<'a>(shared: &Results<'a>, on_disk: &SortOnDisk<'a>, writers: Vec<RangeWriter<'_, 'a>>, cancel: &Cancel) -> Result<(Vec<Vec<i64>>, Vec<Texts<'a>>)> {
    let Some(ranges) = on_disk.ranges.get() else {
        // There aren't any rows.
        return Ok((vec![], vec![]));
    };
    let all = by_range(writers, ranges.splitters.parts.len());
    let size = on_disk.order.words * 8;
    let count = all.iter().map(|range| range.bytes().0 / size).sum::<usize>();
    let end = shared.query.limit.map_or(count, |limit| limit.saturating_add(shared.query.offset).min(count));
    let mut done = Done { shared, kernel: GroupKernel::new(&on_disk.order.output), wanted: shared.query.offset.min(end)..end, parts: AtomicUsize::new(0), rows: vec![], texts: vec![] };
    let (first, parts) = (ranges.chosen.first(), ranges.chosen.parts());
    let megabytes = |bytes: u64| bytes.div_ceil(1 << 20);
    let [written, before] = on_disk.spill.written().map(megabytes);
    if first < parts {
        cancel.note(|| format!("  {} of {parts} ranges of sorted rows went to disk, {before} MB so far, and {written} after compressing them", parts - first));
    }
    pass_on(on_disk, &ranges.splitters, all, 0, 1, &mut done, cancel)?;
    // Only now, because the result counts towards the limit while there are more ranges.
    Ok((done.rows.into_iter().map(Chunk::into_numbers).collect(), done.texts))
}

/// Sorts ranges in their order. `start` is how many rows come before them, and `round` how often they were written.
fn pass_on<'a>(on_disk: &SortOnDisk<'a>, splitters: &Splitters, all: Vec<OfRange<'a>>, mut start: usize, round: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (size, threads) = (on_disk.order.words * 8, on_disk.options.threads);
    // If each thread has room for one, it takes it from start to end. Otherwise, all threads work on the same one.
    let mut small: Vec<(usize, OfRange)> = vec![];
    for (range, part) in all.into_iter().zip(&splitters.parts) {
        let (of_rows, bytes) = range.bytes();
        let (first, count) = (start, of_rows / size);
        start += count;
        if !overlap(&done.wanted, first, count) {
            continue;
        }
        let (needed, left) = (bytes + of_rows, on_disk.memory.left() / 4 * 3);
        let is_too_large = needed > left.min(on_disk.options.sort.largest_range) && !range.blocks.is_empty() && round < MOST_ROUNDS;
        if part.is_some() && !is_too_large && needed * threads <= left {
            small.push((first, range));
            continue;
        }
        sort_each(on_disk, std::mem::take(&mut small), done, cancel)?;
        if part.is_none() {
            pass_on_equal(on_disk, range, first, done, cancel)?;
        } else if is_too_large {
            split_again(on_disk, range, first, round, done, cancel)?;
        } else {
            sort_together(on_disk, range, first, done, cancel)?;
        }
    }
    sort_each(on_disk, small, done, cancel)
}

/// Each thread sorts a range on its own, and then the next one.
fn sort_each<'a>(on_disk: &SortOnDisk<'a>, ranges: Vec<(usize, OfRange<'a>)>, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    if ranges.is_empty() {
        return Ok(());
    }
    let (options, order) = (on_disk.options, on_disk.order);
    let (shared, wanted, threads) = (done.shared, &done.wanted, options.threads.min(ranges.len()));
    let sort = |start: usize, OfRange { rows, blocks }: OfRange<'a>, take: &mut dyn FnMut(Chunk<'a>) -> Result<()>| {
        let chunks = rows.into_iter().map(Ok).chain(blocks.into_iter().map(Err)).map(|piece| on_disk.rows_of(piece).map(Chunk::from_disk)).collect::<Result<Vec<_>>>()?;
        let mut kept = vec![];
        let keep = (!order.strings.is_empty()).then_some(&mut kept);
        sort_rows(shared, order, &options.sort, (chunks, keep), 1, cancel, (wanted, start), To::Next(take)).map(drop)
    };
    if let Some(to) = shared.sorted_to {
        let first = done.parts.fetch_add(ranges.len(), Relaxed);
        in_order(threads, ranges.into_iter().enumerate(), cancel, || Ok(to.writer(Stop::new(cancel), false)), |writer, (number, (start, range))| {
            writer.start_part(first + number);
            sort(start, range, &mut |made| unsafe { writer.add(&made.numbers, shared.query.width, &shared.query.columns) })?;
            writer.end_part()
        })?;
        return Ok(());
    }
    let made = in_parallel(threads, ranges.into_iter(), cancel, || Ok((vec![], Texts::new(on_disk.memory))), |(all, texts), (start, range)| {
        sort(start, range, &mut |mut made| {
            keep_texts(shared, &mut made, texts)?;
            all.push((start, made));
            Ok(())
        })
    })?;
    done.add(made);
    Ok(())
}

/// All threads read a range together and sort it.
fn sort_together<'a>(on_disk: &SortOnDisk<'a>, range: OfRange<'a>, start: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (options, order) = (on_disk.options, on_disk.order);
    let read = in_parallel(options.threads.min(range.blocks.len()).max(1), range.blocks.into_iter(), cancel, || Ok(vec![]), |all, block| {
        all.push(on_disk.spill.read(block, on_disk.texts_at())?);
        Ok(())
    })?;
    let chunks = range.rows.into_iter().chain(read.into_iter().flatten()).map(Chunk::from_disk).collect();
    // Texts are right after their rows.
    let mut kept = vec![];
    let keep = (!order.strings.is_empty()).then_some(&mut kept);
    let to = if done.shared.sorted_to.is_some() { To::File(&done.parts) } else { To::Result };
    let mut sorted = sort_rows(done.shared, order, &options.sort, (chunks, keep), options.threads, cancel, (&done.wanted, start), to)?;
    let mut texts = Texts::new(on_disk.memory);
    sorted.iter_mut().try_for_each(|(_, chunk)| keep_texts(done.shared, chunk, &mut texts))?;
    done.add(vec![(sorted, texts)]);
    Ok(())
}

/// If the order of the rows doesn't matter, they don't all have to be there at the same time.
fn pass_on_equal<'a>(on_disk: &SortOnDisk<'a>, range: OfRange<'a>, mut start: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (options, order, words) = (on_disk.options, on_disk.order, on_disk.order.words);
    let pieces = range.rows.into_iter().map(|rows| (rows.bytes, Ok(rows))).chain(range.blocks.into_iter().map(|block| (block.rows(), Err(block))));
    let mut tasks: Vec<(usize, Piece)> = vec![];
    for (bytes, piece) in pieces {
        let count = bytes / 8 / words;
        if overlap(&done.wanted, start, count) {
            tasks.push((start, piece));
        }
        start += count;
    }
    let threads = options.threads.min(tasks.len()).max(1);
    let (shared, kernel, wanted) = (done.shared, &done.kernel, &done.wanted);
    // Calls this with the rows of the result, whose texts are only there meanwhile.
    let make = |sorting: &mut Sorting, start: usize, piece: Piece<'a>, take: &mut dyn FnMut(Chunk<'a>) -> Result<()>| {
        let mut rows = Chunk::from_disk(on_disk.rows_of(piece)?);
        let task = Task { start, rows: &mut rows.numbers, known: Known::Constant, place: Place::START };
        sorting.run(task, &|start, rows| overlap(wanted, start, rows), &mut |start, sorted| {
            take(output(shared, kernel, sorted, words, wanted.start.saturating_sub(start)..wanted.end - start)?)
        })
    };
    let begin = || Sorting::new(order, &options.sort, shared.memory);
    if let Some(to) = shared.sorted_to {
        let first = done.parts.fetch_add(tasks.len(), Relaxed);
        in_order(threads, tasks.into_iter().enumerate(), cancel, || Ok((begin(), to.writer(Stop::new(cancel), false))), |(sorting, writer), (number, (start, piece))| {
            writer.start_part(first + number);
            make(sorting, start, piece, &mut |made| unsafe { writer.add(&made.numbers, shared.query.width, &shared.query.columns) })?;
            writer.end_part()
        })?;
        return Ok(());
    }
    let made = in_parallel(threads, tasks.into_iter(), cancel, || Ok((begin(), vec![], Texts::new(on_disk.memory))), |(sorting, all, texts), (start, piece)| {
        make(sorting, start, piece, &mut |mut made| {
            keep_texts(shared, &mut made, texts)?;
            all.push((start, made));
            Ok(())
        })
    })?;
    done.add(made.into_iter().map(|(_, all, texts)| (all, texts)).collect());
    Ok(())
}

/// Writes a range that's too large once more, in smaller ones.
fn split_again<'a>(on_disk: &SortOnDisk<'a>, range: OfRange<'a>, start: usize, round: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (options, words) = (on_disk.options, on_disk.order.words);
    let (of_rows, bytes) = range.bytes();
    // They should be small enough even if they aren't equally large.
    let count = ((bytes + of_rows) * 4).div_ceil(on_disk.memory.left().min(options.sort.largest_range).max(1)).clamp(4, MOST_RANGES);
    let mut blocks = range.blocks.into_iter();
    let mut first: Vec<Rows> = range.rows;
    // Blocks that were written at different times can have different rows, but reading more of them for that isn't worth it.
    while first.iter().map(|rows| rows.memory.capacity() * 8).sum::<usize>() < on_disk.memory.left() / 8
        && let Some(block) = blocks.next()
    {
        first.push(on_disk.spill.read(block, on_disk.texts_at())?);
    }
    let pieces: Vec<&[i64]> = first.iter().map(|rows| unsafe { std::slice::from_raw_parts(rows.memory.as_ptr().cast::<i64>(), rows.bytes / 8) }).filter(|rows| !rows.is_empty()).collect();
    let ranges = on_disk.split(&pieces, count, 0)?;
    let tasks = first.into_iter().map(Ok).chain(blocks.map(Err));
    let has_texts = !on_disk.order.strings.is_empty();
    // Texts are right after their rows, so they have to stay until these are written.
    let begin = || Ok((RangeWriter::new(on_disk), vec![], 0));
    let writers = in_parallel(options.threads, tasks, cancel, begin, |(writer, kept, of_kept), piece: Piece| {
        let rows = Chunk::from_disk(on_disk.rows_of(piece)?);
        writer.move_rows(&rows.numbers, &ranges)?;
        if has_texts {
            *of_kept += rows.numbers.capacity() * 8;
            kept.push(rows);
            if *of_kept > on_disk.share() {
                writer.write_all(&ranges)?;
                kept.clear();
                *of_kept = 0;
            }
            return Ok(());
        }
        drop(rows);
        for range in 0..writer.bytes.len() {
            if writer.bytes[range] >= ranges.block {
                writer.write(range, &ranges)?;
            }
        }
        on_disk.spill.wait_for_memory(NEARLY_FULL)
    })?;
    let mut all = vec![];
    for (mut writer, kept, _) in writers {
        writer.write_all(&ranges)?;
        drop(kept);
        all.push(writer);
    }
    let all = by_range(all, ranges.splitters.parts.len());
    let largest = all.iter().map(|range| range.bytes().0).max().unwrap_or(0);
    // If that hardly helped, it doesn't the next time, either. Then it just has to fit.
    let round = if largest > of_rows / 4 * 3 { MOST_ROUNDS } else { round + 1 };
    cancel.note(|| format!("  a range of {} rows was too large, and got {} smaller ones", of_rows / 8 / words, all.len()));
    pass_on(on_disk, &ranges.splitters, all, start, round, done, cancel)
}

impl<'a> Done<'_, 'a> {
    /// Adds what threads have made of the next rows, with the place of each part, and copies of its texts. Parts with the same place are in order already.
    fn add(&mut self, made: Vec<(Vec<(usize, Chunk<'a>)>, Texts<'a>)>) {
        let (all, texts): (Vec<_>, Vec<_>) = made.into_iter().unzip();
        let mut all: Vec<(usize, Chunk)> = all.into_iter().flatten().collect();
        all.sort_by_key(|(start, _)| *start);
        self.rows.extend(all.into_iter().map(|(_, chunk)| chunk));
        self.texts.extend(texts);
    }
}

/// Replaces the texts of a part of the result by copies.
fn keep_texts(shared: &Results, chunk: &mut Chunk, texts: &mut Texts) -> Result<()> {
    let columns = shared.query.columns.iter().filter(|column| column.ty.is_text());
    columns.into_iter().try_for_each(|column| unsafe { texts.keep_all(&mut chunk.numbers, shared.query.width, column.value) })
}
