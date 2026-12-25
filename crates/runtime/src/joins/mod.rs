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
//! 4. For the last table, `copies.rs` makes all combinations of a row and its matches, and gets the columns of the stored tables.
//!    Every row that arrives there has a match everywhere, so none of this work is thrown away. Unless there's a condition that no
//!    lookup can check.

mod across;
mod building;
mod copies;
mod estimates;
mod filter;
mod hash_tables;
mod index;
mod lookup;
mod places;
mod store;
mod table;

pub use filter::KeyFilters;
pub use index::Tables;
pub use lookup::{Lookup, LookupBuffers};

use crate::{
    Engine, Error, Input, Part, Result, Rows, Table,
    batch::{Batch, Filtering, Filters, TextKernels},
    limit::QueryMemory,
    schedule::{Cancel, Stop},
    sink::Sink,
};
use across::JoinedColumns;
use compiler::{Finished, JoinRule, Joins, LastStage, Scan, Stage};
use copies::Copies;
use estimates::{Asked, Samples};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use table::StoredTable;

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
    /// Which bits of the hashes to use.
    pub hash_mask: u64,
}

impl Default for JoinOptions {
    fn default() -> Self {
        JoinOptions {
            rule: Arc::new(|joins, finished, estimates| joins.smallest_first(finished, None, estimates)),
            sample_price: 150_000,
            tables: Tables::Adaptive,
            filters: KeyFilters::Adaptive,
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

impl Engine {
    /// `tables` are in the order of the query.
    pub(crate) fn run_joins(&self, tables: &[Arc<Table>], joins: &Joins, cancel: &Cancel) -> Result<Rows> {
        let memory = &QueryMemory::new(self.options.query_memory);
        let mut run = Run { engine: self, tables, joins, memory, cancel, finished: vec![], stored: vec![] };
        let nothing = || self.run(&NoRows, &joins.without_rows, self.options.filtering, memory, cancel);
        if joins.without_rows.kind.output().limit == Some(0) {
            return nothing();
        }
        let samples = Samples::default();
        loop {
            let stages = (self.options.joins.rule)(joins, &run.finished, &Asked { run: &run, samples: &samples });
            debug_assert!(joins.is_valid(&run.finished, &stages), "{stages:?} after {:?}", run.finished);
            let stage = &stages[0];
            if stages.len() == 1 {
                let last = joins.last_stage(stage, &run.finished, self.options.groups.hash_mask)?;
                return self.run(&LastTable { run: &run, stage, last: &last }, &last.pipelines, self.options.filtering, memory, cancel);
            }
            if run.store(stage)? == 0 {
                // Then nothing has a match everywhere, whatever the other tables have.
                return nothing();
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

impl Run<'_> {
    /// Reads a table, and stores the rows that are left. Returns how many there are.
    fn store(&mut self, stage: &Stage) -> Result<usize> {
        let Run { engine, joins, memory, cancel, .. } = *self;
        let plan = joins.stored_stage(stage, &self.finished);
        let shared = store::Shared::new(&plan, &joins.tables[stage.table], stage, &self.stored);
        let across = JoinedColumns::new(&plan.scan.joined, &self.stored, memory)?;
        let filters = self.filters(&plan.scan, &across, shared.reads());
        let start = || Ok(store::Worker::new(&shared, Batch::new(&filters, &plan.scan.columns), memory));
        let workers = engine.scan(&self.tables[stage.table], &plan.scan, Part::All, &Stop::new(cancel), start)?;
        let rows = workers.into_iter().map(|worker| worker.rows).collect();

        let table = StoredTable::new(rows, &plan.key, &engine.options, memory, cancel)?;
        let columns = table.columns.iter().map(|(number, column)| (*number, column.bounds)).collect();
        STORED.fetch_add(table.rows, Relaxed);
        // Strings take two numbers.
        let places = stage.keys.iter().scan(0, |next, key| {
            let at = *next;
            *next += 1 + plan.key.texts.contains(&at) as usize;
            Some((*key, at))
        });
        let key_values = places.filter_map(|(key, at)| Some((key, table.key_values(at)?))).collect();
        self.finished.push(Finished { stage: stage.clone(), rows: table.rows, most_matches: table.most_matches, lookup_time: table.index.guess(), key_values, columns });
        self.stored.push((stage.table, table));
        Ok(self.finished.last().expect("it was just added").rows)
    }

    /// The filters of a stage, including its lookups. These always run on their own, before anything else needs the rows.
    fn filters<'s>(&'s self, scan: &'s Scan, across: &'s JoinedColumns, needed_after: Vec<usize>) -> Filters<'s> {
        let lookups = scan.lookups.iter().map(|lookup| Lookup::new(&lookup.key, find(&self.stored, lookup.table))).collect();
        let filtering = if self.engine.options.filtering == Filtering::AnyOrder { Filtering::AnyOrder } else { Filtering::First };
        Filters::with_lookups(scan, lookups, &across.columns, needed_after, filtering)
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
        let (run, LastStage { scan, pipelines, .. }) = (self.run, self.last);
        let functions = TextKernels::new(&pipelines.scan.columns);
        let copies = Copies::new(self.last, self.stage, &functions, &run.stored, run.memory)?;
        let across = JoinedColumns::new(&scan.joined, &run.stored, run.memory)?;
        let filters = run.filters(scan, &across, copies.reads());
        let start = || Ok(copies::Worker::new(&copies, Batch::new(&filters, &scan.columns), stop, start()?));
        Ok(run.engine.scan(&run.tables[self.stage.table], scan, Part::All, stop, start)?.into_iter().map(|worker| worker.inner).collect())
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
