//! Sorts rows that don't fit into memory.
//!
//! 1. Once most of the memory limit is in use, a sample of the rows so far gives splitters, which cut the keys into many ranges. From then on, each thread moves its rows to their ranges
//!    whenever a chunk is full. Some ranges go to disk, the last ones first, and the others stay in memory. So about as much is written as doesn't fit.
//! 2. At the end, one range after the other is read and sorted by all threads, as if it was all there is. So nothing has to be merged, and ranges that the result doesn't need aren't read.
//! 3. If a range is too large for that, for example because later rows were different, it gets splitters of its own, and its rows are written once more. If all of its rows have the same
//!    key, it doesn't have to be sorted, and is passed on block by block.

use super::{Known, Task, To, groups::Groups, output, overlap, part::Sorting, parts::{Assigned, SAMPLES, Splitters, sample}, sort_rows, by_hash::move_to_parts};
use crate::{
    Options, Result,
    copy::InTurns,
    limit::{MustFit, QueryMemory},
    rows::{Chunk, Results},
    schedule::{Cancel, in_parallel},
    sink::GroupKernel,
    spill::{Block, Rows, Spill, parts::{MOST_PARTS, OfPart, PartWriter, Piece, RowsOnDisk, Split, by_part, split_all}},
    text::Texts,
};
use compiler::{KeyEnd, Order, Output, Place, SortedGroups, Windows};
use std::{ops::Range, sync::{Mutex, OnceLock}};

/// With a `LIMIT`, threads usually only keep the best rows. If these could take more than this part of the limit, all rows are collected, because then they can go to disk.
const BEST_SHARE: usize = 4;

/// How many percent of the limit rows may have that are only sorted for their groups. What becomes of each group is there as well, before all rows are gone, and may need as much. That's groups again, which
/// go to disk with their own threshold, and they would have to write everything if the rows had taken that much already.
const MOST_FOR_GROUPS: usize = 50;

/// How many percent of the limit ranges may take while they are sorted, however much is left right then. What becomes of them can take up to [a third](crate::ResultOptions::most_stored), and the chunks that
/// threads are filling come on top.
const MOST_FOR_RANGES: usize = 40;

/// How often the same rows are written, before a range that's still too large just has to fit.
const MOST_ROUNDS: usize = 4;

/// How many blocks of a range say how it's split again. With more, reading them twice would take too long.
const MOST_BLOCKS_TO_LOOK_AT: usize = 64;

/// What all threads share for rows that are sorted, if they can go to disk.
pub struct SortOnDisk<'a> {
    order: &'a Order,
    /// What says whether rows are in the same group, if that's all that they are sorted for, or in the same partition of window functions. All rows of one have to be in the same part, so these are made by
    /// its hash, and aren't ranges.
    pub group: Option<Groups<'a>>,
    pub rows: RowsOnDisk<'a>,
    /// Once so many percent of the limit are in use, some of the rows go to disk.
    from: usize,
    /// Only once there's too little memory.
    ranges: OnceLock<Ranges>,
    starting: Mutex<()>,
}

/// How rows are split into ranges.
pub struct Ranges {
    /// `None` if the hash of the group decides.
    splitters: Option<Splitters>,
    split: Split,
    /// The splitters have addresses of these texts.
    _texts: Vec<Vec<u8>>,
    _rows: Vec<i64>,
}

// The pointers are to memory that it owns.
unsafe impl Send for Ranges {}
unsafe impl Sync for Ranges {}

impl<'a> SortOnDisk<'a> {
    /// `None` if rows with this order can't go to disk, or don't have to because few of them are kept. Window functions without `PARTITION BY` need all rows at once, and errors have addresses that
    /// only this process knows.
    pub fn new(spill: &'a Spill<'a>, output: &'a Output, options: &'a Options, memory: &'a QueryMemory) -> Option<Self> {
        let order = output.order.as_ref().filter(|order| order.windows.as_ref().is_none_or(|windows| !windows.are_in_table_order))?;
        // Each thread keeps up to twice as many of the best rows as needed.
        let best = output.limit.map_or(usize::MAX, |limit| limit.saturating_add(output.offset)).saturating_mul(2 * order.words * 8 * options.threads);
        let keeps_few = order.keeps_best && best <= memory.limit() / BEST_SHARE;
        let has_keys = |group: &KeyEnd| group.bits > 0 || group.texts > 0;
        let group = order.windows.as_ref().map(|windows| windows.levels[0]).filter(has_keys);
        // Without any, window functions go through the ranges. Then rows with the same place have to be in the same one.
        let can_go_through = |windows: &Windows| windows.reach.is_some() && windows.levels[1..].iter().all(|level| (level.bits, level.texts) == (order.key_bits, order.texts.len()));
        let in_ranges = order.first_of_each.is_none() && order.best_of_each.is_none() && order.windows.as_ref().is_none_or(can_go_through);
        let can_spill = group.is_some() || in_ranges;
        if can_spill && !keeps_few { SortOnDisk::with(spill, order, group, 100, options, memory) } else { None }
    }

    /// The same for rows that are only sorted to have those of each group next to each other.
    pub fn of_groups(spill: &'a Spill<'a>, SortedGroups { output, group, .. }: &'a SortedGroups, options: &'a Options, memory: &'a QueryMemory) -> Option<Self> {
        SortOnDisk::with(spill, output.order.as_ref()?, Some(*group), MOST_FOR_GROUPS, options, memory)
    }

    /// The rows never have more than `most` percent of the limit.
    fn with(spill: &'a Spill<'a>, order: &'a Order, group: Option<KeyEnd>, most: usize, options: &'a Options, memory: &'a QueryMemory) -> Option<Self> {
        let has_keys = |group: KeyEnd| group.bits > 0 || group.texts > 0;
        let rows = RowsOnDisk { spill, options, memory, size: order.words * 8, texts: order.strings.clone() };
        let group_of = |KeyEnd { bits, texts }| Groups { order, bits, texts };
        (group.is_none_or(has_keys) && order.errors.is_empty()).then(|| SortOnDisk { order, group: group.map(group_of), rows, from: options.spill.from.min(most), ranges: OnceLock::new(), starting: Mutex::default() })
    }

    /// How to split rows, if that's necessary by now.
    fn ranges(&self, chunks: &[Chunk<'a>]) -> Result<Option<&Ranges>> {
        let rows: Vec<&[i64]> = chunks.iter().map(|chunk| &chunk.numbers[..]).filter(|rows| !rows.is_empty()).collect();
        let memory = self.rows.memory;
        if self.ranges.get().is_none() && memory.is_over(self.from) && !rows.is_empty() {
            // Others wait, because they would only need more memory.
            let _only_one = self.starting.lock().unwrap();
            if self.ranges.get().is_none() {
                let ranges = self.split(&rows, self.rows.most_parts(), self.from)?;
                self.ranges.set(ranges).ok().expect("only one thread does that");
            }
        }
        Ok(self.ranges.get())
    }

    /// Whether any thread has moved its rows to ranges, or all have to.
    pub fn is_in_use(&self) -> bool {
        self.ranges.get().is_some() || self.from == 0
    }

    /// Once all rows are there: whether they're in ranges, or have to be, because sorting all of them at once takes too much memory. That needs a copy of them, and `more` bytes for what's made of
    /// them at the same time. Ranges that fit stay in memory, and then only one of them needs a copy at a time.
    pub fn has_ranges<'c>(&self, chunks: impl Iterator<Item = &'c Chunk<'a>> + Clone, more: usize) -> Result<bool>
    where
        'a: 'c,
    {
        if self.is_in_use() {
            return Ok(true);
        }
        let of_rows = chunks.clone().map(|chunk| chunk.numbers.len() * 8).sum::<usize>();
        let needed = of_rows + more;
        // Each row also gets the number of a part before it moves there. And a bit more, for what's only there for a moment.
        if needed + of_rows / self.rows.size * size_of::<u16>() + needed / 16 <= self.rows.memory.left() {
            return Ok(false);
        }
        let rows: Vec<&[i64]> = chunks.map(|chunk| &chunk.numbers[..]).filter(|rows| !rows.is_empty()).collect();
        let ranges = self.split(&rows, self.rows.most_parts(), self.from)?;
        self.ranges.set(ranges).ok().expect("no thread has made any");
        Ok(true)
    }

    /// Ranges for rows like these.
    fn split(&self, rows: &[&[i64]], count: usize, from: usize) -> Result<Ranges> {
        let RowsOnDisk { memory, options, .. } = self.rows;
        if self.group.is_some() {
            return Ok(Ranges { splitters: None, split: self.rows.split(count, from, usize::MAX), _texts: vec![], _rows: vec![] });
        }
        if self.order.key_bits == 0 && self.order.texts.is_empty() {
            // Such as for `row_number() OVER ()`.
            return Ok(Ranges { splitters: Some(Splitters::none()), split: self.rows.split(1, from, usize::MAX), _texts: vec![], _rows: vec![] });
        }
        let words = self.order.words;
        // With few rows, the same one comes many times, and a text can have many MB. So each one is only copied once, and only if rows are compared by it.
        let mut samples = sample(rows, words, 2 * SAMPLES * count.next_power_of_two());
        samples.dedup_by_key(|row| row.as_ptr());
        let mut numbers = samples.concat();
        let mut texts = Texts::new(memory);
        self.order.texts.iter().try_for_each(|text| unsafe { texts.keep_all(&mut numbers, words, text.at) })?;
        let pieces = [&numbers[..]];
        let splitters = if self.order.texts.is_empty() {
            Splitters::new(&pieces, self.order, count)
        } else {
            Splitters::with_texts(&pieces, self.order, Place::START, &options.sort, memory, count)
        };
        Ok(Ranges { split: self.rows.split(splitters.parts.len(), from, usize::MAX), splitters: Some(splitters), _texts: texts.into_chunks(), _rows: numbers })
    }
}

/// All parts of some rows that were split by the hash of their group, with what each thread has of them. Empty if there aren't any rows.
pub fn parts_of<'r, 'a>(on_disk: &'r SortOnDisk<'a>, writers: Vec<RangeWriter<'r, 'a>>) -> Option<(&'r Split, Vec<PartWriter<'r, 'a>>)> {
    Some((&on_disk.ranges.get()?.split, writers.into_iter().filter_map(|writer| writer.parts).collect()))
}

/// A thread's end of it.
pub struct RangeWriter<'r, 'a> {
    on_disk: &'r SortOnDisk<'a>,
    /// Once there are ranges.
    parts: Option<PartWriter<'r, 'a>>,
}

impl<'r, 'a> RangeWriter<'r, 'a> {
    pub fn new(on_disk: &'r SortOnDisk<'a>) -> Self {
        RangeWriter { on_disk, parts: None }
    }

    /// Takes all rows of the thread if there's too little memory for them, or if there was before. `texts` are theirs, and are new after that if no row has any of their addresses.
    pub fn take(&mut self, chunks: &mut Vec<Chunk<'a>>, texts: &mut Texts<'a>) -> Result<()> {
        let SortOnDisk { order, rows, .. } = self.on_disk;
        let Some(ranges) = self.on_disk.ranges(chunks)? else { return Ok(()) };
        let parts = self.parts.get_or_insert_with(|| PartWriter::new(rows, &ranges.split));
        for chunk in std::mem::take(chunks) {
            match (&ranges.splitters, &self.on_disk.group) {
                (Some(splitters), _) => move_rows(&chunk.numbers, order, splitters, parts)?,
                (None, group) => move_to_parts(&chunk.numbers, group.as_ref().expect("its hash decides"), 0, &ranges.split, parts)?,
            }
            drop(chunk);
            parts.write_if_needed(texts)?;
        }
        if !order.strings.is_empty() && ranges.split.chosen.is_in_use() && texts.bytes() > rows.share() {
            parts.write_all()?;
            *texts = Texts::with_chunks(Some(rows.collected()), rows.memory);
        }
        Ok(())
    }

    /// The same for the last rows of the thread. Ranges on disk come last, so their rows are written as well. Otherwise, a few of them would keep all of these texts until the end.
    pub fn finish(mut self, mut chunks: Vec<Chunk<'a>>, mut texts: Texts<'a>) -> Result<Self> {
        self.take(&mut chunks, &mut texts)?;
        if let Some((parts, ranges)) = self.parts.as_mut().zip(self.on_disk.ranges.get())
            && texts.bytes() > 0
        {
            parts.write_from(ranges.split.chosen.first())?;
            parts.with_texts(texts);
        }
        Ok(self)
    }
}

/// Copies rows to their ranges. They still have the same texts.
fn move_rows(rows: &[i64], order: &Order, splitters: &Splitters, parts: &mut PartWriter) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut assigned = Assigned::new(rows, order.words, splitters);
    let new: Vec<usize> = (0..splitters.parts.len()).map(|range| assigned.count(range) * order.words * 8).collect();
    let places = parts.places(&new)?;
    unsafe { assigned.distribute(rows, order.words, places) };
    Ok(())
}

/// Where sorted rows go: to a file, or here, with copies of their texts.
struct Done<'s, 'a> {
    shared: &'s Results<'a>,
    kernel: GroupKernel<'a>,
    wanted: Range<usize>,
    file: Option<InTurns<'s>>,
    rows: Vec<Chunk<'a>>,
    texts: Vec<Texts<'a>>,
}

/// The result of all rows, in several parts, and their texts. It's empty if the rows [go to a file](Results::sorted_to). Each thread's rows have to be in its writer.
pub fn sorted<'a>(shared: &Results<'a>, on_disk: &SortOnDisk<'a>, writers: Vec<RangeWriter<'_, 'a>>, cancel: &Cancel) -> Result<(Vec<Vec<i64>>, Vec<Texts<'a>>)> {
    let Some((splitters, all)) = ranges_of(on_disk, writers, "sorted rows", cancel) else { return Ok((vec![], vec![])) };
    let size = on_disk.order.words * 8;
    let count = all.iter().map(|range| range.bytes().0 / size).sum::<usize>();
    let end = shared.query.limit.map_or(count, |limit| limit.saturating_add(shared.query.offset).min(count));
    let mut done = Done { shared, kernel: GroupKernel::new(&on_disk.order.output), wanted: shared.query.offset.min(end)..end, file: shared.sorted_to.map(|to| InTurns::new(to, cancel)), rows: vec![], texts: vec![] };
    pass_on(on_disk, splitters, all, 0, 1, &mut done, cancel)?;
    // Only now, because the result counts towards the limit while there are more ranges.
    Ok((done.rows.into_iter().map(Chunk::into_numbers).collect(), done.texts))
}

/// Sorts ranges in their order. `start` is how many rows come before them, and `round` how often they were written.
fn pass_on<'a>(on_disk: &SortOnDisk<'a>, splitters: &Splitters, all: Vec<OfPart<'a>>, mut start: usize, round: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (size, threads) = (on_disk.order.words * 8, on_disk.rows.options.threads);
    // If each thread has room for one, it takes it from start to end. Otherwise, all threads work on the same one.
    let mut small: Vec<(usize, OfPart)> = vec![];
    for (range, part) in all.into_iter().zip(&splitters.parts) {
        let (of_rows, bytes) = range.bytes();
        let (first, count) = (start, of_rows / size);
        start += count;
        if !overlap(&done.wanted, first, count) {
            continue;
        }
        let memory = on_disk.rows.memory;
        let (needed, left) = (bytes + of_rows, (memory.left() / 4 * 3).min(memory.limit() / 100 * MOST_FOR_RANGES));
        let is_too_large = needed > left.min(on_disk.rows.options.sort.largest_range) && !range.blocks.is_empty() && round < MOST_ROUNDS;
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
fn sort_each<'a>(on_disk: &SortOnDisk<'a>, ranges: Vec<(usize, OfPart<'a>)>, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    if ranges.is_empty() {
        return Ok(());
    }
    let (options, order) = (on_disk.rows.options, on_disk.order);
    let (shared, wanted, threads) = (done.shared, &done.wanted, options.threads.min(ranges.len()));
    let sort = |start: usize, all: OfPart<'a>, take: &mut dyn FnMut(Chunk<'a>) -> Result<()>| {
        let chunks = all.pieces().map(|piece| on_disk.rows.rows_of(piece).map(Chunk::from_disk)).collect::<Result<Vec<_>>>()?;
        let mut kept = vec![];
        let keep = (!order.strings.is_empty()).then_some(&mut kept);
        sort_rows(shared, order, &options.sort, (chunks, keep), 1, cancel, (wanted, start), To::Next(take)).map(drop)
    };
    if let Some(file) = &done.file {
        return file.add(threads, ranges, || Ok(()), |(), writer, (start, range)| sort(start, range, &mut |made| unsafe { writer.add(&made.numbers, shared.query.width, &shared.query.columns, false) }));
    }
    let made = in_parallel(threads, ranges.into_iter(), cancel, || Ok((vec![], Texts::new(on_disk.rows.memory))), |(all, texts), (start, range)| {
        sort(start, range, &mut |mut made| {
            keep_texts(shared, &mut made, texts)?;
            all.push((start, made));
            Ok(())
        })
    })?;
    done.add(made);
    Ok(())
}

/// All threads read a part together.
pub fn read_together<'a>(on_disk: &SortOnDisk<'a>, part: OfPart<'a>, cancel: &Cancel) -> Result<Vec<Chunk<'a>>> {
    let threads = on_disk.rows.options.threads.min(part.blocks.len()).max(1);
    let read = in_parallel(threads, part.blocks.into_iter(), cancel, || Ok(vec![]), |all, block| {
        all.push(on_disk.rows.rows_of(Err(block))?);
        Ok(())
    })?;
    Ok(part.rows.into_iter().chain(read.into_iter().flatten()).map(Chunk::from_disk).collect())
}

/// Passes on the rows of one range after the other, which aren't sorted yet. `in_blocks` says whether rows with the same key don't have to come together, and `needs` how much memory some rows take, given
/// their bytes without and with their texts.
#[allow(clippy::too_many_arguments)]
pub fn each_range<'a>(
    on_disk: &SortOnDisk<'a>,
    splitters: &Splitters,
    all: Vec<OfPart<'a>>,
    round: usize,
    (in_blocks, needs): (bool, &dyn Fn(usize, usize) -> usize),
    take: &mut dyn FnMut(Vec<Chunk<'a>>) -> Result<()>,
    cancel: &Cancel,
) -> Result<()> {
    let memory = on_disk.rows.memory;
    for (range, part) in all.into_iter().zip(&splitters.parts) {
        let (of_rows, bytes) = range.bytes();
        let (needed, left) = (needs(of_rows, bytes), (memory.left() / 4 * 3).min(memory.limit() / 100 * MOST_FOR_RANGES));
        if of_rows == 0 {
            continue;
        }
        if part.is_none() && in_blocks {
            let mut some = OfPart::default();
            for piece in range.pieces() {
                let (own_rows, own) = match &piece {
                    Ok(rows) => (rows.bytes, rows.bytes),
                    Err(block) => (block.rows(), block.len()),
                };
                let (of_rows, bytes) = some.bytes();
                if of_rows > 0 && needs(of_rows + own_rows, bytes + own) > left {
                    take(read_together(on_disk, std::mem::take(&mut some), cancel)?)?;
                }
                match piece {
                    Ok(rows) => some.rows.push(rows),
                    Err(block) => some.blocks.push(block),
                }
            }
            take(read_together(on_disk, some, cancel)?)?;
        } else if part.is_some() && needed > left.min(on_disk.rows.options.sort.largest_range) && !range.blocks.is_empty() && round < MOST_ROUNDS {
            let (ranges, all, round) = split_range(on_disk, range, round, cancel)?;
            each_range(on_disk, ranges.splitters.as_ref().expect("it's sorted"), all, round, (in_blocks, needs), take, cancel)?;
        } else {
            let must_fit = (part.is_none() && needed > left).then(|| MustFit::Rows(of_rows / on_disk.rows.size, "with the same place in the order of a window function"));
            on_disk.rows.memory.needs(must_fit, || take(read_together(on_disk, range, cancel)?))?;
        }
    }
    Ok(())
}

/// What all threads have of each range. `None` if there aren't any rows.
pub fn ranges_of<'r, 'a>(on_disk: &'r SortOnDisk<'a>, writers: Vec<RangeWriter<'r, 'a>>, what: &str, cancel: &Cancel) -> Option<(&'r Splitters, Vec<OfPart<'a>>)> {
    let Ranges { splitters, split: Split { chosen, .. }, .. } = on_disk.ranges.get()?;
    let (first, parts) = (chosen.first(), chosen.parts());
    let all = by_part(writers.into_iter().filter_map(|writer| writer.parts), parts);
    if first < parts {
        let [written, before] = on_disk.rows.spill.written().map(|bytes| bytes.div_ceil(1 << 20));
        cancel.note(|| format!("  {} of {parts} ranges of {what} went to disk, {before} MB so far, and {written} after compressing them", parts - first));
    }
    Some((splitters.as_ref().expect("they're sorted"), all))
}

/// All threads read a range together and sort it.
fn sort_together<'a>(on_disk: &SortOnDisk<'a>, range: OfPart<'a>, start: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (options, order) = (on_disk.rows.options, on_disk.order);
    let chunks = read_together(on_disk, range, cancel)?;
    // Texts are right after their rows.
    let mut kept = vec![];
    let keep = (!order.strings.is_empty()).then_some(&mut kept);
    let to = done.file.as_ref().map_or(To::Result, To::File);
    let mut sorted = sort_rows(done.shared, order, &options.sort, (chunks, keep), options.threads, cancel, (&done.wanted, start), to)?;
    let mut texts = Texts::new(on_disk.rows.memory);
    sorted.iter_mut().try_for_each(|(_, chunk)| keep_texts(done.shared, chunk, &mut texts))?;
    done.add(vec![(sorted, texts)]);
    Ok(())
}

/// If the order of the rows doesn't matter, they don't all have to be there at the same time.
fn pass_on_equal<'a>(on_disk: &SortOnDisk<'a>, range: OfPart<'a>, mut start: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (options, order, words) = (on_disk.rows.options, on_disk.order, on_disk.order.words);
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
        let mut rows = Chunk::from_disk(on_disk.rows.rows_of(piece)?);
        let task = Task { start, rows: &mut rows.numbers, known: Known::Constant, place: Place::START };
        sorting.run(task, &|start, rows| overlap(wanted, start, rows), &mut |start, sorted| {
            take(output(shared, kernel, sorted, words, wanted.start.saturating_sub(start)..wanted.end - start)?)
        })
    };
    let begin = || Sorting::new(order, &options.sort, shared.memory);
    if let Some(file) = &done.file {
        return file.add(threads, tasks, || Ok(begin()), |sorting, writer, (start, piece)| {
            make(sorting, start, piece, &mut |made| unsafe { writer.add(&made.numbers, shared.query.width, &shared.query.columns, false) })
        });
    }
    let made = in_parallel(threads, tasks.into_iter(), cancel, || Ok((begin(), vec![], Texts::new(on_disk.rows.memory))), |(sorting, all, texts), (start, piece)| {
        make(sorting, start, piece, &mut |mut made| {
            keep_texts(shared, &mut made, texts)?;
            all.push((start, made));
            Ok(())
        })
    })?;
    done.add(made.into_iter().map(|(_, all, texts)| (all, texts)).collect());
    Ok(())
}

/// Copies of rows that say what a range is like, for splitting it into so many others, and their texts. Blocks that were written at different times often have different rows, such as if the table is in this
/// order already. So these are from everywhere. Blocks with some of them are read twice, but only one of them is there at a time.
fn some_rows<'a>(on_disk: &SortOnDisk<'a>, range: &OfPart<'a>, count: usize) -> Result<(Vec<i64>, Texts<'a>)> {
    let words = on_disk.order.words;
    let (mut all, mut texts) = (vec![], Texts::new(on_disk.rows.memory));
    let mut keep = |rows: &[&[i64]], count: usize| {
        let mut some = sample(rows, words, count);
        // With few rows, the same one comes many times, and a text can have many MB.
        some.dedup_by_key(|row| row.as_ptr());
        let start = all.len();
        all.extend(some.concat());
        on_disk.order.texts.iter().try_for_each(|text| unsafe { texts.keep_all(&mut all[start..], words, text.at) })
    };
    let (blocks, of_blocks) = (range.blocks.len(), range.blocks.iter().map(Block::rows).sum::<usize>());
    let some = (2 * count).min(MOST_BLOCKS_TO_LOOK_AT).min(blocks);
    let of_each = 2 * SAMPLES * count.div_ceil(some);
    for number in 0..some {
        let rows = on_disk.rows.read_again(&range.blocks[(2 * number + 1) * blocks / (2 * some)])?;
        keep(&[numbers_of(&rows)], of_each)?;
    }
    // Those in memory count as much as they have of all rows.
    let in_memory: Vec<&[i64]> = range.rows.iter().map(numbers_of).filter(|rows| !rows.is_empty()).collect();
    if !in_memory.is_empty() {
        let bytes = range.rows.iter().map(|rows| rows.bytes).sum::<usize>();
        keep(&in_memory, (of_each * some * bytes).div_ceil(of_blocks).min(of_each * some))?;
    }
    Ok((all, texts))
}

/// Writes a range that's too large once more, in smaller ones.
fn split_again<'a>(on_disk: &SortOnDisk<'a>, range: OfPart<'a>, start: usize, round: usize, done: &mut Done<'_, 'a>, cancel: &Cancel) -> Result<()> {
    let (ranges, all, round) = split_range(on_disk, range, round, cancel)?;
    pass_on(on_disk, ranges.splitters.as_ref().expect("it's sorted"), all, start, round, done, cancel)
}

/// The smaller ones of a range, and how often their rows were written by now.
fn split_range<'a>(on_disk: &SortOnDisk<'a>, range: OfPart<'a>, round: usize, cancel: &Cancel) -> Result<(Ranges, Vec<OfPart<'a>>, usize)> {
    let (options, order) = (on_disk.rows.options, on_disk.order);
    let (of_rows, bytes) = range.bytes();
    // They should be small enough even if they aren't equally large.
    let count = ((bytes + of_rows) * 4).div_ceil(on_disk.rows.memory.left().min(options.sort.largest_range).max(1)).clamp(4, MOST_PARTS);
    let (rows, _texts) = some_rows(on_disk, &range, count)?;
    let ranges = on_disk.split(&[&rows], count, 0)?;
    let splitters = ranges.splitters.as_ref().expect("it's sorted");
    let all = split_all(&on_disk.rows, &ranges.split, range.pieces(), cancel, |rows, parts| move_rows(numbers_of(rows), order, splitters, parts))?;
    let largest = all.iter().map(|range| range.bytes().0).max().unwrap_or(0);
    // If that hardly helped, it doesn't the next time, either. Then it just has to fit.
    let round = if largest > of_rows / 4 * 3 { MOST_ROUNDS } else { round + 1 };
    cancel.note(|| format!("  a range of {} rows was too large, and got {} smaller ones", of_rows / 8 / order.words, all.len()));
    Ok((ranges, all, round))
}

pub fn numbers_of<'r>(rows: &'r Rows) -> &'r [i64] {
    let words = rows.words();
    unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), words.len()) }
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
