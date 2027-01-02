//! Makes the rows of a result, from batches of the table or from groups.
//!
//! Each thread has a writer. If the result isn't sorted, the writers fill parts of it and remember which morsel each row is
//! from, so that the result can have the order of the table. A `LIMIT` ends the work as soon as they have the first rows
//! together, or for groups, any rows. Otherwise, they collect rows to sort. With a `LIMIT`, a writer then only keeps the best
//! ones, and generated code skips all that can't be among them anymore.
//!
//! The strings of a batch are only valid until it's done, so writers copy those of the rows that they keep. Those of groups
//! stay for longer.

use crate::{
    Error, Options, Result,
    batch::{Batch, Columns, OfTable, TableKernel},
    best::Best,
    broken::fail,
    bound::{Bound, of_text},
    copy::{InTurns, RowWriter, Target},
    first::FirstRows,
    kernels::compile,
    limit::{QueryMemory, Reservation},
    recursion::MakesRows,
    result::{Piece, Rows},
    schedule::{Cancel, Stop, in_parallel},
    sink::{BATCH, NO_STATE, Sink},
    sort::{self, on_disk::{RangeWriter, SortOnDisk, sorted}},
    spill::Rows as OnDiskRows,
    text::Texts,
};
use backend::Kernel;
#[cfg(test)]
use compiler::ColumnBatch;
use compiler::{Bytes, FirstOfGroups, GroupState, Order, Output, PLACES_IN_MORSEL, TEXT_SLACK, Windows};
use std::{
    collections::BinaryHeap,
    mem::ManuallyDrop,
    ops::Range,
    sync::{Arc, Mutex, atomic::{AtomicU64, AtomicUsize, Ordering::{AcqRel, Relaxed}}},
};

/// How many rows threads can put together with others after each batch.
const FEW: usize = 1000;

/// What all threads share.
pub struct Results<'a> {
    pub query: &'a Output,
    pub memory: &'a QueryMemory,
    stop: &'a Stop,
    /// How many rows are needed, including those that are skipped.
    needed: usize,
    /// If these are the first ones of a table, or of several.
    first: Option<FirstRows<'a>>,
    /// How many there are, if any groups are enough, or if there's no bound for the best rows yet.
    made: AtomicUsize,
    /// The largest first word of these, if they are sorted, or the largest start if that's text.
    largest: AtomicU64,
    largest_text: Mutex<Option<Bound>>,
    /// If only [few rows](FEW) are needed, sorted by a number: the first words of the best ones of all threads.
    best_words: Option<Mutex<BinaryHeap<u64>>>,
    /// Whether nothing else has to be looked at once there are enough rows. An error in a group or in a sort
    /// key fails the query even if the limit would remove that row, so if there can be one, it goes on.
    can_stop: bool,
    /// The error of groups that weren't needed so far.
    failed: Mutex<Option<Error>>,
    /// Whether strings stay until there's a result, so that writers don't have to copy them.
    strings_stay: bool,
    /// How many numbers all writers have together, if they leave out rows.
    collected: AtomicUsize,
    /// If only the best rows of each partition are needed.
    best_of_each: Option<Kernel>,
    /// If the rows go to a file right away, and don't become a result.
    pub to: Option<&'a dyn Target>,
    /// The same once they're sorted, or once all window functions are calculated. Only one of them is there.
    pub sorted_to: Option<&'a dyn Target>,
    pub windows_to: Option<&'a dyn Target>,
    /// If rows that are sorted can go to disk.
    on_disk: Option<&'a SortOnDisk<'a>>,
    /// How many parts of the groups have gone there. Their order doesn't matter.
    parts: AtomicUsize,
}

impl<'a> Results<'a> {
    /// For rows of a table. See [`FirstRows::new`] for `only_if_few`.
    pub fn new(query: &'a Output, memory: &'a QueryMemory, stop: &'a Stop, only_if_few: Option<usize>) -> Self {
        let is_first = query.order.is_none() && query.limit.is_some();
        let results = Results::with(query, memory, stop, false);
        Results { first: is_first.then(|| FirstRows::new(results.needed, stop, only_if_few)), ..results }
    }

    /// The rows go to a file right away, or part by part once they're sorted or have their window functions.
    pub fn going_to(self, to: Option<&'a dyn Target>) -> Self {
        let sorted_to = to.filter(|_| self.query.order.as_ref().is_some_and(|order| order.windows.is_none()));
        let is_part = self.query.limit.is_some() || self.query.offset > 0;
        let windows_to = to.filter(|_| self.windows().is_some() && !is_part);
        let to = to.filter(|to| self.query.order.is_none() && (!is_part || to.can_leave_out()));
        to.into_iter().for_each(|to| to.only(self.query.offset..self.needed));
        Results { to, sorted_to, windows_to, ..self }
    }

    pub fn with_disk(self, on_disk: Option<&'a SortOnDisk<'a>>) -> Self {
        Results { on_disk, ..self }
    }

    /// How many numbers a chunk has at most.
    fn largest_chunk(&self) -> usize {
        self.on_disk.map_or(LARGEST_CHUNK, |on_disk| on_disk.rows.collected() / 8)
    }

    /// For groups. `strings_stay` says whether their strings do until there's a result.
    pub fn of_groups(query: &'a Output, memory: &'a QueryMemory, stop: &'a Stop, strings_stay: bool) -> Self {
        Results::with(query, memory, stop, strings_stay)
    }

    fn with(query: &'a Output, memory: &'a QueryMemory, stop: &'a Stop, strings_stay: bool) -> Self {
        Results {
            query,
            memory,
            stop,
            needed: query.limit.map_or(usize::MAX, |limit| limit.saturating_add(query.offset)),
            first: None,
            made: AtomicUsize::new(0),
            largest: AtomicU64::new(0),
            largest_text: Mutex::new(None),
            best_words: query.order.as_ref().filter(|order| order.first_text().is_none() && query.limit.is_some_and(|limit| limit.saturating_add(query.offset) <= FEW)).map(|_| Mutex::default()),
            can_stop: !query.can_fail,
            failed: Mutex::new(None),
            strings_stay,
            collected: AtomicUsize::new(0),
            best_of_each: query.order.as_ref().and_then(|order| order.best_of_each.as_ref()).map(|best| compile(|| best.generate())),
            to: None,
            sorted_to: None,
            windows_to: None,
            on_disk: None,
            parts: AtomicUsize::new(0),
        }
    }

    /// The order, if only the best rows are needed.
    fn best(&self) -> Option<&'a Order> {
        self.query.order.as_ref().filter(|order| order.keeps_best && self.on_disk.is_none())
    }

    /// If the result has window functions.
    fn windows(&self) -> Option<(&'a Order, &'a Windows)> {
        let order = self.query.order.as_ref()?;
        Some((order, order.windows.as_ref()?))
    }

    /// Puts the best rows of all threads together, so that the worst of these is a bound for the others. A thread on its own would need far more rows for that.
    fn share_best(&self, best: &Mutex<BinaryHeap<u64>>, rows: &[i64], words: usize) {
        let bound = self.stop.bound();
        let mut better = rows.iter().step_by(words).map(|word| *word as u64).filter(|word| *word < bound).peekable();
        if better.peek().is_none() {
            return;
        }
        let mut best = best.lock().unwrap();
        for word in better {
            if best.len() < self.needed {
                best.push(word);
            } else if let Some(mut worst) = best.peek_mut().filter(|worst| word < **worst) {
                *worst = word;
            }
        }
        if let Some(worst) = best.peek().filter(|_| best.len() == self.needed) {
            self.stop.tighten(0, Some(Bound { word: *worst, text: None }));
        }
    }

    /// Once all threads together have enough rows, others can only be better than the worst of these. That's known
    /// long before a single thread has enough to find a better bound.
    fn first_bound(&self, order: &Order, rows: &[i64]) {
        let count = rows.len() / order.words;
        // Whoever sees this number also sees the largest row from before.
        let is_enough = || self.made.fetch_add(count, AcqRel) + count >= self.needed;
        let Some(key) = order.first_text() else {
            let Some(largest) = rows.iter().step_by(order.words).map(|word| *word as u64).max() else { return };
            self.largest.fetch_max(largest, Relaxed);
            if is_enough() {
                self.stop.tighten(0, Some(Bound { word: self.largest.load(Relaxed), text: None }));
            }
            return;
        };
        let start = |row: &[i64]| (row[0] as u64, string(row, key.at));
        let compare = |(a_word, a): &(u64, Bytes), (b_word, b): &(u64, Bytes)| {
            let order = unsafe { a.bytes().cmp(b.bytes()) };
            a_word.cmp(b_word).then(if key.descending { order.reverse() } else { order })
        };
        let Some((word, text)) = rows.chunks_exact(order.words).map(start).max_by(compare) else { return };
        let new = Bound { word, text: Some(of_text(unsafe { text.bytes() }, order)) };
        let mut largest = self.largest_text.lock().unwrap();
        if largest.as_ref().is_none_or(|largest| largest.is_stricter(&new)) {
            *largest = Some(new);
        }
        if is_enough() {
            self.stop.tighten(0, Some(largest.clone().expect("there are some rows")));
        }
    }

    /// Whether any groups are right, as long as there are enough.
    fn takes_any(&self) -> bool {
        self.query.order.is_none() && self.query.limit.is_some() && self.first.is_none()
    }
}

/// Kernels can read this many numbers after a string that's part of a row.
const CHUNK_SLACK: usize = TEXT_SLACK / 8;

/// Rows, or parts of them, in 64-bit numbers.
pub struct Chunk<'a> {
    pub numbers: Vec<i64>,
    /// Where rows start that are from somewhere else in the table than those before.
    starts: Vec<usize>,
    _reservation: Reservation<'a>,
    /// See [`OnDiskRows::texts`].
    _texts: Option<Arc<Texts<'a>>>,
}

impl<'a> Chunk<'a> {
    pub fn new(numbers: usize, memory: &'a QueryMemory) -> Result<Self> {
        let reservation = memory.reserve((numbers + CHUNK_SLACK) * 8)?;
        Ok(Chunk { numbers: Vec::with_capacity(numbers + CHUNK_SLACK), starts: vec![0], _reservation: reservation, _texts: None })
    }

    /// Rows that were on disk, or are the same as if they had been. Their texts are there for as long as they are.
    pub fn from_disk(OnDiskRows { memory, bytes, reservation, texts }: OnDiskRows<'a>) -> Self {
        let mut memory = ManuallyDrop::new(memory);
        let numbers = unsafe { Vec::from_raw_parts(memory.as_mut_ptr().cast(), bytes / 8, memory.capacity()) };
        Chunk { numbers, starts: vec![0], _reservation: reservation, _texts: texts }
    }

    /// Without the reservation.
    pub fn into_numbers(self) -> Vec<i64> {
        self.numbers
    }

    /// How many numbers there's room for.
    pub fn room(&self) -> usize {
        self.numbers.capacity() - self.numbers.len() - CHUNK_SLACK
    }

    /// Splits the rows into pieces of at most this many numbers, which has to be a multiple of their size. All rows
    /// of a piece are from the same part of the table.
    pub fn pieces(&mut self, most: usize) -> impl Iterator<Item = &mut [i64]> {
        let ends = self.starts[1..].iter().copied().chain([self.numbers.len()]);
        let mut rest = &mut self.numbers[..];
        self.starts.iter().zip(ends).flat_map(move |(start, end)| {
            let (piece, after) = std::mem::take(&mut rest).split_at_mut(end - start);
            rest = after;
            piece.chunks_mut(most)
        })
    }
}

/// How many numbers a morsel or several of them need to have, so that they become a piece.
const SMALL_PIECE: usize = 1 << 12;

/// The largest size of a new chunk, in numbers, unless a single batch needs more.
const LARGEST_CHUNK: usize = 1 << 17;

/// Once all writers together have this many numbers, they look for rows to leave out. Sorting all rows at the end, with all threads, is faster.
/// So this is only for keeping queries from needing more and more memory.
const MANY: usize = (256 << 20) / 8;

/// They also do once this much of the memory is in use, in percent. Finding the rows that aren't needed takes as much as all of them again, and [up to a quarter](crate::sort) of that in addition. So
/// it would be too late at half of it.
const WHILE_THERE_IS_ROOM: usize = 40;

/// A thread's end of the result.
pub struct Writer<'a> {
    shared: &'a Results<'a>,
    /// The size of a row, in numbers.
    width: usize,
    /// Only one if just the best rows are needed.
    chunks: Vec<Chunk<'a>>,
    /// If only the first rows of each group are needed: with how many numbers it's worth it to look for others.
    leave_out_at: usize,
    was_worth_it: bool,
    /// The same for the best rows of each partition, how many rows of the current morsel came so far, and how many were replaced since all strings
    /// were copied.
    best: Option<Best<'a>>,
    in_morsel: u64,
    replaced: usize,
    /// How many numbers were added since the last piece started.
    in_piece: usize,
    /// The number of the current morsel and, if rows aren't sorted, where those of each morsel are.
    morsel: usize,
    pieces: Vec<(usize, Piece)>,
    /// See [`GroupState::bound`].
    bound: Vec<u64>,
    /// The strings of the rows and of the bound, and where they start in a row.
    texts: Texts<'a>,
    texts_at: Vec<usize>,
    /// The same for errors.
    errors_at: Vec<usize>,
    /// Whether strings of groups don't stay, although they usually do.
    copies_texts: bool,
    /// See [`Results::to`].
    file: Option<Box<dyn RowWriter + Send + 'a>>,
    /// See [`Results::on_disk`].
    ranges: Option<RangeWriter<'a, 'a>>,
}

impl<'a> Writer<'a> {
    pub fn new(shared: &'a Results<'a>) -> Self {
        let order = shared.query.order.as_ref();
        let columns = shared.query.columns.iter().filter(|column| column.ty.is_text()).map(|column| column.value);
        Writer {
            shared,
            width: order.map_or(shared.query.width, |order| order.words),
            chunks: vec![],
            leave_out_at: if order.is_some_and(|order| order.first_of_each.is_some()) { LARGEST_CHUNK } else { usize::MAX },
            was_worth_it: true,
            best: order.and_then(|order| order.best_of_each.as_ref()).zip(shared.best_of_each.as_ref()).map(|(of, kernel)| Best::new(of, unsafe { kernel.function() }, shared.memory)),
            in_morsel: 0,
            replaced: 0,
            in_piece: 0,
            morsel: 0,
            pieces: vec![],
            // For strings, that means that they aren't known.
            bound: vec![u64::MAX; order.map_or(0, |order| order.key_bits.div_ceil(64) + 2 * order.texts.len())],
            texts: Texts::with_chunks(shared.on_disk.map(|on_disk| on_disk.rows.collected()), shared.memory),
            texts_at: order.map_or_else(|| columns.collect(), |order| order.strings.clone()),
            errors_at: order.map_or(vec![], |order| order.errors.clone()),
            copies_texts: !shared.strings_stay,
            file: shared.to.map(|to| to.writer(shared.stop.clone(), shared.query.limit.is_some() || shared.query.offset > 0)),
            ranges: shared.on_disk.map(RangeWriter::new),
        }
    }

    /// For code that makes at most this many rows.
    pub fn state(&mut self, rows: usize) -> Result<GroupState> {
        self.make_room(rows)?;
        let output = self.chunks.last_mut().unwrap().numbers.spare_capacity_mut().as_mut_ptr().cast();
        Ok(GroupState { output, bound: self.bound(), ..NO_STATE })
    }

    /// See [`GroupState::bound`]. The pointer is valid until the next rows are added.
    fn bound(&mut self) -> *const u64 {
        let best = self.shared.stop.bound();
        if self.bound.first().is_some_and(|word| best < *word) {
            self.bound.fill(u64::MAX);
            self.bound[0] = best;
        }
        self.bound.as_ptr()
    }

    /// Adds the rows that were written with this state. Copies their strings, so they aren't needed anymore afterwards.
    pub fn add(&mut self, state: &GroupState) -> Result<()> {
        let numbers = &mut self.chunks.last_mut().unwrap().numbers;
        let start = numbers.len();
        let new = unsafe { state.output.offset_from(numbers.as_ptr()) as usize } - start;
        unsafe { numbers.set_len(start + new) };
        self.in_piece += new;
        if self.shared.query.order.is_none() {
            let Results { needed, made, first, .. } = self.shared;
            let new = new / self.width;
            let before = if self.shared.takes_any() { made.fetch_add(new, Relaxed) } else { 0 };
            let kept = new.min(needed.saturating_sub(before));
            numbers.truncate(start + kept * self.width);
            if let Some(file) = &mut self.file {
                unsafe { file.add(&numbers[start..], self.width, &self.shared.query.columns, !self.copies_texts)? };
                numbers.truncate(start);
            } else {
                self.add_piece(start);
                self.keep_texts(kept * self.width)?;
            }
            if let Some(first) = first {
                first.add(self.morsel, kept);
            } else if before + new >= *needed {
                self.enough();
            }
        } else if self.best.is_some() {
            self.keep_best(start)?;
        } else if self.shared.windows().is_some() {
            // The order of the table decides about rows with the same place.
            self.add_piece(start);
            self.keep_texts(new)?;
        } else if let Some(order) = self.shared.best() {
            let rows = &numbers[numbers.len() - new..];
            if let Some(best) = &self.shared.best_words {
                self.shared.share_best(best, rows, order.words);
            } else if self.shared.stop.bound() == u64::MAX {
                self.shared.first_bound(order, rows);
            }
            if numbers.len() / self.width >= self.shared.needed.saturating_mul(2) {
                self.tighten(order)?;
            } else {
                self.keep_texts(new)?;
            }
        } else if let Some(order) = &self.shared.query.order
            && let Some(of) = order.first_of_each
            && self.leave_out_at < usize::MAX
            && self.has_to_leave_out(new)
        {
            self.leave_out_others(order, of)?;
        } else {
            self.keep_texts(new)?;
        }
        Ok(())
    }

    /// Only keeps those of the last rows that can be among the best ones of their partition.
    fn keep_best(&mut self, start: usize) -> Result<()> {
        let (numbers, width) = (&mut self.chunks.last_mut().unwrap().numbers, self.width);
        let best = self.best.as_mut().expect("this is only for these");
        let position = (self.morsel as u64) << 32 | self.in_morsel;
        self.in_morsel += ((numbers.len() - start) / width) as u64;
        let kept = best.add(&mut numbers[start..], position)?;
        numbers.truncate(start + kept);
        if self.copies_texts && !(self.texts_at.is_empty() && self.errors_at.is_empty()) {
            for row in best.replaced() {
                let row = unsafe { std::slice::from_raw_parts_mut(*row, width) };
                keep_texts(&mut self.texts, row, width, &self.texts_at, &self.errors_at)?;
                self.replaced += 1;
            }
        }
        self.add_piece(start);
        self.keep_texts(kept)?;
        // The strings of rows that were replaced are still there. Copying all others takes about as long as copying these did.
        if self.replaced >= LARGEST_CHUNK.max(self.count_numbers() / width) {
            let earlier = std::mem::replace(&mut self.texts, Texts::new(self.shared.memory));
            self.chunks.iter_mut().try_for_each(|chunk| keep_texts(&mut self.texts, &mut chunk.numbers, width, &self.texts_at, &self.errors_at))?;
            drop(earlier);
            self.replaced = 0;
        }
        Ok(())
    }

    pub fn chunks(&self) -> &[Chunk<'a>] {
        &self.chunks
    }

    /// How much memory its texts take.
    pub fn text_bytes(&self) -> usize {
        self.texts.bytes()
    }

    fn count_rows(&self) -> usize {
        self.count_numbers() / self.width
    }

    fn count_numbers(&self) -> usize {
        self.chunks.iter().map(|chunk| chunk.numbers.len()).sum()
    }

    /// Whether rows have to be left out, given how many numbers were just added.
    fn has_to_leave_out(&self, new: usize) -> bool {
        let all = self.shared.collected.fetch_add(new, Relaxed) + new;
        (all >= MANY || self.shared.memory.is_over(WHILE_THERE_IS_ROOM)) && self.count_numbers() >= self.leave_out_at
    }

    /// Only keeps the first rows of each group. The strings of the last rows don't have a copy yet.
    fn leave_out_others(&mut self, order: &Order, of: FirstOfGroups) -> Result<()> {
        let before = self.count_numbers();
        let kept = sort::firsts(self.shared, order, of, std::mem::take(&mut self.chunks))?;
        let left = kept.numbers.len();
        self.shared.collected.fetch_sub(before - left, Relaxed);
        self.chunks.push(kept);
        self.in_piece = left;
        self.replace_texts(left)?;
        // Next time, at least half of them are new, so that all of this takes at most about twice as long as sorting each row once. If it
        // wasn't worth it twice in a row, it won't be.
        let is_worth_it = left <= before / 4 * 3;
        self.leave_out_at = match (is_worth_it, self.was_worth_it) {
            (true, _) => LARGEST_CHUNK.max(2 * left),
            (false, true) => 4 * before,
            (false, false) => usize::MAX,
        };
        self.was_worth_it = is_worth_it;
        Ok(())
    }

    /// Makes new copies of the strings of all rows, and drops the ones from before. So there are none anymore of rows that were left out.
    fn replace_texts(&mut self, numbers: usize) -> Result<()> {
        let earlier = std::mem::replace(&mut self.texts, Texts::new(self.shared.memory));
        self.keep_texts(numbers)?;
        drop(earlier);
        Ok(())
    }

    /// Remembers which morsel the rows from here on are from.
    fn add_piece(&mut self, start: usize) {
        let (part, end) = (self.chunks.len() - 1, self.chunks.last().unwrap().numbers.len());
        match self.pieces.last_mut() {
            Some((morsel, piece)) if *morsel == self.morsel && piece.part == part => piece.numbers.end = end,
            _ => self.pieces.push((self.morsel, Piece { part, numbers: start..end })),
        }
    }

    /// Replaces the strings of the last rows by copies that stay.
    fn keep_texts(&mut self, numbers: usize) -> Result<()> {
        if !self.copies_texts {
            return Ok(());
        }
        let all = &mut self.chunks.last_mut().unwrap().numbers;
        let start = all.len() - numbers;
        keep_texts(&mut self.texts, &mut all[start..], self.width, &self.texts_at, &self.errors_at)
    }

    /// All rows, and the strings that they have the addresses of.
    pub fn into_rows(self) -> (Vec<Chunk<'a>>, Texts<'a>) {
        (self.chunks, self.texts)
    }

    /// See [`MakesRows`].
    fn forget(&mut self) {
        // The last one is the largest.
        self.chunks.drain(..self.chunks.len().saturating_sub(1));
        if let Some(chunk) = self.chunks.last_mut() {
            chunk.numbers.clear();
            chunk.starts.truncate(1);
        }
        self.pieces.clear();
        self.in_piece = 0;
    }

    fn start_morsel(&mut self, number: usize) {
        self.morsel = self.shared.stop.start_morsel(number);
        self.in_morsel = 0;
        if let Some(file) = &mut self.file {
            file.start_part(self.morsel);
        }
    }

    /// Copies the strings of the next groups. From then on, it does that with all of them, because when it leaves out rows, it only keeps copies.
    pub fn copy_texts(&mut self) {
        self.copies_texts = true;
    }

    /// The next rows are for some groups that have nothing to do with the ones before.
    pub fn start_groups(&mut self) {
        if let Some(file) = &mut self.file {
            file.start_part(self.shared.parts.fetch_add(1, Relaxed));
        }
    }

    pub fn end_groups(&mut self) -> Result<()> {
        self.file.as_mut().map_or(Ok(()), |file| file.end_part())
    }

    /// The next rows are from somewhere else.
    fn end_morsel(&mut self) {
        if let Some(file) = &mut self.file {
            file.end_part().unwrap_or_else(|error| fail(error));
        }
        if let Some(first) = &self.shared.first {
            first.end_morsel(self.morsel);
        }
        if let Some(chunk) = self.chunks.last_mut()
            && self.shared.best().is_none()
            && self.in_piece >= SMALL_PIECE
        {
            chunk.starts.push(chunk.numbers.len());
            self.in_piece = 0;
        }
    }

    /// For groups that can't be calculated. If others are just as good, that only matters if there aren't enough.
    pub fn leave_out(&self, error: Error) -> Result<()> {
        if !self.shared.takes_any() {
            return Err(error);
        }
        *self.shared.failed.lock().unwrap() = Some(error);
        Ok(())
    }

    fn enough(&self) {
        if self.shared.can_stop {
            self.shared.stop.enough();
        }
    }

    fn make_room(&mut self, rows: usize) -> Result<()> {
        let size = rows * self.width;
        if self.chunks.last().is_some_and(|chunk| chunk.room() >= size) {
            return Ok(());
        }
        let last = self.chunks.last().map_or(0, |chunk| chunk.numbers.capacity());
        if self.shared.best().is_none() {
            if let Some(ranges) = &mut self.ranges {
                ranges.take(&mut self.chunks, &mut self.texts)?;
                // It has the addresses of rows, and these may be gone. So for each group, it starts again.
                if let Some(best) = self.best.as_mut().filter(|_| self.chunks.is_empty()) {
                    best.clear();
                }
            }
            // Starts small, for queries with few rows.
            self.chunks.push(Chunk::new(size.max((2 * last).min(self.shared.largest_chunk())), self.shared.memory)?);
            return Ok(());
        }
        let mut larger = Chunk::new((2 * last).max(2 * size), self.shared.memory)?;
        larger.numbers.extend(self.chunks.pop().map_or(vec![], |chunk| chunk.numbers));
        self.chunks.push(larger);
        Ok(())
    }

    /// Only keeps the best rows, and from now on, skips those that aren't better than the worst of them. The strings of the
    /// last rows don't have a copy yet, so that only those that stay get one.
    fn tighten(&mut self, order: &Order) -> Result<()> {
        let numbers = &mut self.chunks[0].numbers;
        sort::select(numbers, order, self.shared.needed);
        let count = numbers.len();
        // This happens after at least as many new rows, so all of the copies together take at most twice as long as the first ones.
        self.replace_texts(count)?;

        // Rows with the same key aren't better.
        let worst = &self.chunks[0].numbers[count - self.width..];
        let mut bound = sort::key(worst, order.key_bits);
        let mut text = None;
        let has_better = if order.texts.is_empty() { sort::decrement(&mut bound) } else {
            let strings: Vec<Bytes> = order.texts.iter().map(|text| string(worst, text.at)).collect();
            // The best string is an empty one. In a descending order, that's never at zero, unless it's null.
            let has_better = bound.iter().any(|word| *word > 0) || strings.iter().any(|text| !text.is_empty());
            if order.first_text().is_some() {
                text = Some(of_text(unsafe { strings[0].bytes() }, order));
            }
            bound.extend(strings.iter().flat_map(|text| [text.first, text.rest]));
            has_better
        };
        if has_better {
            self.shared.stop.tighten(0, Some(Bound { word: bound[0], text }));
        } else {
            self.enough();
        }
        // If they are strings, the ones of the bound before don't exist anymore.
        if has_better || !order.texts.is_empty() {
            self.bound = bound;
        }
        Ok(())
    }
}

/// Replaces the strings of some rows by copies that stay.
fn keep_texts(texts: &mut Texts, rows: &mut [i64], width: usize, texts_at: &[usize], errors_at: &[usize]) -> Result<()> {
    texts_at.iter().try_for_each(|at| unsafe { texts.keep_all(rows, width, *at) })?;
    errors_at.iter().try_for_each(|at| unsafe { texts.keep_errors(rows, width, *at) })
}

/// The string that starts at a word of a row.
fn string(row: &[i64], at: usize) -> Bytes {
    Bytes { first: row[at] as u64, rest: row[at + 1] as u64 }
}

/// The end of a scan for a query about rows.
pub struct Worker<'a> {
    tables: &'a [OfTable<'a, TableKernel<'a>>],
    kernel: &'a TableKernel<'a>,
    batch: Batch<'a>,
    pub writer: Writer<'a>,
    /// Row numbers, passed from one loop to the next.
    numbers: Vec<u32>,
    /// The number of the next row, see [`GroupState::place`].
    place: u64,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Results<'a>, tables: &'a [OfTable<'a, TableKernel<'a>>]) -> Self {
        let mut worker = Worker { tables, kernel: &tables[0].kernels, batch: tables[0].batch(), writer: Writer::new(shared), numbers: vec![0; BATCH + 8], place: 0 };
        worker.start_table(0);
        worker
    }
}

impl Sink for Worker<'_> {
    fn start_table(&mut self, number: usize) {
        let table = &self.tables[number];
        let batch = table.batch();
        (self.kernel, self.batch) = (&table.kernels, if self.writer.shared.first.is_some() { batch.ending_at_errors() } else { batch });
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let (mut needed, place) = (0, self.place);
        self.place += rows as u64;
        let mut run = || -> Result<()> {
            let state = GroupState { bound: self.writer.bound(), ..NO_STATE };
            let left = unsafe { self.batch.start(columns, rows, &state)? };
            needed = left;
            if left == 0 {
                return Ok(());
            }
            let (state, numbers) = (self.writer.state(left)?, self.numbers.as_mut_ptr());
            // If nothing is filtered, generated code doesn't count the rows.
            let left_rows = self.batch.left_rows().map_or(NO_STATE.left, |rows| rows.as_ptr());
            let state = |rows| GroupState { rows: numbers, buffered: rows as u64, place, left: left_rows, ..state };
            let state = unsafe { self.batch.run_rows(columns, self.kernel, state)? };
            needed = state.buffered as usize;
            self.writer.add(&state)
        };
        let result = run();
        self.batch.end(needed);
        if let Some(first) = &self.writer.shared.first {
            first.filtered(rows, needed);
        }
        if let (Some(first), Some(error)) = (&self.writer.shared.first, self.batch.take_error()) {
            first.fail(self.writer.morsel, error);
        }
        result
    }

    fn start_morsel(&mut self, number: usize) {
        self.writer.start_morsel(number);
        self.place = (self.writer.morsel as u64) << PLACES_IN_MORSEL;
    }

    fn skip_rows(&mut self, rows: usize) {
        self.place += rows as u64;
    }

    fn ends_at_errors(&self) -> bool {
        self.writer.shared.first.is_some()
    }

    fn fail(&mut self, error: Error) -> Result<()> {
        let Some(first) = &self.writer.shared.first else { return Err(error) };
        first.fail(self.writer.morsel, error);
        Ok(())
    }

    fn end_morsel(&mut self) {
        self.writer.end_morsel();
    }
}

impl MakesRows for Worker<'_> {
    fn pieces(&self) -> Vec<(usize, &[i64])> {
        let Writer { pieces, chunks, .. } = &self.writer;
        pieces.iter().map(|(morsel, piece)| (*morsel, &chunks[piece.part].numbers[piece.numbers.clone()])).collect()
    }

    fn forget(&mut self) {
        self.writer.forget();
    }

    fn take_texts(&mut self) -> Vec<Vec<u8>> {
        std::mem::replace(&mut self.writer.texts, Texts::new(self.writer.shared.memory)).into_chunks()
    }
}

/// Puts together what all threads have.
pub fn finish(shared: &Results, workers: Vec<Worker>, options: &Options, cancel: &Cancel) -> Result<Rows> {
    // With a limit, they are already sorted while they are made.
    if shared.query.limit.is_none() && let Some(recorder) = cancel.recorder() {
        recorder.finish_reading(workers.iter().map(|worker| worker.writer.count_rows()).sum());
    }
    collect(shared, workers.into_iter().map(|worker| worker.writer).collect(), options, cancel)
}

/// The result, from the rows that all threads made.
pub fn collect(shared: &Results, writers: Vec<Writer>, options: &Options, cancel: &Cancel) -> Result<Rows> {
    if let Some(error) = shared.failed.lock().unwrap().take()
        && shared.made.load(Relaxed) < shared.needed
    {
        return Err(error);
    }
    if let Some(first) = &shared.first {
        if first.are_too_many() {
            return Err(Error::TooMany);
        }
        if let Some(error) = first.error() {
            return Err(error);
        }
    }
    // The result of window functions is there before their rows are gone. It's even there twice if it goes somewhere: here, until all of it is made, and there.
    let times = if shared.windows().is_none() { 0 } else if shared.windows_to.is_some() { 2 } else { 1 };
    let made = || times * shared.query.width * 8 * writers.iter().map(Writer::count_rows).sum::<usize>();
    if let Some(on_disk) = shared.on_disk
        && on_disk.has_ranges(writers.iter().flat_map(|writer| &writer.chunks), made())?
    {
        return sorted_on_disk(shared, on_disk, writers, options, cancel);
    }
    let (mut chunks, mut pieces, mut texts) = (vec![], vec![], vec![]);
    for mut writer in writers {
        writer.file.as_mut().map_or(Ok(()), |file| file.pass_on_rest())?;
        let before = chunks.len();
        pieces.extend(writer.pieces.into_iter().map(|(morsel, piece)| (morsel, Piece { part: before + piece.part, ..piece })));
        chunks.extend(writer.chunks);
        texts.push(writer.texts);
    }
    let Output { order, columns, width, offset, .. } = shared.query;
    // All rows of a morsel are from the same thread, which has them in order.
    pieces.sort_by_key(|(morsel, _)| *morsel);
    let pieces = pieces.into_iter().map(|(_, piece)| piece).collect();
    if let Some((order, windows)) = shared.windows() {
        let (chunks, pieces) = sort::windows(&sort::Calculation::new(shared, order, windows), &options.sort, (chunks, None), pieces, options.threads, cancel)?;
        let texts: Vec<Vec<u8>> = texts.into_iter().flat_map(Texts::into_chunks).collect();
        if let Some(to) = shared.windows_to {
            let count = pieces.iter().map(|piece| piece.numbers.len()).sum::<usize>() / width;
            PassingOn::new(shared, Some(to), cancel).add(chunks, pieces, true, options.threads)?;
            to.keep_texts(count, texts)?;
            return Ok(Rows::new(columns.clone(), *width, vec![], vec![]));
        }
        let rows = Rows::new(columns.clone(), *width, chunks.into_iter().map(Chunk::into_numbers).collect(), texts);
        return Ok(rows.in_order(pieces).slice(*offset..shared.needed));
    }
    let parts = match order {
        Some(order) => sort::sort(shared, order, &options.sort, chunks, options.threads, cancel)?,
        None => chunks.into_iter().map(|chunk| chunk.numbers).collect(),
    };
    // They must not move, because the rows have their addresses.
    let rows = Rows::new(columns.clone(), *width, parts, texts.into_iter().flat_map(Texts::into_chunks).collect());
    if order.is_some() {
        return Ok(rows);
    }
    Ok(rows.in_order(pieces).slice(*offset..shared.needed))
}

/// What each thread has left goes to its ranges as well.
pub fn to_ranges<'a>(writers: Vec<Writer<'a>>, threads: usize, cancel: &Cancel) -> Result<Vec<RangeWriter<'a, 'a>>> {
    let done = in_parallel(threads.min(writers.len()).max(1), writers.into_iter(), cancel, || Ok(vec![]), |done, writer| {
        done.push(writer.ranges.expect("all writers have one").finish(writer.chunks, writer.texts)?);
        Ok(())
    })?;
    Ok(done.into_iter().flatten().collect())
}

/// How many numbers a thread passes on as one part, unless it's the last one.
const PART: usize = 1 << 17;

/// Passes on rows of the result that are there already, some of them at a time. They go somewhere else, or they stay here, with copies of their texts.
pub struct PassingOn<'t, 'a> {
    shared: &'t Results<'a>,
    file: Option<InTurns<'t>>,
    rows: Vec<Chunk<'a>>,
    texts: Texts<'a>,
}

impl<'t, 'a> PassingOn<'t, 'a> {
    pub fn new(shared: &'t Results<'a>, to: Option<&'t dyn Target>, cancel: &'t Cancel) -> Self {
        PassingOn { shared, file: to.map(|to| InTurns::new(to, cancel)), rows: vec![], texts: Texts::new(shared.memory) }
    }

    /// The next rows, in the order of these pieces. `texts_stay` is about theirs, see [`Target::keep_texts`].
    pub fn add(&mut self, chunks: Vec<Chunk<'a>>, pieces: Vec<Piece>, texts_stay: bool, threads: usize) -> Result<()> {
        let Output { columns, width, .. } = self.shared.query;
        let Some(file) = &self.file else {
            let mut all = Chunk::new(pieces.iter().map(|piece| piece.numbers.len()).sum(), self.shared.memory)?;
            pieces.into_iter().for_each(|Piece { part, numbers }| all.numbers.extend_from_slice(&chunks[part].numbers[numbers]));
            columns.iter().filter(|column| column.ty.is_text()).try_for_each(|column| unsafe { self.texts.keep_all(&mut all.numbers, *width, column.value) })?;
            self.rows.push(all);
            return Ok(());
        };
        // Each chunk is gone once all of its pieces were passed on.
        let chunks: Vec<Arc<Chunk>> = chunks.into_iter().map(Arc::new).collect();
        let mut parts: Vec<Vec<(Arc<Chunk>, Range<usize>)>> = vec![];
        let mut room = 0;
        for Piece { part, numbers } in pieces {
            if room == 0 {
                parts.push(vec![]);
                room = PART;
            }
            room = room.saturating_sub(numbers.len());
            parts.last_mut().expect("there's one").push((chunks[part].clone(), numbers));
        }
        drop(chunks);
        file.add(threads, parts, || Ok(()), |(), writer, pieces| {
            pieces.into_iter().try_for_each(|(chunk, numbers)| unsafe { writer.add(&chunk.numbers[numbers], *width, columns, texts_stay) })
        })
    }

    /// The rows that stayed here, and their texts.
    pub fn finish(self) -> (Vec<Vec<i64>>, Vec<Texts<'a>>) {
        // Only now, because they count towards the limit while there are more.
        (self.rows.into_iter().map(Chunk::into_numbers).collect(), vec![self.texts])
    }
}

/// The same if some rows are on disk.
fn sorted_on_disk<'a>(shared: &Results<'a>, on_disk: &'a SortOnDisk<'a>, writers: Vec<Writer<'a>>, options: &Options, cancel: &Cancel) -> Result<Rows> {
    let ranges = to_ranges(writers, options.threads, cancel)?;
    let (parts, texts) = match shared.windows() {
        Some((order, windows)) => {
            let calculation = sort::Calculation::new(shared, order, windows);
            if on_disk.group.is_some() { sort::windows_in_parts(calculation, on_disk, ranges, cancel)? } else { sort::windows_in_ranges(&calculation, on_disk, ranges, cancel)? }
        }
        None => sorted(shared, on_disk, ranges, cancel)?,
    };
    let rows = Rows::new(shared.query.columns.clone(), shared.query.width, parts, texts.into_iter().flat_map(Texts::into_chunks).collect());
    // Sorted rows are only the ones that are needed.
    Ok(if shared.windows().is_some() && rows.len() > 0 { rows.slice(shared.query.offset..shared.needed) } else { rows })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::Filtering;
    use compiler::{Column, Facts, Kind, Pipelines, Schema, Type};

    /// A batch where all values are the same.
    struct Repeated([i64; 8]);

    impl Columns for Repeated {
        fn all(&mut self, _: usize) -> Result<ColumnBatch> {
            Ok(ColumnBatch { values: self.0.as_ptr().cast(), valid: std::ptr::null() })
        }

        fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
            Ok(None)
        }
    }

    /// Runs a query that fails for large values over batches with 8 rows each, and returns how many rows there are.
    fn run(limit: Option<usize>, offset: usize, batches: &[i64]) -> Result<usize> {
        let schema = Schema::new(["x"], Facts::exact(1000, vec![Column::any(Type::Int64, false)]));
        let limit = limit.map_or(String::new(), |limit| format!("LIMIT {limit}"));
        let query = compiler::parse(&format!("SELECT x * 4294967296 FROM t {limit}"), |_| Ok::<_, Error>(schema.clone()))?;
        let mut pipelines = Pipelines::new(&query.plan, compiler::Hashing::default())?;
        // The planner would calculate this later, only for the rows that aren't skipped.
        if let Kind::Rows(select) = &mut pipelines.kind {
            select.output.offset = offset;
        }
        let Kind::Rows(select) = &pipelines.kind else { panic!() };
        let (memory, cancel) = (QueryMemory::new(1 << 30), Cancel::new());
        let stop = Stop::new(&cancel);
        let shared = Results::new(&select.output, &memory, &stop, None);
        let tables = [OfTable::new(&pipelines.scan, TableKernel::new(&select.rows), [&select.rows], Filtering::Adaptive, &memory)];
        let mut worker = Worker::new(&shared, &tables);
        for (number, value) in batches.iter().enumerate() {
            worker.start_morsel(number);
            unsafe { worker.batch(&mut Repeated([*value; 8]), 8)? };
            worker.end_morsel();
        }
        finish(&shared, vec![worker], &Options::default(), &cancel).map(|rows| rows.len())
    }

    #[test]
    fn errors_only_count_if_their_row_is_needed() {
        const BAD: i64 = 1 << 40;
        assert!(run(None, 0, &[1, 2, BAD]).is_err());
        assert!(run(None, 5, &[1, 2, BAD]).is_err());
        assert_eq!(run(Some(16), 0, &[1, 2, BAD]).unwrap(), 16);
        assert_eq!(run(Some(6), 10, &[1, 2, BAD]).unwrap(), 6);
        assert!(run(Some(17), 0, &[1, 2, BAD]).is_err());
        assert!(run(Some(6), 11, &[1, 2, BAD]).is_err());
        assert_eq!(run(Some(8), 0, &[1, BAD, 2]).unwrap(), 8);
        assert!(run(Some(9), 0, &[1, BAD, 2]).is_err());
        assert!(run(Some(1), 0, &[BAD, 1, 2]).is_err());
        assert_eq!(run(Some(17), 0, &[1, 2]).unwrap(), 16);
    }
}
