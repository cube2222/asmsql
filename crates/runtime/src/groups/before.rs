//! Groups of the rows of a table before these go through something expensive, see [`EarlyStage`].
//!
//! They work like any other groups. If there are too many of them for a thread's table, they go on right away if a good part of the rows shared one. Otherwise,
//! partitions collect them, and once all rows are read, all threads together merge these. So each group is only looked up once then.

use super::{BATCH, Collector, Groups, Merger, Part, START_SLOTS, Shared, Table, merge_all, parts};
use crate::{
    Options, Result,
    batch::{Batch, Columns, Filters, TableKernel},
    group_table,
    limit::QueryMemory,
    schedule::Stop,
    sink::{GroupKernel, NO_STATE},
    text::LeftTexts,
};
use compiler::{EarlyStage, GroupState, Ways};
use std::sync::Mutex;

/// What all threads share.
pub struct EarlyGroups<'a> {
    groups: Groups<'a>,
    ways: Ways<TableKernel<'a>>,
    rows: GroupKernel<'a>,
    reader: group_table::Reader<'a>,
    stage: &'a EarlyStage,
}

impl<'a> EarlyGroups<'a> {
    pub fn new(stage: &'a EarlyStage, options: &'a Options, memory: &'a QueryMemory, stop: &'a Stop, left: &'a LeftTexts<'a>) -> Self {
        debug_assert!(stage.grouping.texts.is_empty(), "the final groups would need their pieces, too");
        let groups = Groups {
            options,
            memory,
            tables: &[],
            sorted: vec![],
            groupings: vec![Shared::new(&stage.grouping, options, memory, None, 100, left)],
            enough: None,
            first: None,
            stop,
            table: None,
            output: stage.last.pipelines.kind.output(),
            left,
            expected_rows: None,
        };
        EarlyGroups {
            groups,
            ways: stage.ways.each(TableKernel::new),
            rows: GroupKernel::new(&stage.rows),
            reader: group_table::Reader::new(&stage.table, [], memory),
            stage,
        }
    }
}

/// Takes the rows that some groups have become.
pub type Take<'t> = &'t mut dyn FnMut(&mut dyn Columns, usize) -> Result<()>;

pub struct EarlyWorker<'a> {
    shared: &'a EarlyGroups<'a>,
    collector: Collector<'a>,
    /// All groups from before, while a trial has its own.
    before_trial: Option<Collector<'a>>,
    batch: Batch<'a>,
    /// For passing rows from one loop to the next.
    hashes: Vec<u32>,
    numbers: Vec<u32>,
    passing: Passing,
}

/// What a thread needs to make rows of groups.
#[derive(Default)]
struct Passing {
    buffers: group_table::Buffers,
    numbers: Vec<u32>,
}

impl Passing {
    fn pass_on(&mut self, shared: &EarlyGroups, table: &Table, take: Take) -> Result<()> {
        self.numbers.resize(BATCH + 8, 0);
        for (start, slots) in parts(table) {
            let state = GroupState { rows: self.numbers.as_mut_ptr(), ..NO_STATE };
            let mut batch = unsafe { self.buffers.read(&shared.reader, &shared.rows, table.pointer(start), slots, state)? };
            let rows = batch.rows;
            if rows > 0 {
                take(&mut batch, rows)?;
            }
        }
        Ok(())
    }
}

impl<'a> EarlyWorker<'a> {
    /// The filters are those of [`EarlyStage::scan`].
    pub fn new(shared: &'a EarlyGroups<'a>, filters: &'a Filters<'a>) -> Result<Self> {
        let buffer = || vec![0; BATCH + 8];
        let batch = Batch::new(filters, &shared.stage.scan.columns);
        Ok(EarlyWorker { shared, collector: Collector::new(&shared.groups, 0, START_SLOTS)?, before_trial: None, batch, hashes: buffer(), numbers: buffer(), passing: Passing::default() })
    }

    /// Adds the rows of a batch. `take` gets groups if they should go on right away.
    ///
    /// # Safety
    /// See [`Sink::batch`](crate::sink::Sink::batch).
    pub unsafe fn add(&mut self, columns: &mut dyn Columns, rows: usize, take: Take) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left == 0 {
            self.batch.end(0);
            return Ok(());
        }
        let EarlyWorker { shared, collector, batch, hashes, numbers, passing, .. } = self;
        if collector.direct == 0 && !collector.table.has_room(left) && !collector.can_grow(left) && !collector.few_share() {
            passing.pass_on(shared, &collector.table, take)?;
            collector.table.clear();
            (collector.rows, collector.was_full) = (0, true);
        }
        let mut needed = 0;
        collector.add(left, &shared.ways, |kernel, state| {
            (state.hashes, state.rows) = (hashes.as_mut_ptr(), numbers.as_mut_ptr());
            unsafe { batch.run(columns, kernel, &raw mut *state)? };
            needed = state.buffered as usize;
            Ok(needed)
        })?;
        batch.end(needed);
        Ok(())
    }

    /// Whether its groups are too many for a table.
    pub fn has_partitions(&self) -> bool {
        self.collector.partitions.is_some()
    }

    /// How many groups are in its table.
    pub fn groups(&self) -> usize {
        self.collector.table.used
    }

    /// About how many groups fit into its table.
    pub fn capacity(&self) -> usize {
        self.collector.shared.options.groups.table_size / self.collector.shared.layout().size / 2
    }

    /// Sets all groups aside, so that a trial with at most this many rows only measures what it takes for its own. All of them fit into its table right away. Growing one would take
    /// longer than the rows do later.
    pub fn start_trial(&mut self, rows: usize) -> Result<()> {
        let mut own = Collector::new(&self.shared.groups, 0, START_SLOTS.max((2 * rows).next_power_of_two()))?;
        own.table_size = usize::MAX;
        self.before_trial = Some(std::mem::replace(&mut self.collector, own));
        Ok(())
    }

    /// Goes back to the groups from before. Those of the trial have to be [passed on](Self::pass_on) already.
    pub fn end_trial(&mut self) {
        assert!(self.collector.table.used == 0 && self.collector.partitions.is_none(), "a trial passes on all of its groups");
        self.collector = self.before_trial.take().expect("a trial has started");
    }

    /// Passes on everything that this thread has so far.
    pub fn pass_on(&mut self, take: Take) -> Result<()> {
        let EarlyWorker { shared, collector, passing, .. } = self;
        let of = collector.shared;
        if let Some(mut partitions) = collector.partitions.take() {
            collector.window.start_empty();
            let tables = [std::mem::replace(&mut collector.table, of.table(START_SLOTS)?)];
            let mut merger = Merger::new(of)?;
            for (number, chunks) in partitions.finish().iter_mut().enumerate() {
                merger.run(Part { number, bits: shared.groups.groupings[0].bits }, std::mem::take(chunks), &tables, &mut |table| passing.pass_on(shared, table, take))?;
            }
        } else {
            passing.pass_on(shared, &collector.table, take)?;
            collector.table.clear();
        }
        collector.rows = 0;
        Ok(())
    }
}

/// Merges what's left in all threads, and passes on these groups. Each thread also has something that takes them, which is returned after that. `new`
/// makes one for a thread that has nothing yet.
pub fn finish<'a, T: Send>(shared: &EarlyGroups<'a>, workers: Vec<(EarlyWorker<'a>, T)>, stop: &Stop, new: impl Fn() -> Result<T> + Sync, take: impl Fn(&mut T, &mut dyn Columns, usize) -> Result<()> + Sync) -> Result<Vec<T>> {
    let (collectors, waiting): (Vec<Collector>, Vec<T>) = workers.into_iter().map(|(worker, rest)| (worker.collector, rest)).unzip();
    let waiting = Mutex::new(waiting);
    let start = || {
        let next = waiting.lock().unwrap().pop();
        Ok((next.map_or_else(&new, Ok)?, Passing::default()))
    };
    let (done, _) = merge_all(&shared.groups.groupings, vec![collectors], stop, start, |(rest, passing), _, table| {
        passing.pass_on(shared, table, &mut |columns, rows| take(rest, columns, rows))
    })?;
    // Each table is merged on its own, or there are more partitions than threads. So there are at least as many threads as before.
    assert!(waiting.into_inner().unwrap().is_empty(), "every thread goes on with what another one had");
    Ok(done.into_iter().map(|(rest, _)| rest).collect())
}
