//! Queries with groups.
//!
//! 1. Each thread groups its rows in a small hash table. When that's full, its groups move to
//!    partitions, which are chosen by the first bits of the key's hash. If few of the rows shared a
//!    group, the thread doesn't use its table anymore, and sends its rows straight to the partitions.
//! 2. Once all rows are read, each partition is merged by one thread. No other partition has groups
//!    with the same keys. Groups that are still in the threads' tables are merged from there.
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
use compiler::{ColumnBatch, DONE, FieldType, GroupState, Grouping, Layout, PARTITION_BITS, PARTITIONS, Pipeline, PipelineFn, SUM_OVERFLOW};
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
        GroupOptions { strategy: Strategy::Adaptive, table_size: 1 << 20, hash_mask: u32::MAX }
    }
}

/// With at least this many groups per 100 rows in a full table, it isn't worth having.
const FEW_SHARED: usize = 70;
/// A thread's table starts with this many slots, and has at least as many.
const START_SLOTS: usize = 4 * BATCH;
/// How many groups a partition should have at least, if there's a choice.
const SMALL_PARTITION: usize = 4096;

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
    partition: BatchKernel<'a>,
    empty: GroupKernel<'a>,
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
            partition: BatchKernel::new(&query.partition),
            empty: GroupKernel::new(&query.empty),
            merge: GroupKernel::new(&query.merge),
            result: GroupKernel::new(&query.result),
        }
    }

    fn layout(&self) -> &'a Layout {
        &self.query.aggregate.layout
    }

    /// Adds groups to a table, which must have room for them. Only those of the given partition,
    /// whose number has this many bits.
    ///
    /// # Safety
    /// There must be this many groups or slots.
    unsafe fn merge(&self, groups: *const u8, count: usize, table: &mut Table, partition: usize, bits: usize) {
        let mut state = GroupState { partition: partition as u64, partition_shift: 32 - bits as u64, ..table.state(bits) };
        let status = unsafe { self.merge.run(groups, count, &mut state) };
        assert_eq!(status, DONE);
        table.used = state.used as usize;
    }

    /// Moves everything to a table that is twice as large. The arguments are as for `merge`.
    fn grow<'b>(&'b self, table: &mut Table<'b>, partition: usize, bits: usize) -> Result<()> {
        let mut larger = self.table(2 * table.slots)?;
        unsafe { self.merge(table.pointer(0), table.slots, &mut larger, partition, bits) };
        *table = larger;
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
    partition: 0,
    partition_shift: 0,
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

    /// For generated code. The first bits of all hashes are the same, and there are `skip` of them.
    fn state(&mut self, skip: usize) -> GroupState {
        let slots = self.memory.as_mut_ptr().cast::<u8>();
        GroupState {
            slots,
            slots_end: unsafe { slots.add(self.slots * self.layout.size) },
            shift: (32 - skip).saturating_sub(self.slots.ilog2() as usize) as u64,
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

    /// The slots that can have groups of a partition, whose number has this many bits.
    fn partition(&self, number: usize, bits: usize) -> [Range<usize>; 3] {
        let size = self.slots >> bits;
        let own = number * size..(number + 1) * size;
        if bits == 0 {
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

/// A thread's part of all partitions.
struct Partitions<'a> {
    /// For each one, where the next group goes, and the end of the memory for it. That's always in its
    /// last chunk.
    next: Vec<*mut u8>,
    end: Vec<*mut u8>,
    chunks: Vec<Vec<Chunk<'a>>>,
}

// The pointers are to memory that it owns.
unsafe impl Send for Partitions<'_> {}

impl<'a> Partitions<'a> {
    fn new() -> Self {
        let none = || vec![null_mut(); PARTITIONS];
        Partitions { next: none(), end: none(), chunks: (0..PARTITIONS).map(|_| vec![]).collect() }
    }

    /// Makes sure that this many groups fit into every partition.
    fn make_room(&mut self, groups: usize, size: usize, memory: &'a Memory) -> Result<()> {
        let bytes = groups * size;
        for p in 0..PARTITIONS {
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
}

/// The first phase of a thread.
pub struct Worker<'a> {
    shared: &'a Groups<'a>,
    table: Table<'a>,
    partitions: Option<Partitions<'a>>,
    /// Rows go straight to the partitions.
    direct: bool,
    /// How many rows are in the table's groups.
    rows: usize,
    /// For passing rows from one loop to the next.
    hashes: Vec<u32>,
    numbers: Vec<u32>,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Groups<'a>) -> Result<Self> {
        let table = shared.table(START_SLOTS)?;
        let direct = shared.options.groups.strategy == Strategy::Partition;
        let buffer = || vec![0; BATCH + 8];
        Ok(Worker { shared, table, partitions: None, direct, rows: 0, hashes: buffer(), numbers: buffer() })
    }

    /// Makes room in the table, or decides not to use it anymore.
    fn full(&mut self) -> Result<()> {
        let options = &self.shared.options.groups;
        if self.table.bytes() * 2 <= options.table_size {
            return self.shared.grow(&mut self.table, 0, 0);
        }
        self.direct = options.strategy == Strategy::Adaptive && self.table.used * 100 >= self.rows * FEW_SHARED;
        let Worker { shared, table, .. } = self;
        let size = shared.layout().size;
        let partitions = self.partitions.get_or_insert_with(Partitions::new);
        for start in (0..table.slots).step_by(BATCH) {
            let slots = BATCH.min(table.slots - start);
            partitions.make_room(slots, size, &shared.memory)?;
            let mut state = GroupState { partitions: partitions.next.as_mut_ptr(), ..NO_STATE };
            let status = unsafe { shared.empty.run(table.pointer(start), slots, &mut state) };
            assert_eq!(status, DONE);
        }
        table.clear();
        self.rows = 0;
        Ok(())
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut [ColumnBatch], rows: usize) -> Result<()> {
        while !self.direct && !self.table.has_room(rows) {
            self.full()?;
        }
        let Worker { shared, table, .. } = self;
        let (kernel, mut state) = if self.direct {
            let partitions = self.partitions.get_or_insert_with(Partitions::new);
            partitions.make_room(rows, shared.layout().size, &shared.memory)?;
            (&shared.partition, GroupState { partitions: partitions.next.as_mut_ptr(), ..NO_STATE })
        } else {
            // Once a table was full, a good part of the rows start a new group.
            let kernel = if self.partitions.is_some() { &shared.aggregate_new } else { &shared.aggregate };
            (kernel, table.state(0))
        };
        (state.hashes, state.rows) = (self.hashes.as_mut_ptr(), self.numbers.as_mut_ptr());
        let status = unsafe { kernel.run(columns, rows, &raw mut state) };
        assert_eq!(status, DONE);
        if !self.direct {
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
    /// The groups in the last partition, as an estimate for the next one.
    last: usize,
    output: Vec<i64>,
    parts: Vec<(Vec<i64>, Reservation<'a>)>,
}

impl Merger<'_> {
    /// Merges a partition from the chunks and the threads' tables.
    fn run(&mut self, partition: usize, bits: usize, chunks: Vec<Chunk>, tables: &[Table]) -> Result<()> {
        let size = self.shared.layout().size;
        let ranges = tables.iter().flat_map(|table| table.partition(partition, bits).map(|range| (table, range)));
        let from_tables = ranges.filter(|(_, range)| !range.is_empty()).map(|(table, range)| (table.pointer(range.start), range.len()));
        let from_tables: Vec<_> = from_tables.collect();

        let in_chunks = chunks.iter().map(|c| c.used / size).sum::<usize>();
        let in_tables = tables.iter().map(|t| t.used).sum::<usize>() >> bits;
        self.start_table(in_chunks.min(self.last) + in_tables)?;
        for (groups, count) in from_tables {
            self.add(groups, count, partition, bits)?;
        }
        for chunk in chunks {
            self.add(chunk.memory.as_ptr().cast(), chunk.used / size, partition, bits)?;
        }
        self.last = self.table.used;
        self.finish()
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

    fn add(&mut self, groups: *const u8, count: usize, partition: usize, bits: usize) -> Result<()> {
        for start in (0..count).step_by(BATCH) {
            let count = BATCH.min(count - start);
            while !self.table.has_room(count) {
                self.shared.grow(&mut self.table, partition, bits)?;
            }
            unsafe { self.shared.merge(groups.add(start * self.table.layout.size), count, &mut self.table, partition, bits) };
        }
        Ok(())
    }

    /// Turns the merged groups into rows of the result.
    fn finish(&mut self) -> Result<()> {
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
    let mut chunks: Vec<Vec<Chunk>> = (0..PARTITIONS).map(|_| vec![]).collect();
    let mut partitioned = false;
    for worker in workers {
        tables.push(worker.table);
        if let Some(mut partitions) = worker.partitions {
            partitioned = true;
            for (p, all) in chunks.iter_mut().enumerate() {
                partitions.close(p);
                all.append(&mut partitions.chunks[p]);
            }
        }
    }
    // If everything is still in the tables, they can be split into any number of partitions.
    let groups = tables.iter().map(|t| t.used).sum::<usize>();
    let bits = if partitioned { PARTITION_BITS } else { (groups / SMALL_PARTITION + 1).ilog2().min(PARTITION_BITS as u32) as usize };
    let (sender, ready) = crossbeam_channel::unbounded();
    for (partition, chunks) in chunks.into_iter().enumerate().take(1 << bits) {
        sender.send(Ok((partition, chunks))).expect("the queue is open");
    }
    drop(sender);

    let start = || Ok(Merger { shared, table: shared.table(1)?, last: BATCH, output: vec![], parts: vec![] });
    let threads = shared.options.threads.min(1 << bits);
    let mergers = run_workers(threads, ready, cancel, start, |merger, (partition, chunks)| merger.run(partition, bits, chunks, &tables))?;
    let parts = mergers.into_iter().flat_map(|m| m.parts).map(|(part, _)| part).collect();
    Ok(Rows::new(shared.query.outputs.clone(), shared.query.cells, parts))
}
