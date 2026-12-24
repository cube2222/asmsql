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
//!    first matching row, and nothing is copied yet.
//! 2. These rows are stored, together with the numbers of the matching ones in other tables, and get a hash table.
//! 3. For the last table, `copies.rs` makes all combinations of a row and its matches, and gets the columns of the stored tables.
//!    Every row that arrives there has a match everywhere, so none of this work is thrown away. Unless there's a condition that no
//!    lookup can check.

mod copies;
mod lookup;
mod store;
mod table;

pub use lookup::{Lookup, LookupBuffers};

use crate::{
    Engine, Error, Input, Result, Rows, Table,
    batch::{Batch, Filtering, Filters, TextKernels},
    limit::QueryMemory,
    schedule::{Cancel, Stop},
    sink::Sink,
};
use compiler::{Finished, JoinRule, Joins, LastStage, Scan, Stage};
use copies::Copies;
use std::sync::Arc;
use table::StoredTable;

/// How queries with joins run. Anything but the default is only for tests and experiments.
#[derive(Clone)]
pub struct JoinOptions {
    /// Decides in which order the tables are read.
    pub rule: JoinRule,
    /// Which bits of the hashes to use.
    pub hash_mask: u64,
}

impl Default for JoinOptions {
    fn default() -> Self {
        JoinOptions { rule: Arc::new(|joins, finished| joins.smallest_first(finished, None)), hash_mask: u64::MAX }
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
        let memory = QueryMemory::new(self.options.query_memory);
        let nothing = || self.run(&NoRows, &joins.without_rows, self.options.filtering, &memory, cancel);
        if joins.without_rows.kind.output().limit == Some(0) {
            return nothing();
        }
        let (mut finished, mut stored): (Vec<Finished>, Stored) = (vec![], vec![]);
        loop {
            let stages = (self.options.joins.rule)(joins, &finished);
            debug_assert!(joins.is_valid(&finished, &stages), "{stages:?} after {finished:?}");
            let stage = &stages[0];
            if stages.len() == 1 {
                let last = joins.last_stage(stage, &finished, self.options.groups.hash_mask)?;
                let input = JoinedTables { engine: self, table: &tables[stage.table], stage, last: &last, stored: &stored, memory: &memory };
                return self.run(&input, &last.pipelines, self.options.filtering, &memory, cancel);
            }
            let (table, known) = self.store(&tables[stage.table], joins, stage, &finished, &stored, &memory, cancel)?;
            if table.rows == 0 {
                // Then nothing has a match everywhere, whatever the other tables have.
                return nothing();
            }
            stored.push((stage.table, table));
            finished.push(known);
        }
    }

    /// Reads a table, and stores the rows that are left.
    #[allow(clippy::too_many_arguments)]
    fn store<'m>(
        &self, table: &Table, joins: &Joins, stage: &Stage, finished: &[Finished], stored: &Stored<'m>, memory: &'m QueryMemory, cancel: &Cancel,
    ) -> Result<(StoredTable<'m>, Finished)> {
        let plan = joins.stored_stage(stage, finished);
        let rows = {
            let shared = store::Shared::new(&plan, &joins.tables[stage.table], stage, stored);
            let filters = Filters::with_lookups(&plan.scan, lookups(&plan.scan, stored), shared.reads(), self.filtering_for_lookups());
            let stop = Stop::new(cancel);
            let workers = self.scan(table, &plan.scan, &stop, || Ok(store::Worker::new(&shared, Batch::new(&filters, &plan.scan.columns), memory)))?;
            workers.into_iter().map(|worker| worker.rows).collect()
        };
        let table = StoredTable::new(rows, &plan.key, self.options.joins.hash_mask, memory, cancel)?;
        let columns = table.columns.iter().map(|(number, column)| (*number, column.bounds)).collect();
        let known = Finished { stage: stage.clone(), rows: table.rows, most_matches: table.most_matches, columns };
        Ok((table, known))
    }

    /// Lookups always run on their own, before anything else needs the rows.
    fn filtering_for_lookups(&self) -> Filtering {
        if self.options.filtering == Filtering::AnyOrder { Filtering::AnyOrder } else { Filtering::First }
    }
}

fn lookups<'a>(scan: &'a Scan, stored: &'a Stored) -> Vec<Lookup<'a>> {
    scan.lookups.iter().map(|lookup| Lookup::new(&lookup.key, find(stored, lookup.table))).collect()
}

/// The rows of the last table with all of their matches.
struct JoinedTables<'a, 'm> {
    engine: &'a Engine,
    table: &'a Table,
    stage: &'a Stage,
    last: &'a LastStage,
    stored: &'a Stored<'m>,
    memory: &'m QueryMemory,
}

impl Input for JoinedTables<'_, '_> {
    fn read<S: Sink + Send>(&self, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let LastStage { scan, pipelines, sources } = self.last;
        let functions = TextKernels::new(&pipelines.scan.columns);
        let copies = Copies::new(scan, self.stage, sources, &functions, self.stored, self.memory)?;
        let filters = Filters::with_lookups(scan, lookups(scan, self.stored), copies.reads(), self.engine.filtering_for_lookups());
        let start = || Ok(copies::Worker::new(&copies, Batch::new(&filters, &scan.columns), stop, start()?));
        Ok(self.engine.scan(self.table, scan, stop, start)?.into_iter().map(|worker| worker.inner).collect())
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
