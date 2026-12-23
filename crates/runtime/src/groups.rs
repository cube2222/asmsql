//! Queries with groups.
//!
//! 1. Each thread groups its rows in a small hash table. When that's full, its groups move to
//!    partitions, which are chosen by the first bits of the key's hash. If few of the rows shared a
//!    group, the thread sends the next ones straight to the partitions, and then tries the table again.
//! 2. Once all rows are read, each partition is merged by one thread. No other partition has groups
//!    with the same keys. Groups that are still in the threads' tables are merged from there. If a
//!    partition has too many groups for the cache, it's split into smaller ones first.
//!
//! Generated code does all of the work on rows and groups. This makes sure that it has the memory.

use crate::{
    Error, Options, Result,
    kernels::compile,
    result::Rows,
    schedule::{Cancel, run_workers},
    sink::{BATCH, BatchKernel, Sink},
};
use backend::Kernel;
use compiler::{ColumnBatch, DONE, FieldType, GroupState, Grouping, Layout, Pipeline, PipelineFn, SUM_OVERFLOW};
use std::{
    ops::Range,
    ptr::null_mut,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

/// How queries with groups run. Anything but the default is only for tests and experiments.
#[derive(Clone, Debug)]
pub struct GroupOptions {
    pub strategy: Strategy,
    /// The largest size of a thread's table, in bytes.
    pub table_size: usize,
    /// Partitions are split if merging them takes a larger table than this, in bytes, so that they stay
    /// in the cache.
    pub merge_size: usize,
    /// Which bits of the hashes to use.
    pub hash_mask: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Strategy {
    /// Decides between the other two, for each thread.
    Adaptive,
    /// Always groups rows in the thread's table first.
    Aggregate,
    /// Always sends rows straight to the partitions.
    Partition,
}

impl Default for GroupOptions {
    fn default() -> Self {
        GroupOptions { strategy: Strategy::Adaptive, table_size: 1 << 20, merge_size: 1 << 19, hash_mask: u32::MAX }
    }
}

/// How many bits of the hash choose the partition in the first phase.
const PARTITION_BITS: usize = 8;
/// With at least this many groups per 100 rows in a full table, it isn't worth having.
const FEW_SHARED: usize = 70;
/// How many rows then go straight to the partitions, per row that was in the table. Rows that come later
/// can be different.
const TRY_AGAIN: usize = 32;
/// A thread's table starts with this many slots, and has at least as many.
const START_SLOTS: usize = 4 * BATCH;
/// How many groups a partition should have at least, if there's a choice.
const SMALL_PARTITION: usize = 4096;
/// The most bits for choosing a partition, including the first ones. There can't be more partitions than a
/// thread's table has slots.
const MAX_BITS: usize = START_SLOTS.ilog2() as usize;

/// A part of all groups: those whose hash starts with a number that has this many bits.
#[derive(Clone, Copy, Debug)]
struct Part {
    number: usize,
    bits: usize,
}

impl Part {
    const ALL: Part = Part { number: 0, bits: 0 };

    /// One of the smaller parts if this is split, by its number among them.
    fn split(self, bits: usize, number: usize) -> Part {
        Part { number: self.number << bits | number, bits: self.bits + bits }
    }
}

/// How much memory groups take, over all threads.
struct Memory {
    used: AtomicUsize,
    limit: usize,
}

impl Memory {
    fn reserve(&self, bytes: usize) -> Result<Reservation<'_>> {
        let reservation = Reservation { memory: self, bytes };
        let used = self.used.fetch_add(bytes, Relaxed) + bytes;
        if used > self.limit { Err(Error::GroupMemory(self.limit)) } else { Ok(reservation) }
    }
}

/// A part of the memory, which is given back on drop.
struct Reservation<'a> {
    memory: &'a Memory,
    bytes: usize,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.memory.used.fetch_sub(self.bytes, Relaxed);
    }
}

/// The code of a pipeline over groups.
struct GroupKernel<'a> {
    pipeline: &'a Pipeline,
    kernel: OnceLock<Kernel>,
}

impl<'a> GroupKernel<'a> {
    fn new(pipeline: &'a Pipeline) -> Self {
        GroupKernel { pipeline, kernel: OnceLock::new() }
    }

    /// # Safety
    /// There must be this many groups or slots, and the state has to be what the pipeline needs.
    unsafe fn run(&self, groups: *const u8, count: usize, state: &mut GroupState) -> u64 {
        let kernel = self.kernel.get_or_init(|| compile(|| self.pipeline.generate(false)));
        unsafe { kernel.function::<PipelineFn>()(groups, count, (&raw mut *state).cast()) }
    }
}

/// What all threads share.
pub struct Groups<'a> {
    query: &'a Grouping,
    options: &'a Options,
    memory: Memory,
    aggregate: BatchKernel<'a>,
    aggregate_new: BatchKernel<'a>,
    partition_rows: BatchKernel<'a>,
    partition_groups: GroupKernel<'a>,
    merge: GroupKernel<'a>,
    result: GroupKernel<'a>,
}

impl<'a> Groups<'a> {
    pub fn new(query: &'a Grouping, options: &'a Options) -> Self {
        Groups {
            query,
            options,
            memory: Memory { used: AtomicUsize::new(0), limit: options.group_memory },
            aggregate: BatchKernel::new(&query.aggregate),
            aggregate_new: BatchKernel::new(&query.aggregate_new),
            partition_rows: BatchKernel::new(&query.partition_rows),
            partition_groups: GroupKernel::new(&query.partition_groups),
            merge: GroupKernel::new(&query.merge),
            result: GroupKernel::new(&query.result),
        }
    }

    fn layout(&self) -> &'a Layout {
        &self.query.aggregate.layout
    }

    /// Adds groups to a table, which must have room for them. Only those that belong to the part.
    ///
    /// # Safety
    /// There must be this many groups or slots.
    unsafe fn merge(&self, groups: *const u8, count: usize, table: &mut Table, part: Part) {
        let mut state = GroupState { partition: part.number as u64, partition_shift: 32 - part.bits as u64, ..table.state(part) };
        let status = unsafe { self.merge.run(groups, count, &mut state) };
        assert_eq!(status, DONE);
        table.used = state.used as usize;
    }

    /// Moves everything to a table that is twice as large.
    fn grow<'b>(&'b self, table: &mut Table<'b>, part: Part) -> Result<()> {
        let mut larger = self.table(2 * table.slots)?;
        unsafe { self.merge(table.pointer(0), table.slots, &mut larger, part) };
        *table = larger;
        Ok(())
    }

    /// Appends groups to partitions.
    ///
    /// # Safety
    /// There must be this many groups or slots.
    unsafe fn partition<'b>(&'b self, groups: *const u8, count: usize, partitions: &mut Partitions<'b>) -> Result<()> {
        let size = self.layout().size;
        for start in (0..count).step_by(BATCH) {
            let count = BATCH.min(count - start);
            partitions.make_room(count, size, &self.memory)?;
            let status = unsafe { self.partition_groups.run(groups.add(start * size), count, &mut partitions.state()) };
            assert_eq!(status, DONE);
        }
        Ok(())
    }

    fn table(&self, slots: usize) -> Result<Table<'_>> {
        assert!(slots.is_power_of_two());
        let words = (slots * self.layout().size).div_ceil(8);
        let reservation = self.memory.reserve(words * 8)?;
        // Memory that the operating system provides is zero already.
        Ok(Table { layout: self.layout(), memory: vec![0; words], slots, used: 0, _reservation: reservation })
    }
}

const NO_STATE: GroupState = GroupState {
    slots: null_mut(),
    slots_end: null_mut(),
    shift: 0,
    mask: 0,
    used: 0,
    partitions: null_mut(),
    partition_shift: 0,
    partition_mask: 0,
    partition: 0,
    hashes: null_mut(),
    rows: null_mut(),
    buffered: 0,
    output: null_mut(),
};

/// A hash table. The slots are in the order of the hashes, so each partition has its own part of it.
struct Table<'a> {
    layout: &'a Layout,
    /// Zeros where a slot is empty. Can be larger than what is in use.
    memory: Vec<u64>,
    /// How many slots are in use, a power of two.
    slots: usize,
    used: usize,
    _reservation: Reservation<'a>,
}

impl Table<'_> {
    fn bytes(&self) -> usize {
        self.memory.len() * 8
    }

    /// Whether at least half of the slots stay empty after adding this many groups.
    fn has_room(&self, groups: usize) -> bool {
        (self.used + groups) * 2 <= self.slots
    }

    fn pointer(&self, slot: usize) -> *const u8 {
        debug_assert!(slot < self.slots);
        unsafe { self.memory.as_ptr().cast::<u8>().add(slot * self.layout.size) }
    }

    fn clear(&mut self) {
        let words = (self.slots * self.layout.size).div_ceil(8);
        self.memory[..words].fill(0);
        self.used = 0;
    }

    /// For generated code. All groups belong to the part, so the first bits of their hashes are the same.
    fn state(&mut self, part: Part) -> GroupState {
        let slots = self.memory.as_mut_ptr().cast::<u8>();
        GroupState {
            slots,
            slots_end: unsafe { slots.add(self.slots * self.layout.size) },
            shift: (32 - part.bits).saturating_sub(self.slots.ilog2() as usize) as u64,
            mask: self.slots as u64 - 1,
            used: self.used as u64,
            ..NO_STATE
        }
    }

    fn is_empty(&self, slot: usize) -> bool {
        let marker = &self.layout.fields[self.layout.marker];
        let marker_at = unsafe { self.pointer(slot).add(marker.offset) };
        match marker.ty {
            FieldType::Int64 => unsafe { marker_at.cast::<u64>().read() == 0 },
            _ => unsafe { marker_at.cast::<u32>().read() == 0 },
        }
    }

    /// The slots that can have groups of a part.
    fn part(&self, part: Part) -> [Range<usize>; 3] {
        let size = self.slots >> part.bits;
        let own = part.number * size..(part.number + 1) * size;
        if part.bits == 0 {
            return [own, 0..0, 0..0];
        }
        // Groups whose slot was taken are in one of the next ones, without a gap. After the last slot
        // comes the first.
        let first_empty = |mut slots: Range<usize>| slots.find(|&slot| self.is_empty(slot));
        match first_empty(own.end..self.slots) {
            Some(end) => [own.clone(), own.end..end, 0..0],
            None => [own.clone(), own.end..self.slots, 0..first_empty(0..self.slots).expect("half of the slots are empty")],
        }
    }
}

/// Groups in no particular order.
struct Chunk<'a> {
    memory: Vec<u64>,
    /// In bytes.
    used: usize,
    _reservation: Reservation<'a>,
}

/// Groups of a single thread, split by some bits of their hash.
struct Partitions<'a> {
    /// The first of these bits, and how many there are.
    skip: usize,
    bits: usize,
    /// For each partition, where the next group goes, and the end of the memory for it. That's always in
    /// its last chunk.
    next: Vec<*mut u8>,
    end: Vec<*mut u8>,
    chunks: Vec<Vec<Chunk<'a>>>,
}

// The pointers are to memory that it owns.
unsafe impl Send for Partitions<'_> {}

impl<'a> Partitions<'a> {
    fn new(skip: usize, bits: usize) -> Self {
        let none = || vec![null_mut(); 1 << bits];
        Partitions { skip, bits, next: none(), end: none(), chunks: (0..1 << bits).map(|_| vec![]).collect() }
    }

    /// Makes sure that this many groups fit into every partition.
    fn make_room(&mut self, groups: usize, size: usize, memory: &'a Memory) -> Result<()> {
        let bytes = groups * size;
        for p in 0..self.next.len() {
            if self.end[p] as usize - self.next[p] as usize >= bytes {
                continue;
            }
            self.close(p);
            // Starts small, for queries with few groups.
            let chunks = &mut self.chunks[p];
            let capacity = (BATCH * size * 2) << chunks.len().min(3);
            let reservation = memory.reserve(capacity)?;
            let mut chunk = Chunk { memory: Vec::with_capacity(capacity.div_ceil(8)), used: 0, _reservation: reservation };
            self.next[p] = chunk.memory.as_mut_ptr().cast();
            self.end[p] = unsafe { self.next[p].add(capacity) };
            chunks.push(chunk);
        }
        Ok(())
    }

    /// Sets the size of the last chunk.
    fn close(&mut self, partition: usize) {
        if let Some(chunk) = self.chunks[partition].last_mut() {
            chunk.used = self.next[partition] as usize - chunk.memory.as_ptr() as usize;
        }
    }

    /// For generated code.
    fn state(&mut self) -> GroupState {
        GroupState {
            partitions: self.next.as_mut_ptr(),
            partition_shift: (32 - self.skip - self.bits) as u64,
            partition_mask: (1 << self.bits) - 1,
            ..NO_STATE
        }
    }

    /// The groups in each partition.
    fn finish(&mut self) -> &mut [Vec<Chunk<'a>>] {
        (0..self.next.len()).for_each(|p| self.close(p));
        &mut self.chunks
    }

    /// Removes all groups, but keeps some of the memory.
    fn clear(&mut self) {
        for (p, chunks) in self.chunks.iter_mut().enumerate() {
            // The last one is the largest.
            chunks.drain(..chunks.len().saturating_sub(1));
            self.next[p] = chunks.last_mut().map_or(null_mut(), |chunk| chunk.memory.as_mut_ptr().cast());
        }
    }
}

/// The first phase of a thread.
pub struct Worker<'a> {
    shared: &'a Groups<'a>,
    table: Table<'a>,
    partitions: Option<Partitions<'a>>,
    /// How many of the next rows go straight to the partitions.
    direct: usize,
    /// How many rows are in the table's groups.
    rows: usize,
    /// For passing rows from one loop to the next.
    hashes: Vec<u32>,
    numbers: Vec<u32>,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Groups<'a>) -> Result<Self> {
        let table = shared.table(START_SLOTS)?;
        let direct = if shared.options.groups.strategy == Strategy::Partition { usize::MAX } else { 0 };
        let buffer = || vec![0; BATCH + 8];
        Ok(Worker { shared, table, partitions: None, direct, rows: 0, hashes: buffer(), numbers: buffer() })
    }

    /// Makes room in the table, or decides not to use it for a while.
    fn full(&mut self) -> Result<()> {
        let options = &self.shared.options.groups;
        if self.table.bytes() * 2 <= options.table_size {
            return self.shared.grow(&mut self.table, Part::ALL);
        }
        if options.strategy == Strategy::Adaptive && self.table.used * 100 >= self.rows * FEW_SHARED {
            self.direct = self.rows * TRY_AGAIN;
        }
        let Worker { shared, table, .. } = self;
        let partitions = self.partitions.get_or_insert_with(|| Partitions::new(0, PARTITION_BITS));
        unsafe { shared.partition(table.pointer(0), table.slots, partitions)? };
        table.clear();
        self.rows = 0;
        Ok(())
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut [ColumnBatch], rows: usize) -> Result<()> {
        while self.direct == 0 && !self.table.has_room(rows) {
            self.full()?;
        }
        let Worker { shared, table, .. } = self;
        let direct = self.direct > 0;
        let (kernel, mut state) = if direct {
            let partitions = self.partitions.get_or_insert_with(|| Partitions::new(0, PARTITION_BITS));
            partitions.make_room(rows, shared.layout().size, &shared.memory)?;
            (&shared.partition_rows, partitions.state())
        } else {
            // Once a table was full, a good part of the rows start a new group.
            let kernel = if self.partitions.is_some() { &shared.aggregate_new } else { &shared.aggregate };
            (kernel, table.state(Part::ALL))
        };
        (state.hashes, state.rows) = (self.hashes.as_mut_ptr(), self.numbers.as_mut_ptr());
        let status = unsafe { kernel.run(columns, rows, &raw mut state) };
        assert_eq!(status, DONE);
        if direct {
            self.direct = self.direct.saturating_sub(state.buffered as usize);
        } else {
            table.used = state.used as usize;
            self.rows += state.buffered as usize;
        }
        Ok(())
    }
}

/// The second phase of a thread.
struct Merger<'a> {
    shared: &'a Groups<'a>,
    table: Table<'a>,
    /// About how many different groups there are in total, going by the last part. Hashes spread them
    /// evenly, while a single group can have most of the rows.
    groups: usize,
    /// For splitting a part. Kept for the next one, because new memory is expensive.
    split: Partitions<'a>,
    output: Vec<i64>,
    parts: Vec<(Vec<i64>, Reservation<'a>)>,
}

impl<'a> Merger<'a> {
    /// Merges a part, whose groups are in the chunks and in the threads' tables.
    fn run(&mut self, part: Part, chunks: Vec<Chunk<'a>>, tables: &[Table]) -> Result<()> {
        // The estimate can be wrong, so it may only turn out while merging that this is too much for the
        // cache.
        let limit = self.shared.options.groups.merge_size;
        let table_size = |expected: usize| expected * 2 * self.table.layout.size;
        let can_split = part.bits < MAX_BITS && !chunks.is_empty();
        let tries = !can_split || table_size(self.expected(part, &chunks, tables)) <= limit;
        if tries && self.merge(part, &chunks, tables, if can_split { limit } else { usize::MAX })? {
            return self.finish(part);
        }

        let (shared, size) = (self.shared, self.table.layout.size);
        let parts = (self.expected(part, &chunks, tables) * 2 * size).div_ceil(limit);
        let bits = (parts.next_power_of_two().ilog2() as usize).clamp(1, MAX_BITS - part.bits);
        if (self.split.skip, self.split.bits) != (part.bits, bits) {
            self.split = Partitions::new(part.bits, bits);
        }
        for chunk in chunks {
            unsafe { shared.partition(chunk.memory.as_ptr().cast(), chunk.used / size, &mut self.split)? };
        }
        self.split.finish();
        for number in 0..1 << bits {
            let (part, chunks) = (part.split(bits, number), std::mem::take(&mut self.split.chunks[number]));
            self.merge(part, &chunks, tables, usize::MAX)?;
            self.finish(part)?;
            self.split.chunks[number] = chunks;
        }
        self.split.clear();
        Ok(())
    }

    /// About how many different groups a part has.
    fn expected(&self, part: Part, chunks: &[Chunk], tables: &[Table]) -> usize {
        let in_chunks = chunks.iter().map(|c| c.used / self.table.layout.size).sum::<usize>();
        let in_tables = tables.iter().map(|t| t.used).sum::<usize>() >> part.bits;
        in_chunks.min(self.groups >> part.bits) + in_tables
    }

    /// Fills the table with the groups of a part, and returns whether they fit in one with at most `limit`
    /// bytes.
    fn merge(&mut self, part: Part, chunks: &[Chunk], tables: &[Table], limit: usize) -> Result<bool> {
        self.start_table(self.expected(part, chunks, tables))?;
        let size = self.table.layout.size;
        let ranges = tables.iter().flat_map(|table| table.part(part).map(|range| (table, range)));
        let from_tables = ranges.filter(|(_, range)| !range.is_empty()).map(|(table, range)| (table.pointer(range.start), range.len()));
        let from_chunks = chunks.iter().map(|chunk| (chunk.memory.as_ptr().cast(), chunk.used / size));
        let (all, mut merged) = (chunks.iter().map(|chunk| chunk.used / size).sum::<usize>(), 0);
        for (groups, count) in from_tables.chain(from_chunks) {
            for start in (0..count).step_by(BATCH) {
                let count = BATCH.min(count - start);
                while !self.table.has_room(count) {
                    if self.table.slots * 2 * size > limit {
                        // As if the rest had as many different ones.
                        self.groups = (self.table.used * all.div_ceil(merged)) << part.bits;
                        return Ok(false);
                    }
                    self.shared.grow(&mut self.table, part)?;
                }
                unsafe { self.shared.merge(groups.add(start * size), count, &mut self.table, part) };
                merged += count;
            }
        }
        Ok(true)
    }

    /// Prepares an empty table for about this many groups.
    fn start_table(&mut self, groups: usize) -> Result<()> {
        let slots = ((groups + BATCH) * 2).next_power_of_two();
        if slots * self.table.layout.size > self.table.bytes() {
            self.table = self.shared.table(slots)?;
            return Ok(());
        }
        self.table.slots = slots;
        self.table.clear();
        Ok(())
    }

    /// Turns the merged groups of a part into rows of the result.
    fn finish(&mut self, part: Part) -> Result<()> {
        self.groups = self.table.used << part.bits;
        self.output.clear();
        self.output.reserve(self.table.used * self.shared.query.cells);
        let output = self.output.as_mut_ptr();
        let mut state = GroupState { output, ..NO_STATE };
        match unsafe { self.shared.result.run(self.table.pointer(0), self.table.slots, &mut state) } {
            SUM_OVERFLOW => return Err(compiler::Error::SumOverflow.into()),
            status => assert_eq!(status, DONE),
        }
        unsafe { self.output.set_len(state.output.offset_from(output) as usize) };
        if !self.output.is_empty() {
            let reservation = self.shared.memory.reserve(self.output.len() * 8)?;
            self.parts.push((self.output.clone(), reservation));
        }
        Ok(())
    }
}

/// Merges what all threads have, and returns the result.
pub fn finish(shared: &Groups, workers: Vec<Worker>, cancel: &Cancel) -> Result<Rows> {
    let mut tables = vec![];
    let mut chunks: Vec<Vec<Chunk>> = (0..1 << PARTITION_BITS).map(|_| vec![]).collect();
    let mut partitioned = false;
    for worker in workers {
        tables.push(worker.table);
        if let Some(mut partitions) = worker.partitions {
            partitioned = true;
            chunks.iter_mut().zip(partitions.finish()).for_each(|(all, part)| all.append(part));
        }
    }
    // If everything is still in the tables, they can be split into any number of partitions.
    let groups = tables.iter().map(|t| t.used).sum::<usize>();
    let bits = if partitioned { PARTITION_BITS } else { (groups / SMALL_PARTITION + 1).ilog2().min(PARTITION_BITS as u32) as usize };
    let (sender, ready) = crossbeam_channel::unbounded();
    let mut parts: Vec<_> = chunks.into_iter().take(1 << bits).enumerate().map(|(number, chunks)| (Part { number, bits }, chunks)).collect();
    // The largest ones first, so that all threads finish at about the same time.
    parts.sort_by_key(|(_, chunks)| std::cmp::Reverse(chunks.iter().map(|chunk| chunk.used).sum::<usize>()));
    parts.into_iter().for_each(|part| sender.send(Ok(part)).expect("the queue is open"));
    drop(sender);

    let start = || Ok(Merger { shared, table: shared.table(1)?, groups: 0, split: Partitions::new(0, 0), output: vec![], parts: vec![] });
    let threads = shared.options.threads.min(1 << bits);
    let mergers = run_workers(threads, ready, cancel, start, |merger, (part, chunks)| merger.run(part, chunks, &tables))?;
    let parts = mergers.into_iter().flat_map(|m| m.parts).map(|(part, _)| part).collect();
    Ok(Rows::new(shared.query.outputs.clone(), shared.query.cells, parts))
}
