//! Queries with groups.
//!
//! 1. Each thread groups its rows in a small hash table. When that's full, its groups move to
//!    partitions, which are chosen by the first bits of the key's hash. Unless most of the rows shared a
//!    group, the thread sends the next ones straight to the partitions, and then tries the table again. It
//!    also goes back if one partition gets a large part of the rows, because only one thread can merge that.
//! 2. Once all rows are read, each partition is merged by one thread. No other partition has groups
//!    with the same keys. Groups that are still in the threads' tables are merged from there. If a
//!    partition has too many groups for the cache, it's split into smaller ones first.
//! 3. The groups of a merged partition are complete. They become rows of the result, go into other groupings
//!    if the query has any, or both, in the same thread and while they are still in the cache. The other groupings then work in the
//!    same way, one stage after the other.
//!
//! For medians and `string_agg`, there are also rows that are sorted once all of them are there. The few that are left of each group after that go to
//! another grouping, see [`sort::ranks`] and [`sort::text_groups`].
//!
//! Generated code does all of the work on rows and groups. This makes sure that it has the memory.
//!
//! Groups have the addresses of their strings. When a thread adds a group, it copies its strings to memory that stays
//! until the result is there. After that, only the addresses move around.

mod early;
pub mod before;
mod by_code;
mod first;
mod on_disk;
mod running;

use crate::{
    Error, Options, Result,
    batch::{Batch, Columns, OfTable, TableKernel},
    copy,
    group_table,
    joins,
    limit::{QueryMemory, Reservation},
    pieces::{Buffers, Finisher, PieceRoom},
    result::Rows,
    rows::{self, Results, Writer, collect},
    schedule::{Cancel, Stop, in_parallel, run_workers},
    sink::{BATCH, GroupKernel, NO_STATE, Sink},
    sort::{self, by_hash::{Calculate, Calculated, in_parts}, on_disk::SortOnDisk},
    spill::{Block, Spill},
    text::{GroupTexts, LeftTexts, OldTexts, Texts, free},
};
use compiler::{FieldType, GroupState, GroupTable, Grouped, Grouping, LARGEST_KNOWN, Layout, LeftOfGroup, NOT_FULL, Next, Output, OverTable, PLACES_IN_MORSEL, PartitionRoom, RowsToSort, RunningGroups, Ways, size_for};
use by_code::{ByCode, Places};
pub use by_code::rows_by_code;
use first::{First, LOOK_AT_SLOTS, SharedFirst};
use on_disk::{OnDisk, Unfinished};
use running::complete_all;
pub use early::MergeEarly;
use std::{cmp::Reverse, iter::empty, ops::Range, ptr::null_mut, sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}}};

/// How queries with groups run. Anything but the default is only for tests and experiments.
#[derive(Clone, Debug)]
pub struct GroupOptions {
    pub strategy: Strategy,
    /// The largest size of a thread's table, in bytes.
    pub table_size: usize,
    /// Partitions are split if merging them takes a larger table than this, in bytes, so that they stay
    /// in the cache.
    pub merge_size: usize,
    /// With at least this many groups per 100 rows in a full table, it isn't worth having. Then the next rows go straight to partitions, and
    /// groups that other groupings are waiting for aren't [passed on](Grouping::passes_on) yet. If it's more than 100, neither ever happens.
    pub few_shared: usize,
    /// Which bits of the hashes to use.
    pub hash_mask: u32,
    pub merge_early: MergeEarly,
    /// If the order of the rows matters, groups leave a thread's table after each morsel if there are at least this many of them, and they have fewer than `few_rows`
    /// rows on average. See [`Chunk::morsels`].
    pub many_groups: usize,
    pub few_rows: usize,
    /// Groups with several times as many bytes of text are split between threads, however few there are. For each of so many bytes in a single group, another thread
    /// helps to put them together.
    pub large_texts: usize,
    /// If only the first groups are needed, a thread looks at the ones in its table after this many rows for each slot.
    pub look_at_slots: usize,
    /// Whether rows find their group by the codes of their keys.
    pub by_code: joins::ByCode,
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
        GroupOptions { strategy: Strategy::Adaptive, table_size: 1 << 20, merge_size: 1 << 19, few_shared: FEW_SHARED, hash_mask: u32::MAX, merge_early: MergeEarly::IfNeeded, many_groups: START_SLOTS / 2, few_rows: 8, large_texts: 4 << 20, look_at_slots: LOOK_AT_SLOTS, by_code: joins::ByCode::Adaptive }
    }
}

/// How many percent of the limit may be in use before groups go to disk that are made from sorted rows. Each thread only notices that once its table is full, and until then, it also has parts of these rows.
const MOST_AFTER_SORTING: usize = 50;

/// How many bits of the hash choose the partition in the first phase.
const PARTITION_BITS: usize = 8;
/// The usual value of [`GroupOptions::few_shared`]. Even fewer would be better if all groups are about equally large, but worse if a few of
/// them have most of the rows.
const FEW_SHARED: usize = 40;
/// After this many rows that go straight to the partitions, a thread looks how even they are.
const WINDOW: usize = 16 * BATCH;
/// They aren't if one of them got more than one in this many rows.
const UNEVEN: usize = 3;
/// How many more tables have to be full before a thread tries it again after that.
const PATIENCE: usize = 32;
/// How many rows then go straight to the partitions, per row that was in the table. Rows that come later
/// can be different.
const TRY_AGAIN: usize = 32;
/// A thread's table starts with this many slots, and has at least as many.
const START_SLOTS: usize = 4 * BATCH;
/// How many groups a partition should have at least, if there's a choice.
const SMALL_PARTITION: usize = 4096;
/// The most bits for choosing a partition, including the first ones.
const MAX_BITS: usize = 13;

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

/// The code for the batches of a table.
pub struct Kernels<'a> {
    /// For each grouping of the first stage.
    groupings: Vec<Ways<TableKernel<'a>>>,
    /// For rows that are sorted, unless they are groups.
    to_sort: Vec<Option<TableKernel<'a>>>,
    by_code: Option<ByCode<'a>>,
}

impl<'a> Kernels<'a> {
    pub fn new(query: &'a Grouped, options: &Options, memory: &'a QueryMemory) -> Self {
        Kernels {
            by_code: query.by_code.as_ref().filter(|_| options.groups.by_code != joins::ByCode::Never).map(|by_code| ByCode::new(by_code, options.groups.by_code, memory)),
            groupings: query.scan.iter().map(|ways| ways.each(TableKernel::new)).collect(),
            to_sort: query.sorted.iter().map(|sorted| sorted.rows_of_table().map(TableKernel::new)).collect(),
        }
    }
}

/// What all threads share.
pub struct Groups<'a> {
    options: &'a Options,
    memory: &'a QueryMemory,
    tables: &'a [OfTable<'a, Kernels<'a>>],
    sorted: Vec<SortedGroups<'a>>,
    groupings: Vec<Shared<'a>>,
    enough: Option<usize>,
    first: Option<SharedFirst<'a>>,
    /// Ends the scan.
    stop: &'a Stop,
    table: Option<&'a GroupTable<OverTable>>,
    output: &'a Output,
    /// Pieces of texts of all threads that are done, for as long as any group can have their addresses.
    left: &'a LeftTexts<'a>,
    /// About how many rows each thread gets, before filtering them.
    expected_rows: Option<usize>,
}

impl<'a> Groups<'a> {
    /// The query can be the one of any table. If each group also needs those before it, `numbered` is how many there are. `rows` is about how many rows all threads get together, and
    /// `spill` is for groups that don't fit into memory, with the same for each of those that are sorted.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        query: &'a Grouped,
        tables: &'a [OfTable<'a, Kernels<'a>>],
        options: &'a Options,
        memory: &'a QueryMemory,
        stop: &'a Stop,
        numbered: usize,
        rows: Option<usize>,
        (spill, sorted_on_disk): (Option<&'a Spill<'a>>, &'a [Option<SortOnDisk<'a>>]),
        left: &'a LeftTexts<'a>,
    ) -> Self {
        // What's sorted for its groups is there at the same time.
        let most = |number: usize| if query.sorted.iter().any(|sorted| sorted.to == number) { MOST_AFTER_SORTING } else { 100 };
        let shared = |(number, grouping): (usize, &'a Grouping)| Shared { most_groups: if grouping.running.is_some() { numbered } else { 0 }, ..Shared::new(grouping, options, memory, spill, most(number), left) };
        let sorted = |(plan, on_disk): (&'a compiler::SortedGroups, &'a Option<SortOnDisk<'a>>)| SortedGroups {
            plan,
            results: match &plan.rows {
                RowsToSort::OfTable(_) => Results::new(&plan.output, memory, stop, None),
                RowsToSort::OfGroups { .. } => Results::of_groups(&plan.output, memory, stop, true),
            }.with_disk(on_disk.as_ref()),
            on_disk: on_disk.as_ref(),
            groups: if let RowsToSort::OfGroups { from, rows } = &plan.rows { Some((*from, GroupKernel::new(rows))) } else { None },
            reader: group_table::Reader::new(&plan.table, [&plan.table.then.aggregate, &plan.table.then.partition_rows], memory),
            ways: plan.table.then.each(TableKernel::new),
        };
        Groups {
            sorted: query.sorted.iter().zip(sorted_on_disk).map(sorted).collect(),
            options,
            memory,
            tables,
            groupings: query.groupings.iter().enumerate().map(shared).collect(),
            enough: query.enough,
            first: query.first.as_ref().map(|first| SharedFirst::new(first, options.groups.look_at_slots, stop)),
            stop,
            table: query.table.as_deref(),
            output: &query.output,
            left,
            expected_rows: rows.map(|rows| rows / options.threads),
        }
    }

    /// The numbers of all groupings of a stage.
    fn stage(&self, stage: usize) -> Range<usize> {
        let number = |of: &Shared| of.grouping.stage;
        self.groupings.partition_point(|other| number(other) < stage)..self.groupings.partition_point(|other| number(other) <= stage)
    }
}

/// What all threads share for [rows that are sorted](compiler::SortedGroups).
struct SortedGroups<'a> {
    plan: &'a compiler::SortedGroups,
    results: Results<'a>,
    on_disk: Option<&'a SortOnDisk<'a>>,
    /// If the rows are the groups of a grouping: its number, and the code that makes them.
    groups: Option<(usize, GroupKernel<'a>)>,
    reader: group_table::Reader<'a>,
    ways: Ways<TableKernel<'a>>,
}

/// What all threads share for a single grouping.
struct Shared<'a> {
    grouping: &'a Grouping,
    options: &'a Options,
    memory: &'a QueryMemory,
    partition_groups: GroupKernel<'a>,
    merge: GroupKernel<'a>,
    /// With the numbers of the groupings.
    next: Vec<(usize, NextKernel<'a>)>,
    /// For each text that's put together in the order of the table.
    finishers: Vec<Finisher<'a>>,
    /// See [`Grouping::rows`].
    rows: Vec<GroupKernel<'a>>,
    /// If each group needs those before it.
    running: Option<(GroupKernel<'a>, &'a RunningGroups)>,
    /// Then it's known how many there are at most. Otherwise, this is 0.
    most_groups: usize,
    /// How many bits of the hash choose the partition in the first phase.
    bits: usize,
    /// If partitions can go there.
    on_disk: Option<OnDisk<'a>>,
    /// Where pieces of texts go once their thread is done.
    left: &'a LeftTexts<'a>,
}

/// See [`Next`].
enum NextKernel<'a> {
    Rows(Ways<GroupKernel<'a>>),
    Table { rows: GroupKernel<'a>, reader: Box<group_table::Reader<'a>>, ways: Ways<TableKernel<'a>> },
    Count { field: usize },
}

impl<'a> Shared<'a> {
    /// See [`OnDisk::new`] for `most`.
    fn new(grouping: &'a Grouping, options: &'a Options, memory: &'a QueryMemory, spill: Option<&'a Spill<'a>>, most: usize, left: &'a LeftTexts<'a>) -> Self {
        let next = |next: &'a Next| match next {
            Next::Rows(ways) => NextKernel::Rows(ways.each(GroupKernel::new)),
            Next::Table(rows, table) => {
                let reader = group_table::Reader::new(table, [&table.then.aggregate, &table.then.partition_rows], memory);
                NextKernel::Table { rows: GroupKernel::new(rows), reader: Box::new(reader), ways: table.then.each(TableKernel::new) }
            }
            Next::Count { field } => NextKernel::Count { field: *field },
        };
        // Pieces of texts are only put together at the end. Until then, groups have addresses of all of them. And all of a running total have to be there at once anyway.
        let can_spill = grouping.merge.layout.keys > 0 && grouping.texts.is_empty() && grouping.running.is_none();
        let on_disk = spill.filter(|_| can_spill).map(|spill| OnDisk::new(spill, &grouping.merge.layout, most, options, memory));
        Shared {
            grouping,
            options,
            memory,
            partition_groups: GroupKernel::new(&grouping.partition_groups),
            merge: GroupKernel::new(&grouping.merge),
            next: grouping.next.iter().map(|(to, way)| (*to, next(way))).collect(),
            finishers: grouping.texts.iter().map(|text| Finisher::new(&grouping.merge.layout, text, options)).collect(),
            rows: grouping.rows.iter().map(GroupKernel::new).collect(),
            running: grouping.running.as_ref().map(|running| (GroupKernel::new(&running.add), running)),
            most_groups: 0,
            bits: on_disk.as_ref().map_or(PARTITION_BITS, |on_disk| on_disk.chosen.parts().ilog2() as usize),
            on_disk,
            left,
        }
    }

    /// For the first phase of a thread.
    fn partitions(&self) -> Partitions<'_> {
        let partitions = Partitions::new(0, self.bits);
        match &self.on_disk {
            Some(on_disk) => Partitions { in_memory: Some(&on_disk.chosen.in_memory), largest_chunk: on_disk.largest_chunk, ..partitions },
            None => partitions,
        }
    }

    fn layout(&self) -> &'a Layout {
        &self.grouping.merge.layout
    }

    fn pieces(&self) -> PieceRoom<'a> {
        PieceRoom::new(&self.grouping.texts, self.memory, self.left)
    }

    /// Adds groups to a table, which must have room for them. Only those that belong to the part. `in_order` says that all of their rows come after those that are
    /// there already.
    ///
    /// # Safety
    /// There must be this many groups or slots.
    unsafe fn merge(&self, groups: *const u8, count: usize, table: &mut Table, part: Part, pieces: &mut PieceRoom, in_order: bool) -> Result<()> {
        let mut state = GroupState { partition: part.number as u64, partition_shift: 32 - part.bits as u64, ..table.state(part) };
        if in_order {
            state.piece_shift = 63;
        }
        pieces.start(&mut state, count)?;
        unsafe {
            self.merge.run(groups, count, &mut state)?;
            pieces.finish(&state)?;
        }
        table.used = state.used as usize;
        Ok(())
    }

    /// Moves everything to a table that is twice as large.
    fn grow<'b>(&'b self, table: &mut Table<'b>, part: Part, pieces: &mut PieceRoom) -> Result<()> {
        let mut larger = self.table(2 * table.slots)?;
        for (start, slots) in parts(table) {
            unsafe { self.merge(table.pointer(start), slots, &mut larger, part, pieces, false)? };
        }
        *table = larger;
        Ok(())
    }

    /// Appends groups to partitions.
    ///
    /// # Safety
    /// There must be this many groups or slots.
    unsafe fn partition<'b>(&'b self, groups: *const u8, count: usize, partitions: &mut Partitions<'b>) -> Result<()> {
        let mut state = partitions.state();
        loop {
            unsafe { self.partition_groups.run(groups, count, &mut state)? };
            let Some(partition) = take_full(&mut state) else { return Ok(()) };
            partitions.make_room(partition, self.layout().size, self.memory)?;
        }
    }

    /// Into how many parts to split groups with so many bytes of text. Even a few of them are worth it then, because their texts still have to be put together, and
    /// functions of these come after that.
    fn parts_for_texts(&self, bytes: usize, tables: &[Table]) -> usize {
        // Some have far more than others, so there are more parts than threads. But if there are too many, most of them have no groups.
        let groups = tables.iter().map(|table| table.used).max().unwrap_or(0);
        (bytes / self.options.groups.large_texts).min(8 * self.options.threads).min(4 * groups.saturating_sub(1))
    }

    /// Puts the texts of complete groups together.
    ///
    /// # Safety
    /// Nobody else can use the table at the same time, or merge its groups after that.
    unsafe fn finish_texts(&self, table: &Table, texts: &mut Texts, buffers: &mut Buffers) -> Result<()> {
        self.finishers.iter().try_for_each(|finisher| parts(table).try_for_each(|(start, slots)| unsafe { finisher.finish(table.pointer(start), slots, texts, buffers) }))
    }

    fn table(&self, slots: usize) -> Result<Table<'_>> {
        assert!(slots.is_power_of_two());
        let words = (slots * self.layout().size).div_ceil(8);
        let reservation = self.memory.reserve(words * 8)?;
        // Memory that the operating system provides is zero already.
        Ok(Table { layout: self.layout(), memory: vec![0; words], slots, used: 0, has_own_texts: false, _reservation: reservation })
    }
}

/// A hash table. The slots are in the order of the hashes, so each partition has its own part of it.
struct Table<'a> {
    layout: &'a Layout,
    /// Zeros where a slot is empty. Can be larger than what is in use.
    memory: Vec<u64>,
    /// How many slots are in use, a power of two.
    slots: usize,
    used: usize,
    /// Whether the texts of its groups are only there for as long as these are.
    has_own_texts: bool,
    _reservation: Reservation<'a>,
}

impl Table<'_> {
    fn bytes(&self) -> usize {
        self.memory.len() * 8
    }

    /// Whether at least half of the slots stay empty after adding this many groups. Without keys, there's only one, and always a place for it.
    fn has_room(&self, groups: usize) -> bool {
        self.layout.keys == 0 || (self.used + groups) * 2 <= self.slots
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

    /// The group of a grouping without keys, which has nothing in it if it's new.
    fn only_group(&mut self) -> *mut u8 {
        // Its hash is always 0.
        let group = self.memory.as_mut_ptr().cast::<u8>();
        if self.used == 0 {
            let marker = &self.layout.fields[self.layout.marker];
            assert_eq!(marker.ty, FieldType::Unsigned32);
            unsafe { group.add(marker.offset).cast::<u32>().write(1) };
            self.used = 1;
        }
        group
    }

    fn add_to_only_group(&mut self, field: usize, count: usize) {
        let field = &self.layout.fields[field];
        let number = unsafe { self.only_group().add(field.offset) };
        match field.ty {
            FieldType::Int64 => unsafe { *number.cast::<u64>() += count as u64 },
            _ => unsafe { *number.cast::<u32>() += count as u32 },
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
        // With fewer slots than parts, several of them start with the same one, and only the last of these has it as its own. For the others,
        // it's the first one after that.
        let start = |number: usize| number * self.slots >> part.bits;
        let own = start(part.number)..start(part.number + 1);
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
    /// If the order of the rows matters: where those of each morsel start, in bytes, after the number of the morsel. Texts can then be put together in the order of
    /// the table right away. It's empty if there are groups with rows of several morsels.
    morsels: Vec<(usize, usize)>,
    /// Whether the texts of its groups come after them. That's if it was on disk.
    has_texts: bool,
    reservation: Reservation<'a>,
}

/// Groups of a single thread, split by some bits of their hash.
struct Partitions<'a> {
    /// The first of these bits, and how many there are.
    skip: usize,
    bits: usize,
    /// Where the next group of each partition goes, which is always in its last chunk. If there's no more room, generated code stops, and
    /// [`Self::make_room`] adds a chunk. So partitions without any groups don't have any memory either.
    rooms: Vec<PartitionRoom>,
    chunks: Vec<Vec<Chunk<'a>>>,
    /// How much is in all chunks but the last one, in bytes.
    full: Vec<usize>,
    /// How much memory all chunks have together, in bytes, and those of each partition over all threads, if somebody wants to know.
    capacity: usize,
    to_come: ToCome,
    /// Memory for the next chunks. All threads share the counters for that, so it takes a while, and there can be very many chunks.
    reserved: Option<Reservation<'a>>,
    in_memory: Option<&'a [AtomicUsize]>,
    largest_chunk: usize,
    /// What's on disk of each partition.
    blocks: Vec<Vec<Block>>,
    /// The one that the next rows are from, and whether that's known for all of them. See [`Chunk::morsels`].
    morsel: Option<usize>,
    is_ordered: bool,
}

// The pointers are to memory that it owns.
unsafe impl Send for Partitions<'_> {}

const NO_ROOM: PartitionRoom = PartitionRoom { next: null_mut(), end: null_mut() };

/// How much a partition still gets, in bytes.
#[derive(Clone, Copy)]
enum ToCome {
    /// An estimate, which can be wrong.
    About(usize),
    /// All partitions together get exactly so much, so each of them has about this in the end.
    InTotal(usize),
}

/// The size of a new chunk for a partition that has so much in the others, in bytes. Each chunk takes some time, so there shouldn't be more of them than necessary. But if it's just an
/// estimate, it's never far more than what's there already. A chunk ends right after a group.
fn next_chunk(before: usize, to_come: ToCome, size: usize, largest: usize) -> usize {
    // They all get a bit more or less than others.
    let with_reserve = |bytes: usize| bytes + bytes / 8;
    let expected = match to_come {
        ToCome::About(bytes) => with_reserve(bytes).min((MOST_GROWTH * before).max(FIRST_CHUNK)),
        ToCome::InTotal(bytes) => with_reserve(bytes).saturating_sub(before),
    };
    expected.max(before / 2).clamp(LEAST_CHUNK, largest).max(size) / size * size
}

const LEAST_CHUNK: usize = 4 << 10;
/// The first one, if there's more to come.
const FIRST_CHUNK: usize = 64 << 10;
const LARGEST_CHUNK: usize = 1 << 20;
const MOST_GROWTH: usize = 8;

/// How much memory a thread reserves at once for its chunks.
const AT_ONCE: usize = 1 << 20;

/// If generated code has stopped because a partition is full, this returns which one, and the same state can be used again to go on.
fn take_full(state: &mut GroupState) -> Option<usize> {
    let partition = std::mem::replace(&mut state.full, NOT_FULL);
    (partition != NOT_FULL).then_some(partition as usize)
}

impl<'a> Partitions<'a> {
    fn new(skip: usize, bits: usize) -> Self {
        let rooms = vec![NO_ROOM; 1 << bits];
        Partitions {
            skip,
            bits,
            rooms,
            chunks: (0..1 << bits).map(|_| vec![]).collect(),
            full: vec![0; 1 << bits],
            capacity: 0,
            to_come: ToCome::About(0),
            reserved: None,
            in_memory: None,
            largest_chunk: LARGEST_CHUNK,
            blocks: (0..1 << bits).map(|_| vec![]).collect(),
            morsel: None,
            is_ordered: true,
        }
    }

    /// Adds a chunk to a partition whose last one is full.
    fn make_room(&mut self, partition: usize, size: usize, memory: &'a QueryMemory) -> Result<()> {
        self.close(partition);
        self.full[partition] += self.chunks[partition].last().map_or(0, |chunk| chunk.used);
        let capacity = next_chunk(self.full[partition], self.to_come, size, self.largest_chunk);
        let reservation = self.reserve(capacity, memory)?;
        let morsels = self.morsel.iter().filter(|_| self.is_ordered).map(|morsel| (*morsel, 0)).collect();
        self.push(partition, Chunk { memory: Vec::with_capacity(capacity.div_ceil(8)), used: 0, morsels, has_texts: false, reservation }, capacity);
        Ok(())
    }

    fn reserve(&mut self, bytes: usize, memory: &'a QueryMemory) -> Result<Reservation<'a>> {
        let reserved = self.reserved.get_or_insert_with(|| memory.nothing());
        if reserved.bytes() < bytes {
            // If there's little left, others may need it more, and there can be many threads.
            let more = (memory.left() / 1024).min(AT_ONCE).max(bytes);
            reserved.grow_to(reserved.bytes() + more)?;
        }
        Ok(reserved.split(bytes))
    }

    /// Adds a chunk with room for so many bytes. The next groups go there.
    fn push(&mut self, partition: usize, mut chunk: Chunk<'a>, room: usize) {
        let start = chunk.memory.as_mut_ptr().cast::<u8>();
        self.rooms[partition] = unsafe { PartitionRoom { next: start.add(chunk.used), end: start.add(room) } };
        let bytes = chunk.memory.capacity() * 8;
        self.capacity += bytes;
        if let Some(in_memory) = self.in_memory {
            in_memory[partition].fetch_add(bytes, Relaxed);
        }
        self.chunks[partition].push(chunk);
    }

    /// Removes all chunks of a partition.
    fn take(&mut self, partition: usize) -> Vec<Chunk<'a>> {
        self.close(partition);
        let chunks = std::mem::take(&mut self.chunks[partition]);
        let bytes = chunks.iter().map(|chunk| chunk.memory.capacity() * 8).sum();
        self.capacity -= bytes;
        if let Some(in_memory) = self.in_memory {
            in_memory[partition].fetch_sub(bytes, Relaxed);
        }
        (self.rooms[partition], self.full[partition]) = (NO_ROOM, 0);
        chunks
    }

    /// The next rows are from this morsel. If they are from several ones, the order of the others doesn't help anymore.
    fn start_morsel(&mut self, morsel: Option<usize>) {
        if !self.is_ordered || morsel.is_some() && self.morsel == morsel {
            return;
        }
        (self.morsel, self.is_ordered) = (morsel, morsel.is_some());
        for (chunks, PartitionRoom { next, .. }) in self.chunks.iter_mut().zip(&self.rooms) {
            match (morsel, chunks.last_mut()) {
                (Some(morsel), Some(chunk)) => chunk.morsels.push((morsel, *next as usize - chunk.memory.as_ptr() as usize)),
                _ => chunks.iter_mut().for_each(|chunk| chunk.morsels.clear()),
            }
        }
    }

    /// Sets the size of the last chunk.
    fn close(&mut self, partition: usize) {
        if let Some(chunk) = self.chunks[partition].last_mut() {
            chunk.used = self.rooms[partition].next as usize - chunk.memory.as_ptr() as usize;
        }
    }

    fn is_full(&self, partition: usize) -> bool {
        self.rooms[partition].next == self.rooms[partition].end
    }

    /// For generated code.
    fn state(&mut self) -> GroupState {
        GroupState {
            partitions: self.rooms.as_mut_ptr(),
            partition_shift: (32 - self.skip - self.bits) as u64,
            partition_mask: (1 << self.bits) - 1,
            ..NO_STATE
        }
    }

    /// How much is in a partition.
    fn bytes(&self, partition: usize) -> usize {
        let start = self.chunks[partition].last().map_or(0, |chunk| chunk.memory.as_ptr() as usize);
        self.full[partition] + self.rooms[partition].next as usize - start
    }

    /// The groups in each partition.
    fn finish(&mut self) -> &mut [Vec<Chunk<'a>>] {
        (0..self.rooms.len()).for_each(|p| self.close(p));
        &mut self.chunks
    }

    /// Removes all groups, but keeps some of the memory.
    fn clear(&mut self) {
        for (p, chunks) in self.chunks.iter_mut().enumerate() {
            // The last one is often the largest.
            chunks.drain(..chunks.len().saturating_sub(1));
            chunks.iter_mut().for_each(|chunk| chunk.morsels.clear());
            self.full[p] = 0;
            if let Some(chunk) = chunks.last_mut() {
                self.rooms[p].next = chunk.memory.as_mut_ptr().cast();
            }
        }
        (self.morsel, self.is_ordered) = (None, true);
    }
}

/// Where the groups of some chunks are, and how many bytes they have. If it's known for all of them, they are in the order of the table, and the last part says so.
fn in_order(chunks: &[Chunk]) -> (Vec<(*const u8, usize)>, bool) {
    let is_known = chunks.iter().all(|chunk| !chunk.morsels.is_empty());
    let mut parts: Vec<(usize, (*const u8, usize))> = vec![];
    for chunk in chunks {
        let starts = if is_known { &chunk.morsels[..] } else { &[(0, 0)] };
        let ends = starts.iter().skip(1).map(|(_, start)| *start).chain([chunk.used]);
        let part = |((morsel, start), end): (&(usize, usize), usize)| (*morsel, (chunk.memory.as_ptr().cast::<u8>().wrapping_add(*start), end - start));
        parts.extend(starts.iter().zip(ends).map(part).filter(|(_, (_, bytes))| *bytes > 0));
    }
    // Those of a morsel are from a single thread, and stay in their order.
    parts.sort_by_key(|(morsel, _)| *morsel);
    (parts.into_iter().map(|(_, part)| part).collect(), is_known)
}

/// Some rows that go straight to the partitions.
#[derive(Default)]
struct Window {
    rows: usize,
    /// What was in each partition at its start, in bytes.
    before: Vec<usize>,
}

impl Window {
    fn start(&mut self, partitions: &Partitions) {
        self.rows = 0;
        self.before.clear();
        self.before.extend((0..partitions.rooms.len()).map(|p| partitions.bytes(p)));
    }

    /// So much of a partition isn't in memory anymore.
    fn moved(&mut self, partition: usize, bytes: usize) {
        if let Some(before) = self.before.get_mut(partition) {
            *before = before.wrapping_sub(bytes);
        }
    }

    /// The same for new partitions, which are still empty.
    fn start_empty(&mut self) {
        self.rows = 0;
        self.before.fill(0);
    }

    /// Whether a partition got a large part of the rows.
    fn is_uneven(&self, partitions: &Partitions, size: usize) -> bool {
        let most = self.before.iter().enumerate().map(|(p, before)| partitions.bytes(p).wrapping_sub(*before)).max();
        most.unwrap() / size * UNEVEN > self.rows
    }
}

/// The first phase of a thread, for a single grouping.
struct Collector<'a> {
    groups: &'a Groups<'a>,
    shared: &'a Shared<'a>,
    table: Table<'a>,
    partitions: Option<Partitions<'a>>,
    /// How many of the next rows go straight to the partitions.
    direct: usize,
    window: Window,
    /// How many tables have to be full before that's an option again.
    patience: usize,
    /// How many rows are in the table's groups.
    rows: usize,
    /// How many were added so far, and about how many are still to come, if that's known.
    added: usize,
    to_come: Option<usize>,
    /// If the order of the rows matters: the number of the current morsel, and the one of the table's groups. `None` if these are from several ones.
    morsel: Option<usize>,
    in_table: Option<usize>,
    texts: GroupTexts<'a>,
    pieces: PieceRoom<'a>,
    /// The largest size of the table, in bytes.
    table_size: usize,
    /// How large the partitions have to be before they are merged early, in bytes.
    merge_at: usize,
    /// The first partition that this thread knows to be on disk.
    on_disk_from: usize,
    /// Where its groups went that were [passed on](Grouping::passes_on), once there are any.
    next: Vec<Collector<'a>>,
    /// Texts and pieces that those can still have the addresses of, although this one has newer copies.
    passed_on: Vec<OldTexts<'a>>,
    was_full: bool,
}

impl<'a> Collector<'a> {
    /// For one of the groupings of a query.
    fn new(groups: &'a Groups<'a>, number: usize, slots: usize) -> Result<Self> {
        let shared = &groups.groupings[number];
        let table = shared.table(slots)?;
        // As for chunks, all partitions may need more of them at once.
        let texts = GroupTexts::new(shared.layout(), shared.on_disk.as_ref().map(|on_disk| on_disk.largest_chunk), shared.memory);
        let merge_at = shared.options.groups.table_size.min(shared.on_disk.as_ref().map_or(usize::MAX, |on_disk| on_disk.largest_table));
        let needed = size_for(shared.most_groups, shared.layout().size);
        let table_size = if needed <= LARGEST_KNOWN && merge_at > 0 { needed.max(merge_at) } else { merge_at };
        let direct = if shared.options.groups.strategy == Strategy::Partition { usize::MAX } else { 0 };
        Ok(Collector { groups, shared, table, partitions: None, direct, window: Window::default(), patience: 0, rows: 0, added: 0, to_come: None, morsel: None, in_table: None, texts, pieces: shared.pieces(), table_size, merge_at, on_disk_from: usize::MAX, next: vec![], passed_on: vec![], was_full: false })
    }

    fn start_morsel(&mut self, number: usize) {
        self.morsel = (!self.shared.grouping.texts.is_empty()).then_some(number);
    }

    /// Lets the groups of the last morsel leave the table if there are many with only a few rows. Then all rows of a partition can be merged in their order.
    fn end_morsel(&mut self, is_last: bool) -> Result<()> {
        let GroupOptions { many_groups, few_rows, .. } = self.shared.options.groups;
        let have_few_rows = self.table.used >= many_groups && self.table.used * few_rows > self.rows;
        if self.in_table.is_some() && self.rows > 0 && (have_few_rows || is_last && self.partitions.is_some()) {
            self.partition(false)?;
        }
        Ok(())
    }

    /// Adds at most this many rows. `run` does it with one of the kernels, and returns how many there were.
    fn add<K>(&mut self, most: usize, ways: &Ways<K>, mut run: impl FnMut(&K, &mut GroupState) -> Result<usize>) -> Result<()> {
        if self.in_table != self.morsel {
            self.end_morsel(false)?;
        }
        while self.direct == 0 && !self.table.has_room(most) {
            self.full(most)?;
        }
        if self.direct > 0 {
            return self.add_directly(most, |state| run(&ways.partition_rows, state));
        }
        let Collector { shared, table, texts, pieces, .. } = self;
        self.in_table = self.morsel.filter(|_| self.rows == 0 || self.in_table == self.morsel);
        // Once a table was full, a good part of the rows start a new group.
        let kernel = if self.was_full { &ways.aggregate_new } else { &ways.aggregate };
        let mut state = table.state(Part::ALL);
        texts.start(&mut state, self.partitions.is_some().then_some(shared.bits));
        pieces.start(&mut state, most)?;
        let rows = run(kernel, &mut state)?;
        unsafe {
            texts.finish(&state)?;
            pieces.finish(&state)?;
        }
        table.used = state.used as usize;
        self.rows += rows;
        self.added += rows;
        Ok(())
    }

    /// Adds rows to the partitions, each as a group of its own.
    fn add_directly(&mut self, most: usize, mut run: impl FnMut(&mut GroupState) -> Result<usize>) -> Result<()> {
        let morsel = self.morsel;
        let partitions = self.partitions.get_or_insert_with(|| self.shared.partitions());
        partitions.start_morsel(morsel);
        if let Some(rows) = self.to_come {
            partitions.to_come = ToCome::About(rows * self.shared.layout().size >> self.shared.bits);
        }
        let mut state = partitions.state();
        let rows = loop {
            self.texts.start(&mut state, Some(self.shared.bits));
            self.pieces.start(&mut state, most)?;
            let rows = run(&mut state)?;
            unsafe {
                self.texts.finish(&state)?;
                self.pieces.finish(&state)?;
            }
            let Some(partition) = take_full(&mut state) else { break rows };
            self.merge_if_needed()?;
            self.write_if_needed(Some(partition))?;
            let (shared, partitions) = (self.shared, self.partitions.as_mut().expect("rows were just added to them"));
            if partitions.is_full(partition) && let Err(error) = partitions.make_room(partition, shared.layout().size, shared.memory) {
                if shared.on_disk.is_none() {
                    return Err(error);
                }
                // Others have taken what was left. But whatever this thread has can go to disk.
                self.write_all()?;
                self.partitions.as_mut().expect("they're still there").make_room(partition, shared.layout().size, shared.memory)?;
            }
        };
        self.added += rows;
        self.direct = self.direct.saturating_sub(rows);
        self.window.rows += rows;
        let partitions = self.partitions.as_ref().expect("rows were just added to them");
        if self.window.rows >= WINDOW && self.shared.options.groups.strategy == Strategy::Adaptive {
            if self.window.is_uneven(partitions, self.shared.layout().size) {
                (self.direct, self.patience) = (0, PATIENCE);
            }
            self.window.start(partitions);
        }
        Ok(())
    }

    /// Adds complete groups, or parts of some. `copies` says whether their strings are gone soon.
    fn add_groups(&mut self, table: &Table, ways: &Ways<GroupKernel>, offsets: &mut [u32], copies: bool) -> Result<()> {
        parts(table).try_for_each(|(start, slots)| {
            self.add(slots.min(table.used), ways, |kernel, state| {
                state.rows = offsets.as_mut_ptr();
                unsafe { if copies { kernel.run_copying(table.pointer(start), slots, state)? } else { kernel.run(table.pointer(start), slots, state)? } };
                Ok(state.buffered as usize)
            })
        })
    }

    /// Takes the groups of the table to wherever they are needed.
    fn pass_on(&mut self) -> Result<()> {
        if self.next.is_empty() {
            self.next = self.shared.next.iter().map(|(to, _)| Collector::new(self.groups, *to, START_SLOTS)).collect::<Result<_>>()?;
        }
        let mut offsets = vec![0; BATCH + 8];
        for ((_, way), next) in self.shared.next.iter().zip(&mut self.next) {
            let NextKernel::Rows(ways) = way else { unreachable!("they are merged with others") };
            next.add_groups(&self.table, ways, &mut offsets, false)?;
        }
        self.table.clear();
        self.rows = 0;
        Ok(())
    }

    /// Whether the table gets larger if there's no room for this many groups.
    fn can_grow(&self, most: usize) -> bool {
        self.table.bytes() * 2 <= self.table_size || self.table.slots < 2 * most
    }

    /// Whether few of the rows share a group with others in the table.
    fn few_share(&self) -> bool {
        self.table.used * 100 >= self.rows * self.shared.options.groups.few_shared
    }

    /// Makes room for this many groups in the table, or decides not to use it for a while.
    fn full(&mut self, most: usize) -> Result<()> {
        let options = &self.shared.options.groups;
        if self.can_grow(most) {
            return self.shared.grow(&mut self.table, Part::ALL, &mut self.pieces);
        }
        self.was_full = true;
        let few_share = self.few_share();
        // If few rows share a group, partitions could still have far fewer groups, and all others would have more to do without them. And if there's little memory, no texts should have
        // to stay just because others have their addresses.
        let has_texts = !self.shared.layout().texts.is_empty() || !self.shared.grouping.texts.is_empty();
        let shares_texts = has_texts && self.shared.memory.is_scarce();
        if self.shared.grouping.passes_on && !few_share && !self.shared.next.is_empty() && !shares_texts {
            return self.pass_on();
        }
        let rows = self.rows;
        let goes_direct = options.strategy == Strategy::Adaptive && self.patience == 0 && few_share;
        self.partition(goes_direct)?;
        if goes_direct {
            // Only groups in the table can improve the bound for the first ones.
            self.direct = rows * if self.groups.first.as_ref().is_some_and(SharedFirst::is_hopeful) { TRY_AGAIN / 8 } else { TRY_AGAIN };
            self.window.start(self.partitions.as_ref().expect("the groups are there now"));
        }
        self.patience = self.patience.saturating_sub(1);
        self.merge_if_needed()?;
        self.write_if_needed(None)
    }

    /// Moves the groups of the table to the partitions. `goes_direct` says whether that's where the next rows go as well.
    fn partition(&mut self, goes_direct: bool) -> Result<()> {
        let Collector { shared, table, .. } = self;
        let partitions = self.partitions.get_or_insert_with(|| shared.partitions());
        partitions.start_morsel(self.in_table);
        if let Some(rows) = self.to_come {
            // Either each of the next rows is a group of its own there, or they share some as often as the last ones.
            let groups = if goes_direct { rows as f64 } else { rows as f64 * table.used as f64 / self.rows.max(1) as f64 };
            partitions.to_come = ToCome::About(groups as usize * shared.layout().size >> shared.bits);
        }
        unsafe { shared.partition(table.pointer(0), table.slots, partitions)? };
        table.clear();
        self.rows = 0;
        Ok(())
    }
}

/// The slots of a table in pieces that generated code can get at once: where each one starts, and how many slots it has.
fn parts(table: &Table) -> impl Iterator<Item = (usize, usize)> {
    let slots = if table.used == 0 { 0 } else { table.slots };
    (0..slots).step_by(BATCH).map(move |start| (start, BATCH.min(slots - start)))
}

/// The end of a scan for a query with groups.
pub struct Worker<'a> {
    shared: &'a Groups<'a>,
    kernels: &'a Kernels<'a>,
    batch: Batch<'a>,
    /// One for each grouping of the first stage.
    collectors: Vec<Collector<'a>>,
    first: Option<First<'a>>,
    /// The groups at the places of their codes, if that's possible.
    places: Option<Places<'a>>,
    /// For all rows that are sorted. If they are groups, nothing is written here.
    writers: Vec<Writer<'a>>,
    /// For passing rows from one loop to the next.
    hashes: Vec<u32>,
    numbers: Vec<u32>,
    /// The number of the next row, see [`GroupState::place`].
    place: u64,
    /// How many rows there were, before filtering them.
    seen: usize,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Groups<'a>) -> Result<Self> {
        let buffer = || vec![0; BATCH + 8];
        let writers = shared.sorted.iter().map(|sorted| Writer::new(&sorted.results)).collect();
        let (kernels, batch) = (&shared.tables[0].kernels, shared.tables[0].batch());
        let collectors = shared.stage(0).map(|number| Collector::new(shared, number, START_SLOTS)).collect::<Result<_>>()?;
        let first = shared.first.as_ref().map(First::new);
        let places = kernels.by_code.as_ref().map(Places::new);
        Ok(Worker { shared, kernels, batch, collectors, first, places, writers, hashes: buffer(), numbers: buffer(), place: 0, seen: 0 })
    }
}

/// Adds the rows of a batch to all groupings of a stage, and to rows that will be sorted. `place` is the number of the first one. `hashes` and `numbers`
/// are for passing rows from one loop to the next. The state is for the filters.
///
/// # Safety
/// See [`Sink::batch`].
unsafe fn add_batch<'a, 'b>(
    batch: &mut Batch,
    columns: &mut dyn Columns,
    rows: usize,
    state: &GroupState,
    groupings: impl Iterator<Item = (&'b mut Collector<'a>, &'b Ways<TableKernel<'b>>)>,
    rows_to_sort: impl Iterator<Item = (&'b mut Writer<'a>, &'b TableKernel<'b>)>,
    place: u64,
    [hashes, numbers]: [&mut [u32]; 2],
) -> Result<()>
where
    'a: 'b,
{
    let left = unsafe { batch.start(columns, rows, state)? };
    unsafe { add_left(batch, columns, left, groupings, rows_to_sort, place, [hashes, numbers]) }
}

/// The same for a batch that has already started.
unsafe fn add_left<'a, 'b>(
    batch: &mut Batch,
    columns: &mut dyn Columns,
    left: usize,
    groupings: impl Iterator<Item = (&'b mut Collector<'a>, &'b Ways<TableKernel<'b>>)>,
    rows_to_sort: impl Iterator<Item = (&'b mut Writer<'a>, &'b TableKernel<'b>)>,
    place: u64,
    [hashes, numbers]: [&mut [u32]; 2],
) -> Result<()>
where
    'a: 'b,
{
    let left_rows = batch.left_rows().map_or(NO_STATE.left, |rows| rows.as_ptr());
    let mut needed = 0;
    for (collector, ways) in groupings.filter(|_| left > 0) {
        collector.add(left, ways, |kernel, state| {
            (state.hashes, state.rows, state.place, state.left) = (hashes.as_mut_ptr(), numbers.as_mut_ptr(), place, left_rows);
            unsafe { batch.run(columns, kernel, &raw mut *state)? };
            // It's the same for all of them.
            needed = state.buffered as usize;
            Ok(needed)
        })?;
    }
    for (writer, kernel) in rows_to_sort.filter(|_| left > 0) {
        // If nothing is filtered, generated code doesn't count the rows.
        let mut state = GroupState { rows: numbers.as_mut_ptr(), buffered: left as u64, place, left: left_rows, ..writer.state(left)? };
        unsafe { batch.run(columns, kernel, &raw mut state)? };
        needed = state.buffered as usize;
        writer.add(&state)?;
    }
    batch.end(needed);
    Ok(())
}

impl Sink for Worker<'_> {
    fn start_table(&mut self, number: usize) {
        (self.kernels, self.batch) = (&self.shared.tables[number].kernels, self.shared.tables[number].batch());
        self.places = self.kernels.by_code.as_ref().map(Places::new);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let Worker { shared, kernels, batch, collectors, first, places, writers, hashes, numbers, place, seen } = self;
        if let Some(expected) = shared.expected_rows {
            let left = expected.saturating_sub(*seen);
            for collector in &mut *collectors {
                collector.to_come = Some(if *seen == 0 { left } else { (left as f64 * collector.added as f64 / *seen as f64) as usize });
            }
        }
        *seen += rows;
        let state = first.as_mut().map_or(NO_STATE, First::state);
        let rows_to_sort = writers.iter_mut().zip(&kernels.to_sort).filter_map(|(writer, kernel)| Some((writer, kernel.as_ref()?)));
        let left = unsafe { batch.start(columns, rows, &state)? };
        let by_code = match &mut *places {
            Some(places) if left > 0 => unsafe { places.add(batch, columns, left, &mut collectors[0], [hashes, numbers])? },
            _ => None,
        };
        if let Some(places) = places
            && left > 0
        {
            batch.expect_numbers(by_code.is_some() && places.shared.needs_only_numbers);
        }
        match by_code {
            Some(needed) => batch.end(needed),
            None => unsafe { add_left(batch, columns, left, collectors.iter_mut().zip(&kernels.groupings), rows_to_sort, *place, [hashes, numbers])? },
        }
        *place += rows as u64;
        if let Some(first) = first {
            first.added(&collectors[0].table, rows)?;
        }
        if shared.enough.is_some_and(|enough| collectors[0].table.used >= enough) {
            shared.stop.enough();
        }
        Ok(())
    }

    fn start_morsel(&mut self, number: usize) {
        let number = self.shared.stop.start_morsel(number);
        self.place = (number as u64) << PLACES_IN_MORSEL;
        self.collectors.iter_mut().for_each(|collector| collector.start_morsel(number));
    }

    fn skip_rows(&mut self, rows: usize) {
        self.place += rows as u64;
    }

    fn end_dictionaries(&mut self) -> Result<()> {
        let Worker { shared, places, collectors, hashes, numbers, seen, .. } = self;
        let Some(places) = places else { return Ok(()) };
        if let Some(expected) = shared.expected_rows {
            // So far, these rows weren't counted.
            let (collector, coming) = (&mut collectors[0], places.most_rows());
            let left = expected.saturating_sub(*seen) as f64 * (collector.added + coming) as f64 / (*seen).max(1) as f64;
            collector.to_come = Some(left as usize + coming);
        }
        places.end_dictionaries(&mut collectors[0], [hashes, numbers])
    }
}

/// The second phase of a thread, for a single grouping.
struct Merger<'a> {
    shared: &'a Shared<'a>,
    table: Table<'a>,
    /// About how many different groups there are in total, going by the last part. Hashes spread them
    /// evenly, while a single group can have most of the rows.
    groups: usize,
    /// For splitting a part. Kept for the next one, because new memory is expensive.
    split: Partitions<'a>,
    /// How many groups there were so far.
    all: usize,
    /// How many bytes a table should have at most. If it would be more, the part is split.
    piece: usize,
    pieces: PieceRoom<'a>,
    /// See [`Table::has_own_texts`].
    has_own_texts: bool,
}

impl<'a> Merger<'a> {
    fn new(shared: &'a Shared<'a>) -> Result<Self> {
        Ok(Merger { shared, table: shared.table(1)?, groups: 0, split: Partitions::new(0, 0), all: 0, piece: shared.options.groups.merge_size, pieces: shared.pieces(), has_own_texts: false })
    }

    /// Merges a part, whose groups are in the chunks and in the threads' tables. `take` gets a table with the result, or
    /// several ones after each other, which each have other groups.
    fn run(&mut self, part: Part, chunks: Vec<Chunk<'a>>, tables: &[Table], take: &mut dyn FnMut(&Table) -> Result<()>) -> Result<()> {
        // The estimate can be wrong, so it may only turn out while merging that this is too much for the
        // cache.
        let limit = self.piece;
        let table_size = |expected: usize| expected * 2 * self.table.layout.size;
        let can_split = part.bits < MAX_BITS && !chunks.is_empty();
        let has_texts = chunks.iter().any(|chunk| chunk.has_texts);
        let (groups, is_known) = in_order(&chunks);
        let in_order_of_table = is_known && tables.iter().all(|table| table.used == 0);
        let tries = !can_split || table_size(self.expected(part, &groups, tables)) <= limit;
        // Merging appends to the pieces of texts, so that can't be done again.
        let most = if can_split && self.shared.grouping.texts.is_empty() { limit } else { usize::MAX };
        if tries && self.merge(part, &groups, tables, in_order_of_table, most)? {
            return self.finish(part, take);
        }

        let (shared, size) = (self.shared, self.table.layout.size);
        let parts = (self.expected(part, &groups, tables) * 2 * size).div_ceil(limit);
        let bits = (parts.next_power_of_two().ilog2() as usize).clamp(1, MAX_BITS - part.bits);
        if (self.split.skip, self.split.bits) != (part.bits, bits) {
            self.split = Partitions::new(part.bits, bits);
        }
        self.split.to_come = ToCome::InTotal(groups.iter().map(|(_, bytes)| bytes).sum::<usize>() >> bits);
        // They stay in the same order.
        for (groups, bytes) in groups {
            unsafe { shared.partition(groups, bytes / size, &mut self.split)? };
        }
        // Nothing needs them anymore, except for texts that are in there as well.
        let _texts = if has_texts { chunks } else {
            drop(chunks);
            vec![]
        };
        self.split.finish();
        for number in 0..1 << bits {
            let (part, chunks) = (part.split(bits, number), std::mem::take(&mut self.split.chunks[number]));
            self.merge(part, &in_order(&chunks).0, tables, in_order_of_table, usize::MAX)?;
            self.finish(part, take)?;
            self.split.chunks[number] = chunks;
        }
        self.split.clear();
        Ok(())
    }

    /// About how many different groups a part has.
    fn expected(&self, part: Part, groups: &[(*const u8, usize)], tables: &[Table]) -> usize {
        let in_chunks = groups.iter().map(|(_, bytes)| bytes / self.table.layout.size).sum::<usize>();
        let in_tables = tables.iter().map(|t| t.used).sum::<usize>() >> part.bits;
        in_chunks.min(self.groups >> part.bits) + in_tables
    }

    /// Fills the table with the groups of a part, and returns whether they fit in one with at most `limit`
    /// bytes. For `in_order`, see [`Shared::merge`].
    fn merge(&mut self, part: Part, groups: &[(*const u8, usize)], tables: &[Table], in_order: bool, limit: usize) -> Result<bool> {
        self.start_table(self.expected(part, groups, tables))?;
        let size = self.table.layout.size;
        let from_tables = groups_of(part, tables);
        let from_chunks = groups.iter().map(|(groups, bytes)| (*groups, bytes / size));
        let (all, mut merged) = (groups.iter().map(|(_, bytes)| bytes / size).sum::<usize>(), 0);
        // What's in a table comes after everything that its thread moved to partitions before. A text is appended to those of the same morsel without looking for a place among them.
        for (groups, count) in from_chunks.chain(from_tables) {
            for start in (0..count).step_by(BATCH) {
                let count = BATCH.min(count - start);
                while !self.table.has_room(count) {
                    if self.table.slots * 2 * size > limit {
                        // As if the rest had as many different ones.
                        self.groups = (self.table.used * all.div_ceil(merged)) << part.bits;
                        return Ok(false);
                    }
                    self.shared.grow(&mut self.table, part, &mut self.pieces)?;
                }
                unsafe { self.shared.merge(groups.add(start * size), count, &mut self.table, part, &mut self.pieces, in_order)? };
                merged += count;
            }
        }
        Ok(true)
    }

    /// Adds the groups that threads have in their tables of a part, however many there are.
    fn add_tables(&mut self, part: Part, tables: &[Table]) -> Result<()> {
        let size = self.table.layout.size;
        for (groups, count) in groups_of(part, tables) {
            for start in (0..count).step_by(BATCH) {
                let count = BATCH.min(count - start);
                while !self.table.has_room(count) {
                    self.shared.grow(&mut self.table, part, &mut self.pieces)?;
                }
                unsafe { self.shared.merge(groups.add(start * size), count, &mut self.table, part, &mut self.pieces, false)? };
            }
        }
        Ok(())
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

    /// Hands over the merged groups of a part.
    fn finish(&mut self, part: Part, take: &mut dyn FnMut(&Table) -> Result<()>) -> Result<()> {
        self.groups = self.table.used << part.bits;
        self.all += self.table.used;
        self.table.has_own_texts = self.has_own_texts;
        take(&self.table)
    }
}

/// Where some tables have groups of a part, and in how many slots.
fn groups_of(part: Part, tables: &[Table]) -> impl Iterator<Item = (*const u8, usize)> {
    let ranges = tables.iter().flat_map(move |table| table.part(part).map(|range| (table, range)));
    ranges.filter(|(_, range)| !range.is_empty()).map(|(table, range)| (table.pointer(range.start), range.len()))
}

impl Groups<'_> {
    /// Turns complete groups into rows of the result, with one of the kernels for that.
    fn output(&self, rows: &GroupKernel, table: &Table, target: &mut Target, offsets: &mut [u32], start: usize, slots: usize) -> Result<()> {
        let first = self.first.as_ref().map_or(u64::MAX, SharedFirst::bound);
        let result = unsafe {
            match target {
                Target::Rows(writer) => {
                    let mut state = GroupState { rows: offsets.as_mut_ptr(), first, ..writer.state(slots)? };
                    rows.run(table.pointer(start), slots, &mut state).and_then(|()| writer.add(&state))
                }
                Target::Table(worker) => worker.add(rows, table.pointer(start), slots, GroupState { rows: offsets.as_mut_ptr(), first, ..NO_STATE }),
            }
        };
        match result {
            // Which groups are next to each other is up to chance, so each one has to fail on its own.
            Err(Error::Compiler(error)) if error.is_about_row() && slots > 1 => (start..start + slots).try_for_each(|slot| self.output(rows, table, target, offsets, slot, 1)),
            Err(Error::Compiler(error)) if error.is_about_row() => target.writer().leave_out(error.into()),
            // A sum that doesn't fit is an error for every group.
            result => result,
        }
    }
}

/// Where a thread puts what it makes from complete groups.
enum Target<'a> {
    Rows(Box<Writer<'a>>),
    Table(Box<group_table::Worker<'a>>),
}

impl<'a> Target<'a> {
    fn writer(&self) -> &Writer<'a> {
        match self {
            Target::Rows(writer) => writer,
            Target::Table(worker) => &worker.rows.writer,
        }
    }

    fn writer_mut(&mut self) -> &mut Writer<'a> {
        match self {
            Target::Rows(writer) => writer,
            Target::Table(worker) => &mut worker.rows.writer,
        }
    }
}

/// Makes what a thread needs for turning groups into rows.
type NewTarget<'a> = dyn Fn() -> Target<'a> + Sync + 'a;

/// What a thread has while it goes through complete groups.
struct Thread<'a> {
    shared: &'a Groups<'a>,
    /// Its part of each grouping that is still to come. Only there if it has added something.
    collectors: Vec<Option<Collector<'a>>>,
    /// For groupings that need the groups as a table, by the grouping that these are from, and then by the next one.
    tables: Vec<Vec<Option<(Batch<'a>, group_table::Buffers)>>>,
    target: Target<'a>,
    /// For groups that are sorted. Only there if it has added some.
    writers: Vec<Option<Writer<'a>>>,
    /// Texts that were put together from several pieces.
    texts: Texts<'a>,
    buffers: Buffers,
    /// Where in a table the groups are, or the numbers of rows, and hashes.
    offsets: Vec<u32>,
    hashes: Vec<u32>,
}

impl<'a> Thread<'a> {
    fn new(shared: &'a Groups<'a>, target: &NewTarget<'a>) -> Self {
        let table = |(_, next): &'a (usize, NextKernel<'a>)| if let NextKernel::Table { reader, .. } = next { Some((reader.batch(), group_table::Buffers::default())) } else { None };
        let buffer = || vec![0; BATCH + 8];
        Thread {
            shared,
            collectors: shared.groupings.iter().map(|_| None).collect(),
            tables: shared.groupings.iter().map(|grouping| grouping.next.iter().map(table).collect()).collect(),
            target: target(),
            writers: shared.sorted.iter().map(|_| None).collect(),
            texts: Texts::new(shared.memory),
            buffers: Buffers::default(),
            offsets: buffer(),
            hashes: buffer(),
        }
    }

    /// Takes the complete groups of a grouping to wherever they go.
    fn add(&mut self, number: usize, table: &Table) -> Result<()> {
        let Thread { shared, collectors, tables, target, writers, texts, buffers, offsets, hashes } = self;
        if table.used == 0 {
            return Ok(());
        }
        let from = &shared.groupings[number];
        unsafe { from.finish_texts(table, texts, buffers)? };
        // Then these are gone soon, so whoever keeps one of them needs a copy. Otherwise, all groupings share them.
        let has_own_texts = table.has_own_texts;
        for ((to, next), own) in from.next.iter().zip(&mut tables[number]) {
            let collector = collector(&mut collectors[*to], shared, *to, table.used)?;
            match next {
                NextKernel::Rows(ways) => collector.add_groups(table, ways, offsets, has_own_texts)?,
                NextKernel::Table { rows, reader, ways } => {
                    let (batch, buffers) = own.as_mut().expect("it was made for this");
                    for (start, slots) in parts(table) {
                        let state = GroupState { rows: offsets.as_mut_ptr(), ..NO_STATE };
                        unsafe {
                            let mut columns = buffers.read(reader, rows, table.pointer(start), slots, state)?;
                            let rows = columns.rows;
                            if rows > 0 {
                                add_batch(batch, &mut columns, rows, &NO_STATE, [(&mut *collector, ways)].into_iter(), empty(), 0, [hashes, offsets])?;
                            }
                        }
                    }
                }
                NextKernel::Count { field } => collector.table.add_to_only_group(*field, table.used),
            }
        }
        for (sorted, writer) in shared.sorted.iter().zip(writers) {
            let Some((_, rows)) = sorted.groups.as_ref().filter(|(from, _)| *from == number) else { continue };
            let writer = writer.get_or_insert_with(|| Writer::new(&sorted.results));
            if has_own_texts {
                writer.copy_texts();
            }
            for (start, slots) in parts(table) {
                let mut state = GroupState { rows: offsets.as_mut_ptr(), ..writer.state(slots)? };
                unsafe { rows.run(table.pointer(start), slots, &mut state)? };
                writer.add(&state)?;
            }
        }
        target.writer_mut().start_groups();
        if has_own_texts {
            target.writer_mut().copy_texts();
        }
        from.rows.iter().try_for_each(|rows| parts(table).try_for_each(|(start, slots)| shared.output(rows, table, target, offsets, start, slots)))?;
        target.writer_mut().end_groups()
    }
}

/// A thread's part of a grouping, which may be new. Its table starts with enough room for this many groups, if they aren't too many.
fn collector<'c, 'a>(own: &'c mut Option<Collector<'a>>, shared: &'a Groups<'a>, number: usize, groups: usize) -> Result<&'c mut Collector<'a>> {
    match own {
        Some(collector) => Ok(collector),
        none => Ok(none.insert(Collector::new(shared, number, (2 * groups).next_power_of_two().clamp(2, START_SLOTS))?)),
    }
}

/// Groups that are ready to be merged.
enum ToMerge<'a> {
    Part(Part, Vec<Chunk<'a>>),
    /// The same if there's little memory. Some of them can be on disk, and nothing else needs their texts.
    OnDisk(Part, Vec<Chunk<'a>>, Vec<Block>, Vec<OldTexts<'a>>, Option<Unfinished<'a>>),
    /// All groups of one of the threads' tables. Either no other thread has any, or it doesn't matter.
    Table(usize),
}

/// Merges what all threads have for the groupings of a stage, which is given for each of them. `start` makes what a thread needs for the
/// complete groups, and `take` gets these, together with the position of their grouping in the stage. Also returns how many groups there were.
fn merge_all<'a, T: Send>(
    stage: &'a [Shared<'a>],
    collectors: Vec<Vec<Collector<'a>>>,
    stop: &Stop,
    start: impl Fn() -> Result<T> + Sync,
    take: impl Fn(&mut T, usize, &Table) -> Result<()> + Sync,
) -> Result<(Vec<T>, usize)> {
    let mut all_tables: Vec<Vec<Table>> = vec![];
    let mut parts = vec![];
    for (number, collectors) in collectors.into_iter().enumerate() {
        let most_bits = stage[number].bits;
        let is_scarce = stage[number].on_disk.as_ref().is_some_and(|on_disk| on_disk.chosen.is_in_use());
        let mut chunks: Vec<(Vec<Chunk>, Vec<Block>, Vec<OldTexts>)> = (0..1 << most_bits).map(|_| Default::default()).collect();
        let (mut tables, mut is_partitioned, mut text) = (vec![], false, 0);
        for mut collector in collectors {
            collector.end_morsel(true)?;
            text += collector.pieces.bytes();
            tables.push(collector.table);
            if let Some(mut partitions) = collector.partitions {
                is_partitioned = true;
                for (part, (chunks, blocks, texts)) in chunks.iter_mut().enumerate() {
                    chunks.append(&mut partitions.take(part));
                    blocks.append(&mut partitions.blocks[part]);
                    if is_scarce {
                        texts.push(collector.texts.start_partition_again(part));
                    }
                }
            }
        }
        if stage[number].grouping.is_total {
            if tables.is_empty() {
                tables.push(stage[number].table(2)?);
            }
            tables[0].only_group();
        }
        if !is_partitioned && (tables.len() == 1 || stage[number].grouping.passes_on) {
            parts.extend((0..tables.len()).map(|table| (number, ToMerge::Table(table))));
        } else if !tables.is_empty() {
            // If everything is still in the tables, they can be split into any number of partitions.
            let groups = tables.iter().map(|t| t.used).sum::<usize>();
            let wanted = (groups / SMALL_PARTITION + 1).max(stage[number].parts_for_texts(text, &tables));
            let bits = if is_partitioned { most_bits } else { wanted.ilog2().min(most_bits as u32) as usize };
            parts.extend(chunks.into_iter().take(1 << bits).enumerate().map(|(part, (chunks, blocks, texts))| {
                let part = Part { number: part, bits };
                let unfinished = stage[number].on_disk.as_ref().filter(|_| is_scarce && blocks.is_empty()).map(OnDisk::unfinished);
                (number, if is_scarce { ToMerge::OnDisk(part, chunks, blocks, texts, unfinished) } else { ToMerge::Part(part, chunks) })
            }));
        }
        all_tables.push(tables);
    }
    // The largest ones first, so that all threads finish at about the same time. Those on disk come after all others, because there's more memory for them then. They also wait for the
    // others, so these must have started before.
    parts.sort_by_cached_key(|(number, part)| {
        let bytes = |chunks: &[Chunk]| chunks.iter().map(|chunk| chunk.used).sum::<usize>();
        match part {
            ToMerge::Part(_, chunks) => (false, Reverse(bytes(chunks))),
            ToMerge::OnDisk(_, chunks, blocks, ..) => (!blocks.is_empty(), Reverse(bytes(chunks) + blocks.iter().map(Block::len).sum::<usize>())),
            ToMerge::Table(table) => (false, Reverse(all_tables[*number][*table].used * stage[*number].layout().size)),
        }
    });
    let threads = stage.first().map_or(1, |shared| shared.options.threads).min(parts.len()).max(1);
    let (sender, ready) = crossbeam_channel::unbounded();
    parts.into_iter().for_each(|part| sender.send(Ok(part)).expect("the queue is open"));
    drop(sender);

    let start = || Ok((stage.iter().map(Merger::new).collect::<Result<Vec<_>>>()?, start()?));
    let results = run_workers(threads, ready, stop, start, |(mergers, target), (number, part)| {
        let (merger, tables) = (&mut mergers[number], &all_tables[number]);
        match part {
            ToMerge::Part(part, chunks) => {
                merger.has_own_texts = false;
                merger.run(part, chunks, tables, &mut |table| take(target, number, table))
            }
            ToMerge::OnDisk(part, chunks, blocks, texts, _unfinished) => {
                merger.run_from_disk(part, chunks, blocks, texts, tables, &mut |table| take(target, number, table))
            }
            ToMerge::Table(table) => {
                merger.all += tables[table].used;
                take(target, number, &tables[table])
            }
        }
    })?;
    let count = results.iter().flat_map(|(mergers, _)| mergers).map(|merger| merger.all).sum();
    Ok((results.into_iter().map(|(_, target)| target).collect(), count))
}

impl<'a> SortedGroups<'a> {
    /// Sorts the rows of all threads, and adds what's left of each group to their grouping.
    fn finish(&self, shared: &'a Groups<'a>, writers: Vec<Writer<'a>>, threads: Vec<Thread<'a>>, target: &NewTarget<'a>, cancel: &Cancel) -> Result<Vec<Thread<'a>>> {
        let options = shared.options;
        let adding = AddingLeft { sorted: self, shared, waiting: Mutex::new(threads), target };
        // Putting texts together makes another copy of them.
        let of_texts = if let LeftOfGroup::Text { .. } = self.plan.left { writers.iter().map(Writer::text_bytes).sum() } else { 0 };
        if let Some(on_disk) = self.on_disk
            && on_disk.has_ranges(writers.iter().flat_map(Writer::chunks), of_texts)?
        {
            let ranges = rows::to_ranges(writers, options.threads, cancel)?;
            let done = match sort::on_disk::parts_of(on_disk, ranges) {
                Some((split, writers)) => in_parts(&adding, on_disk, split, writers, cancel)?,
                None => vec![],
            };
            return Ok(adding.all_threads(done));
        }
        let (chunks, mut texts): (Vec<_>, Vec<_>) = writers.into_iter().map(Writer::into_rows).unzip();
        let (rows, new) = self.left_of((chunks.into_iter().flatten().collect(), None), options, options.threads, cancel)?;
        // The keys still have the old ones.
        if self.plan.group.texts == 0 && !new.is_empty() {
            texts.clear();
        }
        let batches = rows.iter().flat_map(|rows| rows.numbers.chunks(BATCH * self.plan.table.width));
        let done = in_parallel(options.threads, batches, cancel, || adding.thread(), |thread, rows| adding.add(thread, rows))?;
        // Groups have copies of their strings by now.
        drop((texts, new));
        Ok(adding.all_threads(done))
    }

    /// Sorts rows, and returns what's left of each group, with the texts that were made for that. If `keep` is there, the rows stay in it.
    fn left_of(&self, (chunks, keep): (Vec<rows::Chunk<'a>>, Option<&mut Vec<rows::Chunk<'a>>>), options: &Options, threads: usize, cancel: &Cancel) -> Result<(Vec<rows::Chunk<'a>>, Vec<Texts<'a>>)> {
        let compiler::SortedGroups { output, group, left, .. } = self.plan;
        Ok(match (&output.order, left) {
            (Some(order), LeftOfGroup::Ranks { ranks, is_distinct, value }) => {
                let of = sort::Quantiles { ranks, is_distinct: *is_distinct, value: value.clone(), group: *group };
                (sort::ranks(&self.results, order, &of, &options.sort, (chunks, keep), threads, cancel)?, vec![])
            }
            (Some(order), LeftOfGroup::Text { .. }) => sort::text_groups(&self.results, order, self.plan, &options.sort, (chunks, keep), threads, cancel)?,
            // All of them are the same, so any row has the values with all ranks.
            (None, _) => {
                let mut rows: Vec<rows::Chunk> = chunks;
                rows.retain(|rows| !rows.numbers.is_empty());
                rows.truncate(1);
                for rows::Chunk { numbers, .. } in &mut rows {
                    numbers.truncate(output.width);
                    let LeftOfGroup::Ranks { ranks, value, .. } = left else { continue };
                    ranks[1..].iter().for_each(|rank| if rank.is_value() { numbers.extend_from_within(value.clone()) } else { numbers.push(0) });
                }
                (rows, vec![])
            }
        })
    }
}

/// Adds what's left of each group to its grouping.
struct AddingLeft<'s, 'a> {
    sorted: &'s SortedGroups<'a>,
    shared: &'a Groups<'a>,
    /// Threads that have nothing to do with it so far.
    waiting: Mutex<Vec<Thread<'a>>>,
    target: &'s NewTarget<'a>,
}

impl<'s, 'a> AddingLeft<'s, 'a> {
    /// Those that have added something, and all others.
    fn all_threads(&self, done: Vec<(Thread<'a>, Batch<'s>, group_table::Buffers)>) -> Vec<Thread<'a>> {
        let waiting = std::mem::take(&mut *self.waiting.lock().unwrap());
        done.into_iter().map(|(thread, ..)| thread).chain(waiting).collect()
    }

    /// At most a batch of them. Copies their strings.
    fn add(&self, (thread, batch, buffers): &mut (Thread<'a>, Batch<'s>, group_table::Buffers), rows: &[i64]) -> Result<()> {
        let to = self.sorted.plan.to;
        let mut columns = buffers.of_rows(&self.sorted.reader, rows);
        let rows = columns.rows;
        let collector = collector(&mut thread.collectors[to], self.shared, to, START_SLOTS)?;
        unsafe { add_batch(batch, &mut columns, rows, &NO_STATE, [(collector, &self.sorted.ways)].into_iter(), empty(), 0, [&mut thread.hashes, &mut thread.offsets]) }
    }
}

impl<'s, 'a> Calculate<'a> for AddingLeft<'s, 'a> {
    type Thread = (Thread<'a>, Batch<'s>, group_table::Buffers);
    const ROWS: &'static str = "partitions of sorted groups";
    const TOGETHER: &'static str = "of one group";

    fn needs(&self, rows: usize, all: usize) -> usize {
        // A copy of the rows while they are sorted. If their texts are put together, there's also one of these, and a row for each group.
        all + rows + if let LeftOfGroup::Text { .. } = self.sorted.plan.left { all } else { 0 }
    }

    fn thread(&self) -> Result<Self::Thread> {
        Ok((next_thread(self.shared, &self.waiting, self.target), self.sorted.reader.batch(), group_table::Buffers::default()))
    }

    fn calculate(&self, rows: Vec<rows::Chunk<'a>>, threads: usize, cancel: &Cancel) -> Result<Calculated<'a>> {
        let mut kept = vec![];
        let has_texts = self.sorted.plan.output.order.as_ref().is_some_and(|order| !order.strings.is_empty());
        let (rows, texts) = self.sorted.left_of((rows, has_texts.then_some(&mut kept)), self.shared.options, threads, cancel)?;
        Ok(Calculated { rows, kept: (kept, texts) })
    }

    fn pass_on(&self, thread: &mut Self::Thread, rows: rows::Chunk<'a>) -> Result<()> {
        rows.numbers.chunks(BATCH * self.sorted.plan.table.width).try_for_each(|rows| self.add(thread, rows))
    }
}

/// One that has something already, if there is any left.
fn next_thread<'a>(shared: &'a Groups<'a>, waiting: &Mutex<Vec<Thread<'a>>>, target: &NewTarget<'a>) -> Thread<'a> {
    let next = waiting.lock().unwrap().pop();
    next.unwrap_or_else(|| Thread::new(shared, target))
}

/// Merges what all threads have, and returns the result. For `running`, see [`Input::running`](crate::Input::running).
pub fn finish<'a>(shared: &'a Groups<'a>, workers: Vec<Worker<'a>>, running: &[u32], (to, on_disk): (Option<&'a dyn copy::Target>, Option<&'a SortOnDisk<'a>>), cancel: &Cancel) -> Result<Rows> {
    let stop = Stop::new(cancel);
    let results = Results::of_groups(shared.output, shared.memory, &stop, true).going_to(to).with_disk(on_disk);
    let table = shared.table.map(|table| group_table::Ending::new(table, shared.output, shared.memory, &stop, to, on_disk));
    finish_with(shared, workers, running, (&results, table.as_ref()), &stop, cancel)
}

fn finish_with<'a>(
    shared: &'a Groups<'a>,
    workers: Vec<Worker<'a>>,
    running: &[u32],
    (results, table): (&'a Results<'a>, Option<&'a group_table::Ending<'a>>),
    stop: &Stop,
    cancel: &Cancel,
) -> Result<Rows> {
    let target = move || table.map_or_else(|| Target::Rows(Box::new(Writer::new(results))), |table| Target::Table(Box::new(group_table::Worker::new(table))));
    let target: &NewTarget = &target;
    // By value instead of by thread.
    let mut to_sort: Vec<Vec<Writer>> = shared.sorted.iter().map(|_| vec![]).collect();
    let mut threads: Vec<Thread> = vec![];
    for worker in workers {
        assert!(!worker.places.is_some_and(|places| places.are_used()), "whoever reads the table says before a dictionary goes away");
        let mut thread = Thread::new(shared, target);
        thread.collectors.iter_mut().zip(worker.collectors).for_each(|(own, collector)| *own = Some(collector));
        threads.push(thread);
        to_sort.iter_mut().zip(worker.writers).for_each(|(all, writer)| all.push(writer));
    }
    // By grouping: what others have passed on to them already.
    let mut passed_on: Vec<Vec<Collector>> = shared.groupings.iter().map(|_| vec![]).collect();
    // They have to stay until the end, because later groups still have their addresses. Also how many groups they are from.
    let (mut texts, mut old_texts, mut count) = (vec![], vec![], 0);
    for stage in 0..=shared.groupings.last().expect("there is at least one").grouping.stage {
        let numbers = shared.stage(stage);
        let first = numbers.start;
        let mut collectors: Vec<Vec<Collector>> = vec![];
        for number in numbers.clone() {
            let of_threads = threads.iter_mut().filter_map(|thread| thread.collectors[number].take());
            collectors.push(of_threads.chain(std::mem::take(&mut passed_on[number])).collect());
        }
        for (number, collectors) in numbers.clone().zip(&mut collectors) {
            // If there's little memory, texts go away together with their partition, unless other groupings have some of its groups already.
            let is_scarce = shared.groupings[number].on_disk.as_ref().is_some_and(|on_disk| on_disk.chosen.is_in_use());
            let go_early = is_scarce && collectors.iter().all(|collector| collector.next.is_empty());
            let taken = collectors.iter_mut().map(|collector| if go_early { collector.texts.take_mixed() } else { std::mem::replace(&mut collector.texts, GroupTexts::new(&Layout::default(), None, shared.memory)) });
            texts.extend(taken);
        }
        for collector in collectors.iter_mut().flatten() {
            old_texts.append(&mut collector.passed_on);
            let next = std::mem::take(&mut collector.next).into_iter().zip(&collector.shared.next);
            next.for_each(|(next, (to, _))| passed_on[*to].push(next));
        }
        if !numbers.is_empty() {
            let waiting = Mutex::new(threads);
            let start = || Ok(next_thread(shared, &waiting, target));
            let (done, groups) = complete_all(&shared.groupings[numbers], collectors, running, (stop, cancel), start, |thread, number, table| thread.add(first + number, table))?;
            count += groups;
            on_disk::note(&shared.groupings[shared.stage(stage)], cancel);
            threads = done.into_iter().chain(waiting.into_inner().unwrap()).collect();
        }
        // Rows of the table are there from the start, and groups once their stage is done.
        for (number, sorted) in shared.sorted.iter().enumerate() {
            if sorted.groups.as_ref().map_or(0, |(from, _)| shared.groupings[*from].grouping.stage) == stage {
                let mut writers = std::mem::take(&mut to_sort[number]);
                writers.extend(threads.iter_mut().filter_map(|thread| thread.writers[number].take()));
                threads = sorted.finish(shared, writers, threads, target, cancel)?;
            }
        }
    }
    let (mut writers, mut workers) = (vec![], vec![]);
    let mut chunks = shared.left.take();
    for thread in threads {
        chunks.extend(thread.texts.into_chunks());
        match thread.target {
            Target::Rows(writer) => writers.push(*writer),
            Target::Table(worker) => workers.push(*worker),
        }
    }
    cancel.recorder().inspect(|recorder| recorder.finish_reading(count));
    if let Some(table) = table {
        // Their strings are copies already.
        free(chunks);
        return table.finish(workers, shared.options, cancel);
    }
    let rows = collect(results, writers, shared.options, cancel)?;
    chunks.extend(texts.into_iter().flat_map(GroupTexts::into_chunks));
    chunks.extend(old_texts.into_iter().flat_map(OldTexts::into_chunks));
    if let Some(to) = results.to.or(results.windows_to) {
        to.keep_texts(count, chunks)?;
        return Ok(rows);
    }
    rows.keep_texts(count, chunks, shared.memory)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, MemoryColumn, MemoryTable, Table};
    use compiler::{Aggregate, Comparison, Expr, Origin, Pipelines, Plan, Type};
    use std::collections::{BTreeMap, BTreeSet};

    /// SQL for most of this comes later, as subqueries in `FROM`.
    #[test]
    fn groups_of_groups() {
        // About 3 rows for each of 40,000 keys.
        let rows = || (0..120_000u64).map(|i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32).map(|hash| (hash as i64 % 40_000, (hash >> 16) as i64 % 1000));
        let (keys, values): (Vec<i64>, Vec<i64>) = rows().unzip();
        let table = Table::from(MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&keys)), ("v".into(), MemoryColumn::int64(&values))]));
        let mut groups: BTreeMap<i64, (i64, i64)> = BTreeMap::new();
        rows().for_each(|(k, v)| {
            let group = groups.entry(k).or_default();
            *group = (group.0 + 1, group.1 + v);
        });
        groups.retain(|_, (count, _)| *count > 1);

        let long = |number| Expr::column(number, Type::Int64);
        // SELECT k, count(*), sum(v) FROM t GROUP BY k HAVING count(*) > 1
        let first = || Plan::Filter {
            input: Box::new(Plan::Aggregate { input: Box::new(Plan::Scan { origin: Origin::Table(0), facts: table.schema().facts }), keys: vec![long(0)], sets: vec![], aggregates: vec![Aggregate::CountRows, Aggregate::Sum(long(1))] }),
            predicate: Expr::compare(Comparison::Gt, long(1), Expr::constant(1, Type::Int64)),
        };
        let second = |keys: Vec<Expr>, aggregates: Vec<Aggregate>| Plan::Aggregate { input: Box::new(first()), keys, sets: vec![], aggregates };
        let options = |strategy, table_size, merge_size, hash_mask| GroupOptions { strategy, table_size, merge_size, hash_mask, ..Default::default() };
        let all = [
            GroupOptions::default(),
            options(Strategy::Adaptive, 0, usize::MAX, u32::MAX),
            options(Strategy::Aggregate, 0, 1, u32::MAX),
            options(Strategy::Partition, 0, 1, u32::MAX),
            options(Strategy::Partition, 0, usize::MAX, 0xc0ff_0000),
        ];
        let run = |plan: Plan| {
            let columns = if let Plan::Aggregate { keys, aggregates, .. } = &plan { keys.len() + aggregates.len() } else { panic!() };
            let plan = Plan::Project { input: Box::new(plan), columns: (0..columns).map(long).collect() };
            let results = all.clone().map(|groups| {
                let engine = Engine::new(Options { threads: 3, groups, ..Options::default() });
                let pipelines = Pipelines::new(&plan, compiler::Hashing { mask: engine.options.groups.hash_mask, ..compiler::Hashing::default() }).unwrap();
                let rows = engine.run_table(&table, &pipelines, None, &QueryMemory::new(usize::MAX), &Cancel::new()).unwrap();
                let mut rows: Vec<Vec<String>> = rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect()).collect();
                rows.sort();
                rows
            });
            assert!(results.iter().all(|result| *result == results[0]));
            results[0].iter().map(|row| row.iter().map(|value| value.parse().unwrap()).collect()).collect::<Vec<Vec<i64>>>()
        };
        // Not even that needs any rows.
        let empty = Table::from(MemoryTable::new(vec![("k".into(), MemoryColumn::int64(&[]))]));
        let total = Plan::Aggregate { input: Box::new(Plan::Scan { origin: Origin::Table(0), facts: empty.schema().facts }), keys: vec![], sets: vec![], aggregates: vec![Aggregate::CountRows] };
        let total = Plan::Aggregate { input: Box::new(total), keys: vec![long(0)], sets: vec![], aggregates: vec![Aggregate::CountRows, Aggregate::Max(long(0))] };
        let pipelines = Pipelines::new(&Plan::Project { input: Box::new(total), columns: (0..3).map(long).collect() }, compiler::Hashing::default()).unwrap();
        let rows = Engine::new(Options::default()).run_table(&empty, &pipelines, None, &QueryMemory::new(usize::MAX), &Cancel::new()).unwrap();
        assert_eq!(rows.iter().map(|row| row.map(|value| value.unwrap().to_string()).collect::<Vec<_>>()).collect::<Vec<_>>(), [["0", "1", "0"]]);

        let sorted = |mut rows: Vec<Vec<i64>>| {
            rows.sort_by_key(|row| row.iter().map(|value| value.to_string()).collect::<Vec<_>>());
            rows
        };

        // As in Q13 of TPC-H: how many keys have how many rows. With distinct values, there are three stages.
        let distinct = Aggregate::Distinct(Box::new(Aggregate::Count(Expr::arithmetic(compiler::Arithmetic::Remainder, long(2), Expr::constant(10, Type::Int64), Type::Int64))));
        let mut expected: BTreeMap<i64, (i64, i64, i64, BTreeSet<i64>)> = BTreeMap::new();
        for (k, (count, sum)) in &groups {
            let group = expected.entry(*count).or_default();
            (group.0, group.1, group.2) = (group.0 + 1, group.1 + sum, group.2.max(*k));
            group.3.insert(sum % 10);
        }
        let expected = expected.into_iter().map(|(count, (groups, sum, max, last))| vec![count, groups, sum, max, last.len() as i64]).collect();
        let aggregates = vec![Aggregate::CountRows, Aggregate::Sum(long(2)), Aggregate::Max(long(0)), distinct];
        assert_eq!(run(second(vec![long(1)], aggregates)), sorted(expected));

        // Without keys, also if no groups are left.
        let count_distinct = |number| Aggregate::Distinct(Box::new(Aggregate::Count(long(number))));
        let expected = vec![
            groups.len() as i64,
            groups.values().map(|group| group.1).sum(),
            groups.values().map(|group| group.0).collect::<BTreeSet<_>>().len() as i64,
            groups.values().map(|group| group.1).collect::<BTreeSet<_>>().len() as i64,
        ];
        assert_eq!(run(second(vec![], vec![Aggregate::CountRows, Aggregate::Sum(long(2)), count_distinct(1), count_distinct(2)])), [expected]);
        let Plan::Filter { input, .. } = first() else { unreachable!() };
        let none = Plan::Filter { input, predicate: Expr::compare(Comparison::Lt, long(1), Expr::constant(0, Type::Int64)) };
        assert_eq!(run(Plan::Aggregate { input: Box::new(none), keys: vec![], sets: vec![], aggregates: vec![Aggregate::CountRows, count_distinct(2)] }), [[0, 0]]);
    }
}
