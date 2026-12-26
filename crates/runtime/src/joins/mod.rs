//! Queries over several tables. See [`Joins`] for how they are planned.
//!
//! ```text
//! table ──→ filters and lookups ──→ `store.rs` ──→ `table.rs` ─┐
//!                     ↑                                        │ for all but the last one
//!                     └────────────────────────────────────────┘
//! table ──→ filters and lookups ──→ `copies.rs` ──→ totals, groups or rows, as for a single table
//! ```
//!
//! 1. A table is read, and only the rows are left that pass its filter and have a match in the tables that it looks up
//!    (`lookup.rs`). That happens in [`Batch`](crate::batch::Batch), where a lookup is one of the filters. It only writes down the
//!    number of the matching key, and nothing is copied yet.
//! 2. These rows are stored, together with the numbers of the matching keys in other tables (`table.rs`), and an index to find them by
//!    their own key: a bitmap or a hash table (`index.rs`).
//! 3. What to read next is decided after every table, by a rule that can ask for estimates (`estimates.rs`).
//! 4. For the last table, `copies.rs` makes all combinations of a row and its matches, and gets the columns of the stored tables
//!    (`joined.rs`). Every row that arrives there has a match everywhere, so none of this work is thrown away. Unless there's a condition
//!    that no lookup can check.
//!
//! For joins that aren't inner ones, a lookup can also keep the rows without a match, and there can be conditions about a row and its
//! match (`check.rs`). Tables can also be read to mark the rows of a stored one that have a match (`marks.rs`). Then the stored one is
//! read again.

mod across;
mod building;
mod by_row;
mod check;
mod copies;
mod estimates;
mod filter;
mod hash_tables;
mod index;
mod joined;
mod lookup;
mod marks;
mod parts;
mod places;
mod store;
mod table;
#[cfg(test)]
mod tests;

pub use filter::KeyFilters;
pub use index::Tables;
pub use lookup::{KeyKernel, Lookup, LookupBuffers};

use crate::{
    ColumnType, Engine, Error, Input, Part, Result, Rows, Table,
    batch::{Batch, Filtering, Filters, TextKernels},
    limit::{QueryMemory, Reservation},
    memory::{self, StoredValues},
    schedule::{self, Cancel, Stop, in_parallel},
    sink::{BATCH, Sink},
};
use across::JoinedColumns;
use check::Check;
use compiler::{ColumnSource, Finished, JoinRule, Joins, Keeps, LastStage, LinkKind, MarkingStage, Scan, Stage, StoredOrder};
use copies::Copies;
use estimates::{Asked, Samples};
use marks::{Marking, Marks};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use store::Kept;
use table::{Layout, StoredColumn, StoredTable};

/// How queries with joins run. Anything but the default is only for tests and experiments.
#[derive(Clone)]
pub struct JoinOptions {
    /// Decides in which order the tables are read.
    pub rule: JoinRule,
    /// How many rows can be stored in the time that it takes to look at some rows of a table. It's only worth it if a wrong choice
    /// could store more than that.
    pub sample_price: usize,
    pub tables: Tables,
    pub filters: KeyFilters,
    /// Whether to sort rows with the same key if a condition is about a range, even if there are few of them.
    pub always_sorts: bool,
    /// Whether aggregates over all pairs in a range may do without the pairs. See [`Running`](compiler::Running).
    pub running: bool,
    /// Whether to first try it with [all conditions of single tables](compiler::Joins::filters_early) before the joins, even if they can fail.
    pub filters_early: bool,
    pub at_once: AtOnce,
    pub by_row: ByRows,
    /// Which bits of the hashes to use.
    pub hash_mask: u64,
}

/// If the last table has at least this many times as many rows as another one, storing the latter is right whatever is left of the others.
/// Otherwise, it could be better to look up rows from it, which is only known after the first one. Tables with 100,000 rows gain a bit more with 2
/// instead of 8, but a single thread may also have to store a million rows.
const FAR_LARGER: usize = 8;

/// Whether to group by the rows of a table instead of by its columns, see [`ByRow`](compiler::ByRow).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ByRows {
    Never,
    /// If that's probably faster.
    #[default]
    Adaptive,
    Always,
}

/// Which tables are read at the same time, if none of them needs another one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AtOnce {
    Never,
    /// Small ones, if that's probably faster.
    #[default]
    Small,
    Always,
}

impl Default for JoinOptions {
    fn default() -> Self {
        JoinOptions {
            rule: Arc::new(|joins, finished, estimates| joins.smallest_first(finished, None, estimates)),
            sample_price: 150_000,
            tables: Tables::Adaptive,
            filters: KeyFilters::Adaptive,
            always_sorts: false,
            running: true,
            filters_early: true,
            at_once: AtOnce::default(),
            by_row: ByRows::default(),
            hash_mask: u64::MAX,
        }
    }
}

/// How many rows were stored, and how often rows were looked up in stored tables, by queries with joins. That's what an order costs,
/// however fast both are.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct JoinedRows {
    pub stored: usize,
    pub looked_up: usize,
}

static STORED: AtomicUsize = AtomicUsize::new(0);
static LOOKED_UP: AtomicUsize = AtomicUsize::new(0);

impl JoinedRows {
    /// Since the process started.
    pub fn so_far() -> Self {
        JoinedRows { stored: STORED.load(Relaxed), looked_up: LOOKED_UP.load(Relaxed) }
    }

    pub fn since(self, before: Self) -> Self {
        JoinedRows { stored: self.stored - before.stored, looked_up: self.looked_up - before.looked_up }
    }
}

/// Tables that are stored, by the number of each one in the query.
type Stored<'a> = Vec<(usize, StoredTable<'a>)>;

fn find<'s, 'a>(stored: &'s Stored<'a>, table: usize) -> &'s StoredTable<'a> {
    &stored.iter().find(|(number, _)| *number == table).expect("it was stored before").1
}

/// The position of something that a scan has for each row.
fn position(scan: &Scan, source: ColumnSource) -> usize {
    match source {
        ColumnSource::Scan(position) => position,
        ColumnSource::Lookup(number) => scan.columns.len() + number,
        _ => unreachable!("it's from somewhere else"),
    }
}

impl Engine {
    /// `tables` are in the order of the query.
    pub(crate) fn run_joins(&self, tables: &[Arc<Table>], joins: &Joins, memory: &QueryMemory, cancel: &Cancel) -> Result<Rows> {
        let mut run = Run { engine: self, tables, joins, memory, cancel, finished: vec![], stored: vec![] };
        let nothing = || self.run(&NoRows, &[(&joins.without_rows, self.options.filtering)], memory, cancel);
        if joins.without_rows.kind.output().limit == Some(0) {
            return nothing();
        }
        let samples = Samples::default();
        loop {
            let asked = Asked { run: &run, samples: &samples };
            let stages = (self.options.joins.rule)(joins, &run.finished, &asked);
            if !joins.is_valid(&run.finished, &stages) {
                debug_assert!(false, "{stages:?} after {:?}", run.finished);
                return Err(compiler::Error::Unsupported("these joins, because no order for them was found".into()).into());
            }
            let stage = &stages[0];
            if stages.len() == 1 {
                let grouped = asked.grouped_rows(stage);
                if !grouped.is_empty() {
                    return run.by_row(stage, &joins.by_row(grouped, &run.finished));
                }
                let last = joins.last_stage(stage, &run.finished, self.options.groups.hash_mask, self.options.joins.running, None)?;
                return self.run(&LastTable { run: &run, stage, last: &last }, &[(&last.pipelines, self.options.filtering)], memory, cancel);
            }
            if let Some(table) = stage.marks {
                let rows = run.mark(stage, table)?;
                if run.is_enough(table, rows) {
                    return nothing();
                }
                continue;
            }
            // In the usual order, so that it's always the same one that counts if several fail or have no rows.
            for (stage, stored) in stages.iter().zip(run.stored_at_once(&stages[..run.at_once(&stages)])?) {
                let (finished, table) = stored?;
                let rows = finished.rows;
                run.add(finished, table);
                if run.is_enough(stage.table, rows) {
                    return nothing();
                }
            }
        }
    }
}

/// A query with joins while it runs.
struct Run<'a> {
    engine: &'a Engine,
    tables: &'a [Arc<Table>],
    joins: &'a Joins,
    memory: &'a QueryMemory,
    cancel: &'a Cancel,
    /// What's known about the tables that are stored, and the tables themselves.
    finished: Vec<Finished>,
    stored: Stored<'a>,
}

impl<'a> Run<'a> {
    /// How many of the next stages to run at the same time. That's faster if they are small, because a single thread reads such a table.
    fn at_once(&self, stages: &[Stage]) -> usize {
        let scan = |stage: &Stage| self.joins.skipping(stage.table, &[&stage.lookups[..], &stage.filters].concat(), &self.finished);
        let is_remote = |stage: &Stage| self.tables[stage.table].is_remote();
        let rows = |stage: &Stage| self.joins.tables[stage.table].schema.estimated_rows;
        // If the statistics rule out all rows of the first one, the query is probably done after it.
        let has_rows = |first: &Stage| self.tables[first.table].needed_rows(&scan(first)) > 0;
        // If they are remote, most of the time goes to waiting, and it doesn't matter much if one was stored for nothing.
        let is_worth_it = |stage: &&Stage| {
            let is_small = self.tables[stage.table].is_for_one_thread(&scan(stage));
            is_small && (is_remote(stage) || rows(stage).saturating_mul(FAR_LARGER) <= rows(&stages[stages.len() - 1]))
        };
        let count = match self.engine.options.joins.at_once {
            AtOnce::Small if has_rows(&stages[0]) => stages[..self.joins.at_once(stages, &self.finished)].iter().take_while(is_worth_it).count(),
            AtOnce::Always => compiler::independent(stages),
            _ => 1,
        };
        // A stage on its own can also read a stored table again.
        count.max(1)
    }

    /// Stores the tables of some stages that don't need each other. If the query ends with one of them, because it fails or has no rows, all
    /// after it stop. The ones before it still go on, because the first one decides what happens.
    #[allow(clippy::type_complexity)]
    fn stored_at_once(&self, stages: &[Stage]) -> Result<Vec<Result<(Finished, StoredTable<'a>)>>> {
        if let [stage] = stages {
            return Ok(vec![self.store(stage, self.cancel)]);
        }
        let cancels: Vec<Cancel> = stages.iter().map(|_| self.cancel.inner()).collect();
        // Each has a thread that waits for it, also if there are fewer for the work.
        let results = in_parallel(stages.len(), stages.iter().enumerate(), self.cancel, || Ok(vec![]), |results, (number, stage)| {
            let result = self.store(stage, &cancels[number]);
            if result.as_ref().map_or(true, |(finished, _)| self.is_enough(stage.table, finished.rows)) {
                cancels[number + 1..].iter().for_each(Cancel::cancel);
            }
            results.push((number, result));
            Ok(())
        })?;
        let mut results: Vec<_> = results.into_iter().flatten().collect();
        results.sort_unstable_by_key(|(number, _)| *number);
        Ok(results.into_iter().map(|(_, result)| result).collect())
    }

    /// Whether nothing else has to be read if there are this many rows left of a table. Without any, nothing has a match everywhere, whatever the
    /// other tables have.
    fn is_enough(&self, table: usize, rows: usize) -> bool {
        rows == 0 && self.joins.is_essential(table)
    }

    fn add(&mut self, finished: Finished, table: StoredTable<'a>) {
        // It may have been stored before.
        self.stored.retain(|(number, _)| *number != finished.stage.table);
        self.stored.push((finished.stage.table, table));
        self.finished.push(finished);
    }

    /// Reads a table, and stores the rows that are left.
    fn store(&self, stage: &Stage, cancel: &Cancel) -> Result<(Finished, StoredTable<'a>)> {
        let Run { engine, joins, memory, .. } = *self;
        let plan = joins.stored_stage(stage, &self.finished);
        let shared = store::Shared::new(&plan, &joins.tables[stage.table], &self.stored);
        let across = JoinedColumns::new(&plan.scan.joined, &self.stored, memory)?;
        let filters = self.filters(&plan.scan, &across, shared.reads())?;
        let start = || Ok(store::Worker::new(&shared, Batch::new(&filters, &plan.scan.columns), memory));
        let workers = self.scan(stage, &plan.scan, &Stop::new(cancel), start)?;
        let rows = workers.into_iter().map(|worker| worker.rows).collect();

        let without_match = |kept: Kept| if let Kept::Match(table) = kept { find(&self.stored, table).no_match() } else { 0 };
        let columns = shared.columns.iter().map(|(_, kept)| (*kept, without_match(*kept))).collect();
        let width = plan.key.width - plan.order.is_some() as usize;
        let layout = Layout { width, texts: &plan.key.texts, columns, can_be_missing: joins.can_be_missing(stage.table), only_keys: plan.only_keys };
        let mut table = StoredTable::new(rows, &layout, &engine.options, memory, cancel)?;
        table.is_needed |= joins.needs_presence(stage.table);
        let columns = table.columns.iter().map(|(number, column)| (*number, column.bounds)).collect();
        STORED.fetch_add(table.rows, Relaxed);
        // Strings take two numbers.
        let places = stage.keys.iter().scan(0, |next, key| {
            let at = *next;
            *next += 1 + plan.key.texts.contains(&at) as usize;
            Some((*key, at))
        });
        let key_values = places.filter_map(|(key, at)| Some((key, table.key_values(at)?))).collect();
        let finished = Finished {
            stage: stage.clone(),
            rows: table.rows,
            most_matches: table.most_matches,
            order: plan.order.clone().filter(|_| table.order().is_some()).map(|order| StoredOrder { has_ties: table.has_ties, ..order }),
            lookup_time: table.index.guess(),
            key_values,
            columns,
            matches: table.matches.iter().map(|(table, _)| *table).collect(),
            marks: table.marks.iter().map(|(link, _)| *link).collect(),
        };
        Ok((finished, table))
    }

    /// Reads a table to mark the rows of a stored one that have a match. Returns how many of the latter are left.
    fn mark(&mut self, stage: &Stage, stored: usize) -> Result<usize> {
        let (link, marks, rows, reservation) = self.marks(stage, stored)?;
        let nothing = Finished { stage: stage.clone(), rows, most_matches: 0, order: None, lookup_time: 0.0, key_values: Default::default(), columns: Default::default(), matches: vec![], marks: vec![] };
        self.finished.push(nothing);
        self.stored.iter_mut().find(|(number, _)| *number == stored).expect("it's stored").1.add_marks(link, marks, reservation);
        Ok(rows)
    }

    /// Returns the link that this is about, whether each row has a match, how many rows are left, and the memory for the marks.
    fn marks(&self, stage: &Stage, stored: usize) -> Result<(usize, StoredColumn, usize, Reservation<'a>)> {
        let Run { joins, memory, cancel, .. } = *self;
        let MarkingStage { scan, link, condition } = &joins.marking_stage(stage, &self.finished);
        let table = find(&self.stored, stored);
        let check = condition.as_ref().map(|condition| Check::new(condition, table, scan, &[stored], &self.stored, memory)).transpose()?;
        let marks = Marks::new(table, check.as_ref(), memory)?;
        {
            let marking = Marking { table, matches: scan.columns.len() + scan.lookups.len() - 1, check, marks: &marks };
            let across = JoinedColumns::new(&scan.joined, &self.stored, memory)?;
            let filters = self.filters(scan, &across, marking.reads())?;
            self.scan(stage, scan, &Stop::new(cancel), || Ok(marks::Worker::new(&marking, Batch::new(&filters, &scan.columns))))?;
        }
        let (column, marked) = marks.column(table);
        let rows = match joins.links[*link].kind {
            LinkKind::Semi => marked,
            LinkKind::Anti => table.rows - marked,
            _ => table.rows,
        };
        Ok((*link, column, rows, marks.reservation))
    }

    /// The filters of a stage, including its lookups. These always run on their own, before anything else needs the rows.
    fn filters<'s>(&'s self, scan: &'s Scan, across: &'s JoinedColumns, needed_after: Vec<usize>) -> Result<Filters<'s>> {
        let lookup = |lookup: &'s compiler::Lookup| {
            let check = lookup.condition.as_ref().map(|condition| Check::new(condition, find(&self.stored, lookup.table), scan, &[lookup.table], &self.stored, self.memory)).transpose()?;
            Ok(Lookup::new(lookup, find(&self.stored, lookup.table), check))
        };
        let lookups = scan.lookups.iter().map(lookup).collect::<Result<_>>()?;
        let filtering = if self.engine.options.filtering == Filtering::AnyOrder { Filtering::AnyOrder } else { Filtering::First };
        Ok(Filters::with_lookups(scan, lookups, &across.columns, needed_after, filtering))
    }

    /// Reads the table of a stage, from where it's stored if it's read again.
    fn scan<S: Sink + Send>(&self, stage: &Stage, scan: &Scan, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let is_impossible = |lookup: &compiler::Lookup| lookup.keeps == Keeps::Matched && find(&self.stored, lookup.table).index.keys == 0;
        if scan.lookups.iter().any(is_impossible) {
            return Ok(vec![start()?]);
        }
        if !stage.again {
            return self.engine.scan(&self.tables[stage.table], scan, Part::All, stop, start);
        }
        let table = find(&self.stored, stage.table);
        let mut columns = vec![StoredValues::NONE; self.joins.tables[stage.table].schema.columns.len()];
        for (number, column) in &table.columns {
            columns[*number] = StoredValues { values: column.all(), width: self.joins.tables[stage.table].schema.columns[*number].ty.stored().width() };
        }
        let others = table.matches.iter().chain(&table.marks);
        columns.extend(others.map(|(_, column)| StoredValues { values: column.all(), width: ColumnType::Int32.width() }));
        let (sender, ready) = crossbeam_channel::unbounded();
        memory::morsels(table.rows).for_each(|morsel| sender.send(Ok(morsel)).expect("the queue is open"));
        let threads = self.engine.options.threads.min(sender.len().max(1));
        drop(sender);
        let kernels = &TextKernels::new(&scan.columns);
        schedule::run_workers(threads, ready, stop, start, |sink, morsel| memory::run(&columns, morsel, kernels, sink, stop))
    }
}

/// The rows of the last table with all of their matches.
struct LastTable<'a> {
    run: &'a Run<'a>,
    stage: &'a Stage,
    last: &'a LastStage,
}

impl Input for LastTable<'_> {
    fn read<S: Sink + Send>(&self, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let (run, LastStage { scan, pipelines, rest_of, running, .. }) = (self.run, self.last);
        let functions = TextKernels::new(&pipelines.scan.columns);
        let copies = Copies::new(self.last, &functions, &run.stored, run.memory)?;
        let across = JoinedColumns::new(&scan.joined, &run.stored, run.memory)?;
        let filters = run.filters(scan, &across, copies.reads())?;
        let start = || Ok(copies::Worker::new(&copies, Batch::new(&filters, &scan.columns), stop, start()?));
        let mut workers = run.scan(self.stage, scan, stop, &start)?;
        // The rows that come after all others, and whether there's nothing to look up for them.
        let rest = match (rest_of, &copies.marks, running) {
            (Some(table), Some(marks), _) => Some((marks.missing(find(&run.stored, *table)), false)),
            (.., Some(running)) => Some(((0..find(&run.stored, running.table).rows as u32).collect(), true)),
            _ => None,
        };
        if let Some((rows, are_alone)) = rest.filter(|_| !stop.is_stopped()) {
            let next = copies.next_morsel();
            let parts = marks::parts(rows.len()).enumerate();
            let threads = run.engine.options.threads.min(parts.len()).max(1);
            // They go on with what the threads have so far.
            let before = Mutex::new(workers);
            let go_on = || {
                let before = before.lock().unwrap().pop();
                before.map_or_else(&start, Ok)
            };
            workers = in_parallel(threads, parts, run.cancel, go_on, |worker, (number, part)| {
                if stop.is_stopped() {
                    return Ok(());
                }
                worker.add_rest(next + number, rows[part].chunks(BATCH).map(|rows| rows.to_vec()), are_alone)
            })?;
            workers.append(&mut before.into_inner().unwrap());
        }
        Ok(workers.into_iter().map(|worker| worker.inner).collect())
    }

    fn running(&self) -> &[u32] {
        let Some(running) = self.last.running else { return &[] };
        let table = find(&self.run.stored, running.table);
        &table.starts().expect("it's sorted")[..=table.no_match() as usize]
    }
}

/// If it's known that there are none.
struct NoRows;

impl Input for NoRows {
    fn read<S: Sink + Send>(&self, _: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        Ok(vec![start()?])
    }
}

/// Rows are numbered with 32 bits.
fn too_many_rows() -> Error {
    compiler::Error::Unsupported("joins where more than 2^32 rows of a table have to be stored".into()).into()
}
