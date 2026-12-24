//! Makes the rows of a result, from batches of the table or from groups.
//!
//! Each thread has a writer. If the result isn't sorted, the writers fill parts of it, and a `LIMIT` ends the
//! work as soon as they have enough rows together. Otherwise, they collect rows to sort. With a `LIMIT`, a
//! writer then only keeps the best ones, and generated code skips all that can't be among them anymore.
//!
//! The strings of a batch are only valid until it's done, so writers copy those of the rows that they keep. Those of groups
//! stay for longer.

use crate::{
    Error, Options, Result,
    batch::{Batch, Columns, TableKernel},
    bound::{Bound, TextBound},
    limit::{QueryMemory, Reservation},
    result::Rows,
    schedule::{Cancel, Stop},
    sink::{BATCH, NO_STATE, Sink},
    sort,
    text::Texts,
};
#[cfg(test)]
use compiler::ColumnBatch;
use compiler::{GroupState, Order, Output, TEXT_SLACK, Text, Type};
use std::sync::{
    Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering::{AcqRel, Relaxed}},
};

/// What all threads share.
pub struct Results<'a> {
    pub query: &'a Output,
    pub memory: &'a QueryMemory,
    stop: &'a Stop,
    /// How many rows are needed, including those that are skipped.
    needed: usize,
    /// How many there are, if they aren't sorted, or if there's no bound for the best ones yet.
    made: AtomicUsize,
    /// The largest first word of these, if they are sorted, or the largest start if that's text.
    largest: AtomicU64,
    largest_text: Mutex<Option<Bound>>,
    /// Whether nothing else has to be looked at once there are enough rows. An error in a group or in a sort
    /// key fails the query even if the limit would remove that row, so if there can be one, it goes on.
    can_stop: bool,
    /// The error of rows that weren't needed so far.
    failed: Mutex<Option<Error>>,
    /// Whether strings stay until there's a result, so that writers don't have to copy them.
    strings_stay: bool,
}

impl<'a> Results<'a> {
    /// For rows of a table.
    pub fn new(query: &'a Output, memory: &'a QueryMemory, stop: &'a Stop) -> Self {
        // Errors only matter if there aren't enough other rows.
        Results::with(query, memory, stop, query.order.is_none(), false)
    }

    /// For groups, whose strings have to stay until there's a result.
    pub fn of_groups(query: &'a Output, memory: &'a QueryMemory, stop: &'a Stop) -> Self {
        Results::with(query, memory, stop, false, true)
    }

    fn with(query: &'a Output, memory: &'a QueryMemory, stop: &'a Stop, any_rows: bool, strings_stay: bool) -> Self {
        Results {
            query,
            memory,
            stop,
            needed: query.limit.map_or(usize::MAX, |limit| limit.saturating_add(query.offset)),
            made: AtomicUsize::new(0),
            largest: AtomicU64::new(0),
            largest_text: Mutex::new(None),
            can_stop: any_rows || !query.can_fail,
            failed: Mutex::new(None),
            strings_stay,
        }
    }

    /// The order, if only the best rows are needed.
    fn best(&self) -> Option<&'a Order> {
        self.query.order.as_ref().filter(|order| order.keeps_best)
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
                self.stop.tighten(Bound { word: self.largest.load(Relaxed), text: None });
            }
            return;
        };
        let start = |row: &[i64]| (row[0] as u64, string(row, key.at));
        let compare = |(a_word, a): &(u64, Text), (b_word, b): &(u64, Text)| {
            let order = unsafe { a.bytes().cmp(b.bytes()) };
            a_word.cmp(b_word).then(if key.descending { order.reverse() } else { order })
        };
        let Some((word, text)) = rows.chunks_exact(order.words).map(start).max_by(compare) else { return };
        let new = Bound { word, text: Some(TextBound { text: unsafe { text.bytes() }.into(), descending: key.descending, included: true }) };
        let mut largest = self.largest_text.lock().unwrap();
        if largest.as_ref().is_none_or(|largest| largest.is_stricter(&new)) {
            *largest = Some(new);
        }
        if is_enough() {
            self.stop.tighten(largest.clone().expect("there are some rows"));
        }
    }

    /// Whether any rows are right, as long as there are enough.
    fn takes_any(&self) -> bool {
        self.query.order.is_none() && self.query.limit.is_some()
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
}

impl<'a> Chunk<'a> {
    pub fn new(numbers: usize, memory: &'a QueryMemory) -> Result<Self> {
        let reservation = memory.reserve((numbers + CHUNK_SLACK) * 8)?;
        Ok(Chunk { numbers: Vec::with_capacity(numbers + CHUNK_SLACK), starts: vec![0], _reservation: reservation })
    }

    /// How many numbers there's room for.
    fn room(&self) -> usize {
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

/// A thread's end of the result.
pub struct Writer<'a> {
    shared: &'a Results<'a>,
    /// The size of a row, in numbers.
    width: usize,
    /// Only one if just the best rows are needed.
    chunks: Vec<Chunk<'a>>,
    /// How many numbers were added since the last piece started.
    in_piece: usize,
    /// See [`GroupState::bound`].
    bound: Vec<u64>,
    /// The strings of the rows and of the bound, and where they start in a row.
    texts: Texts<'a>,
    texts_at: Vec<usize>,
}

impl<'a> Writer<'a> {
    pub fn new(shared: &'a Results<'a>) -> Self {
        let order = shared.query.order.as_ref();
        let columns = shared.query.columns.iter().filter(|column| column.ty == Type::Text).map(|column| column.value);
        Writer {
            shared,
            width: order.map_or(shared.query.width, |order| order.words),
            chunks: vec![],
            in_piece: 0,
            // For strings, that means that they aren't known.
            bound: vec![u64::MAX; order.map_or(0, |order| order.key_bits.div_ceil(64) + 2 * order.texts.len())],
            texts: Texts::new(shared.memory),
            texts_at: order.map_or_else(|| columns.collect(), |order| order.strings.clone()),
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
        let new = unsafe { state.output.offset_from(numbers.as_ptr()) as usize } - numbers.len();
        unsafe { numbers.set_len(numbers.len() + new) };
        self.in_piece += new;
        if self.shared.takes_any() {
            let Results { needed, made, .. } = self.shared;
            let new = new / self.width;
            let before = made.fetch_add(new, Relaxed);
            let kept = new.min(needed.saturating_sub(before));
            numbers.truncate(numbers.len() - (new - kept) * self.width);
            self.keep_texts(kept * self.width)?;
            if before + new >= *needed {
                self.enough();
            }
        } else if let Some(order) = self.shared.best() {
            if self.shared.stop.bound() == u64::MAX {
                self.shared.first_bound(order, &numbers[numbers.len() - new..]);
            }
            if numbers.len() / self.width >= self.shared.needed.saturating_mul(2) {
                self.tighten(order)?;
            } else {
                self.keep_texts(new)?;
            }
        } else {
            self.keep_texts(new)?;
        }
        Ok(())
    }

    /// Replaces the strings of the last rows by copies that stay.
    fn keep_texts(&mut self, numbers: usize) -> Result<()> {
        if self.shared.strings_stay {
            return Ok(());
        }
        let all = &mut self.chunks.last_mut().unwrap().numbers;
        let start = all.len() - numbers;
        self.texts_at.iter().try_for_each(|at| unsafe { self.texts.keep_all(&mut all[start..], self.width, *at) })
    }

    /// The next rows are from somewhere else.
    fn end_morsel(&mut self) {
        if let Some(chunk) = self.chunks.last_mut()
            && self.shared.best().is_none()
            && self.in_piece >= SMALL_PIECE
        {
            chunk.starts.push(chunk.numbers.len());
            self.in_piece = 0;
        }
    }

    /// For rows that can't be calculated. If others are just as good, that only matters if there aren't enough.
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
            // Starts small, for queries with few rows.
            self.chunks.push(Chunk::new(size.max((2 * last).min(LARGEST_CHUNK)), self.shared.memory)?);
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
        // Without those of the rows that were dropped. This happens after at least as many new rows, so all of the
        // copies together take at most twice as long as the first ones.
        let earlier = std::mem::replace(&mut self.texts, Texts::new(self.shared.memory));
        self.keep_texts(count)?;
        drop(earlier);

        // Rows with the same key aren't better.
        let worst = &self.chunks[0].numbers[count - self.width..];
        let mut bound = sort::key(worst, order.key_bits);
        let mut text = None;
        let has_better = if order.texts.is_empty() { sort::decrement(&mut bound) } else {
            let strings: Vec<Text> = order.texts.iter().map(|text| string(worst, text.at)).collect();
            // The best string is an empty one. In a descending order, that's never at zero, unless it's null.
            let has_better = bound.iter().any(|word| *word > 0) || strings.iter().any(|text| !text.is_empty());
            if let Some(first) = order.first_text() {
                let included = order.key_bits > 64;
                text = Some(TextBound { text: unsafe { strings[0].bytes() }.into(), descending: first.descending, included });
            }
            bound.extend(strings.iter().flat_map(|text| [text.first, text.rest]));
            has_better
        };
        if has_better {
            self.shared.stop.tighten(Bound { word: bound[0], text });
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

/// The string that starts at a word of a row.
fn string(row: &[i64], at: usize) -> Text {
    Text { first: row[at] as u64, rest: row[at + 1] as u64 }
}

/// The end of a scan for a query about rows.
pub struct Worker<'a> {
    kernel: &'a TableKernel<'a>,
    batch: Batch<'a>,
    writer: Writer<'a>,
    /// Row numbers, passed from one loop to the next.
    numbers: Vec<u32>,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Results<'a>, kernel: &'a TableKernel<'a>, batch: Batch<'a>) -> Self {
        Worker { kernel, batch, writer: Writer::new(shared), numbers: vec![0; BATCH + 8] }
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let mut needed = 0;
        let mut run = || -> Result<()> {
            let state = GroupState { bound: self.writer.bound(), ..NO_STATE };
            let left = unsafe { self.batch.start(columns, rows, &state)? };
            needed = left;
            if left == 0 {
                return Ok(());
            }
            // If nothing is filtered, generated code doesn't count the rows.
            let mut state = GroupState { rows: self.numbers.as_mut_ptr(), buffered: left as u64, ..self.writer.state(left)? };
            unsafe { self.batch.run(columns, self.kernel, &raw mut state)? };
            needed = state.buffered as usize;
            self.writer.add(&state)
        };
        let result = run();
        self.batch.end(needed);
        match result {
            Err(error @ Error::Compiler(_)) => self.writer.leave_out(error),
            result => result,
        }
    }

    fn end_morsel(&mut self) {
        self.writer.end_morsel();
    }
}

/// Puts together what all threads have.
pub fn finish(shared: &Results, workers: Vec<Worker>, options: &Options, cancel: &Cancel) -> Result<Rows> {
    collect(shared, workers.into_iter().map(|worker| worker.writer).collect(), options, cancel)
}

/// The result, from the rows that all threads made.
pub fn collect(shared: &Results, writers: Vec<Writer>, options: &Options, cancel: &Cancel) -> Result<Rows> {
    if let Some(error) = shared.failed.lock().unwrap().take()
        && shared.made.load(Relaxed) < shared.needed
    {
        return Err(error);
    }
    let Output { order, columns, width, offset, .. } = shared.query;
    let (chunks, texts): (Vec<Vec<Chunk>>, Vec<Texts>) = writers.into_iter().map(|writer| (writer.chunks, writer.texts)).unzip();
    let chunks: Vec<Chunk> = chunks.into_iter().flatten().collect();
    let parts = match order {
        Some(order) => sort::sort(shared, order, &options.sort, chunks, options.threads, cancel)?,
        None => skip(chunks.into_iter().map(|chunk| chunk.numbers).collect(), offset.saturating_mul(*width)),
    };
    // They must not move, because the rows have their addresses.
    Ok(Rows::new(columns.clone(), *width, parts, texts.into_iter().flat_map(Texts::into_chunks).collect()))
}

/// Removes this many numbers.
fn skip(mut parts: Vec<Vec<i64>>, mut numbers: usize) -> Vec<Vec<i64>> {
    while let Some(part) = parts.last_mut()
        && numbers > 0
    {
        let removed = part.len().min(numbers);
        part.truncate(part.len() - removed);
        numbers -= removed;
        if part.is_empty() {
            parts.pop();
        }
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::batch::{Filtering, Filters};
    use compiler::{Column, Kind, Pipelines, Schema};

    /// A batch where all values are the same.
    struct Repeated([i64; 8]);

    impl Columns for Repeated {
        fn all(&mut self, _: usize) -> ColumnBatch {
            ColumnBatch { values: self.0.as_ptr().cast(), valid: std::ptr::null() }
        }

        fn some(&mut self, _: usize, _: &[u32], _: bool) -> Option<ColumnBatch> {
            None
        }
    }

    /// Runs a query that fails for large values over batches with 8 rows each, and returns how many rows there are.
    fn run(end: &str, batches: &[i64]) -> Result<usize> {
        let schema = Schema { rows: 1000, columns: vec![Column::new("x", Type::Int64, false)], unsupported: vec![] };
        let query = compiler::parse(&format!("SELECT x * 4294967296 FROM t {end}"), |_| Ok::<_, Error>(schema))?;
        let pipelines = Pipelines::new(&query.plan, u32::MAX)?;
        let Kind::Rows(select) = &pipelines.kind else { panic!() };
        let (memory, cancel) = (QueryMemory::new(1 << 30), Cancel::new());
        let stop = Stop::new(&cancel);
        let shared = Results::new(&select.output, &memory, &stop);
        let (kernel, filters) = (TableKernel::new(&select.rows), Filters::new(&pipelines, [&select.rows], Filtering::Adaptive));
        let mut worker = Worker::new(&shared, &kernel, Batch::new(&filters, &pipelines.columns));
        for value in batches {
            unsafe { worker.batch(&mut Repeated([*value; 8]), 8)? };
        }
        finish(&shared, vec![worker], &Options::default(), &cancel).map(|rows| rows.len())
    }

    #[test]
    fn errors_only_count_if_rows_are_missing() {
        const BAD: i64 = 1 << 40;
        assert!(run("", &[1, 2, BAD]).is_err());
        assert!(run("OFFSET 5", &[1, 2, BAD]).is_err());
        // There are 16 rows without an error.
        for batches in [[1, 2, BAD], [BAD, 1, 2], [1, BAD, 2]] {
            assert_eq!(run("LIMIT 16", &batches).unwrap(), 16);
            assert_eq!(run("LIMIT 6 OFFSET 10", &batches).unwrap(), 6);
            assert!(run("LIMIT 17", &batches).is_err());
            assert!(run("LIMIT 6 OFFSET 11", &batches).is_err());
        }
        assert_eq!(run("LIMIT 17", &[1, 2]).unwrap(), 16);
    }
}
