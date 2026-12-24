//! Makes the rows of a result, from batches of the table or from groups.
//!
//! Each thread has a writer. If the result isn't sorted, the writers fill parts of it, and a `LIMIT` ends the
//! work as soon as they have enough rows together. Otherwise, they collect rows to sort. With a `LIMIT`, a
//! writer then only keeps the best ones, and generated code skips all that can't be among them anymore.

use crate::{
    Error, Options, Result,
    batch::{Batch, Columns, TableKernel},
    limit::{QueryMemory, Reservation},
    result::Rows,
    schedule::{Cancel, Stop},
    sink::{BATCH, NO_STATE, Sink},
    sort,
    text::Texts,
};
#[cfg(test)]
use compiler::ColumnBatch;
use compiler::{GroupState, Order, Output, Text, Type};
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
    /// The largest first word of these, if they are sorted.
    largest: AtomicU64,
    /// Whether nothing else has to be looked at once there are enough rows. An error in a group or in a sort
    /// key fails the query even if the limit would remove that row, so if there can be one, it goes on.
    can_stop: bool,
    /// The error of rows that weren't needed so far.
    failed: Mutex<Option<Error>>,
}

impl<'a> Results<'a> {
    /// `any_rows` says whether errors only matter if there aren't enough other rows.
    pub fn new(query: &'a Output, memory: &'a QueryMemory, stop: &'a Stop, any_rows: bool) -> Self {
        Results {
            query,
            memory,
            stop,
            needed: query.limit.map_or(usize::MAX, |limit| limit.saturating_add(query.offset)),
            made: AtomicUsize::new(0),
            largest: AtomicU64::new(0),
            can_stop: any_rows || !query.can_fail,
            failed: Mutex::new(None),
        }
    }

    /// The order, if only the best rows are needed.
    fn best(&self) -> Option<&'a Order> {
        self.query.order.as_ref().filter(|order| order.keeps_best)
    }

    /// Once all threads together have enough rows, others can only be better than the worst of these. That's known
    /// long before a single thread has enough to find a better bound.
    fn first_bound(&self, rows: &[i64], width: usize) {
        let Some(largest) = rows.iter().step_by(width).map(|word| *word as u64).max() else { return };
        self.largest.fetch_max(largest, Relaxed);
        // Whoever sees this number also sees the largest word from before.
        let rows = rows.len() / width;
        if self.made.fetch_add(rows, AcqRel) + rows >= self.needed {
            self.stop.tighten(self.largest.load(Relaxed));
        }
    }

    /// Whether any rows are right, as long as there are enough.
    fn takes_any(&self) -> bool {
        self.query.order.is_none() && self.query.limit.is_some()
    }
}

/// Rows, or parts of them, in 64-bit numbers.
pub struct Chunk<'a> {
    pub numbers: Vec<i64>,
    /// Where rows start that are from somewhere else in the table than those before.
    starts: Vec<usize>,
    _reservation: Reservation<'a>,
}

impl<'a> Chunk<'a> {
    pub fn new(numbers: usize, memory: &'a QueryMemory) -> Result<Self> {
        let reservation = memory.reserve(numbers * 8)?;
        Ok(Chunk { numbers: Vec::with_capacity(numbers), starts: vec![0], _reservation: reservation })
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
    /// The largest row that's still good enough.
    bound: Vec<u64>,
    /// The strings in the rows, and where they are in a row.
    texts: Texts<'a>,
    texts_at: Vec<usize>,
}

impl<'a> Writer<'a> {
    pub fn new(shared: &'a Results<'a>) -> Self {
        let order = shared.query.order.as_ref();
        Writer {
            shared,
            width: order.map_or(shared.query.width, |order| order.words),
            chunks: vec![],
            in_piece: 0,
            bound: vec![u64::MAX; order.map_or(0, |order| order.key_bits.div_ceil(64))],
            texts: Texts::new(shared.memory),
            texts_at: shared.query.columns.iter().filter(|column| column.ty == Type::Text).map(|column| column.value).collect(),
        }
    }

    /// For code that makes at most this many rows.
    pub fn state(&mut self, rows: usize) -> Result<GroupState> {
        self.make_room(rows)?;
        let output = self.chunks.last_mut().unwrap().numbers.spare_capacity_mut().as_mut_ptr().cast();
        Ok(GroupState { output, bound: self.bound(), ..NO_STATE })
    }

    /// The largest row that's still good enough. The pointer is valid until the next rows are added.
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
            for row in numbers.rchunks_exact_mut(self.width).take(kept) {
                keep_texts(row, &self.texts_at, &mut self.texts)?;
            }
            if before + new >= *needed {
                self.enough();
            }
        } else if let Some(order) = self.shared.best() {
            if self.shared.stop.bound() == u64::MAX {
                self.shared.first_bound(&numbers[numbers.len() - new..], self.width);
            }
            if numbers.len() / self.width >= self.shared.needed.saturating_mul(2) {
                self.tighten(order);
            }
        } else if self.shared.query.order.is_none() {
            for row in numbers.rchunks_exact_mut(self.width).take(new / self.width) {
                keep_texts(row, &self.texts_at, &mut self.texts)?;
            }
        }
        Ok(())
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
        let has_room = |chunk: &Chunk| chunk.numbers.capacity() - chunk.numbers.len() >= size;
        if self.chunks.last().is_some_and(has_room) {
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

    /// Only keeps the best rows, and from now on, skips those that aren't better than the worst of them.
    fn tighten(&mut self, order: &Order) {
        let numbers = &mut self.chunks[0].numbers;
        sort::select(numbers, order.words, self.shared.needed);
        let mut bound = sort::key(&numbers[numbers.len() - self.width..], order.key_bits);
        // Rows with the same key aren't better.
        if sort::decrement(&mut bound) {
            self.shared.stop.tighten(bound[0]);
            self.bound = bound;
        } else {
            self.enough();
        }
    }
}

/// Replaces the strings of a row by copies that stay.
fn keep_texts(row: &mut [i64], texts_at: &[usize], texts: &mut Texts) -> Result<()> {
    for &at in texts_at {
        let text = unsafe { texts.keep(Text { first: row[at] as u64, rest: row[at + 1] as u64 })? };
        row[at + 1] = text.rest as i64;
    }
    Ok(())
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
    let (chunks, texts): (Vec<Vec<Chunk>>, Vec<Vec<Vec<u8>>>) = writers.into_iter().map(|writer| (writer.chunks, writer.texts.into_chunks())).unzip();
    let chunks: Vec<Chunk> = chunks.into_iter().flatten().collect();
    let parts = match order {
        Some(order) => sort::sort(shared, order, &options.sort, chunks, options.threads, cancel)?,
        None => skip(chunks.into_iter().map(|chunk| chunk.numbers).collect(), offset.saturating_mul(*width)),
    };
    // They must not move, because the rows have their addresses.
    Ok(Rows::new(columns.clone(), *width, parts, texts.into_iter().flatten().collect()))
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
        let shared = Results::new(&select.output, &memory, &stop, true);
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
