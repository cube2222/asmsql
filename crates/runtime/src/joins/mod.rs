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
//! match (`check.rs`). If only the best match is needed, the lookup finds that right away (`best.rs`). Tables can also be read to mark the
//! rows of a stored one that have a match (`marks.rs`). Then the stored one is read again.
//!
//! If a stored table doesn't fit into memory, a part of it can go to disk (`on_disk.rs`). Rows that could have a match there wait until that part is loaded (`deferred.rs`).

mod across;
mod best;
mod building;
mod by_code;
mod by_row;
mod check;
mod copies;
mod deferred;
mod ends;
mod estimates;
mod filter;
mod hash_tables;
mod index;
mod joined;
mod largest;
mod lookup;
mod marks;
mod on_disk;
mod packed;
mod parts;
mod places;
mod pyramid;
mod search;
mod slots;
mod store;
mod table;
mod texts;
mod ways;
#[cfg(test)]
mod tests;

pub use by_code::ByCode;
pub use search::RangeSearch;
pub use filter::KeyFilters;
pub use copies::ManyPairs;
pub use index::Tables;
pub use deferred::{Deferred, Deferring, DefersAgain, Room};
pub use lookup::{KeyKernel, Lookup, LookupBuffers};
pub use ways::GroupsFirst;

use crate::{
    ColumnType, groups, Engine, Error, Input, Part, Result, Rows, Table,
    batch::{Batch, Filtering, Filters, OfTable, Pass, TableKernel, TextKernels},
    copy::Target,
    limit::{MustFit, QueryMemory, Reservation},
    memory::{self, StoredValues},
    record::{Detail, Scanning, Sorted},
    recursion::Feeds,
    rows,
    schedule::{self, Cancel, Stop, in_parallel},
    sink::{BATCH, Sink},
    spill::{self, Spill, parts::Piece},
    text::LeftTexts,
};
use across::JoinedColumns;
use check::Check;
use compiler::{
    AtOnce, Best, Bounds, ByRow, ByRows, Choosing, ColumnSource, Estimates, Finished, JoinRule, JoinStep, Joins, Keeps, KeyCount, Kind, LastStage, EarlyStage, Left, Pipelines, LinkKind,
    MarkingStage, PairFilter, RunningStage, Scan, Stage, StoredEnd, StoredOrder, StoredStage,
};
use copies::{Copies, PairCount};
use ends::Ends;
use estimates::{Asked, Samples};
use marks::{Marking, Marks};
use std::{
    cell::OnceCell,
    collections::BTreeMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};
use deferred::{Waiting, combinations};
use on_disk::{Collecting, Elsewhere, RowsAgain, TableOnDisk};
use slots::Slots;
use store::{Carried, Collected, Kept};
use ways::Lazy;
use table::{Carrying, Layout, StoredColumn, StoredTable};

/// How queries with joins run. Anything but the default is only for tests and experiments.
#[derive(Clone)]
pub struct JoinOptions {
    /// Decides in which order the tables are read.
    pub rule: JoinRule,
    /// How many rows can be stored in the time that it takes to look at some rows of a table. It's only worth it if a wrong choice
    /// could store more than that.
    pub sample_price: usize,
    pub tables: Tables,
    pub by_code: ByCode,
    pub filters: KeyFilters,
    /// Whether to sort rows with the same key if a condition is about a range, even if there are few of them.
    pub always_sorts: bool,
    /// How many rows with the same key a single thread sorts at most. See [`Building::most_for_thread`](building::Building::most_for_thread).
    pub most_for_thread: usize,
    pub range_search: RangeSearch,
    /// How many sorted rows a table needs, so that searching in them may use a pyramid. If it's 0, that also goes for keys with few rows.
    pub enough_for_pyramid: usize,
    /// Whether aggregates over all pairs in a range may do without the pairs. See [`Running`](compiler::Running).
    pub running: bool,
    /// Whether to first try it with [all conditions of single tables](compiler::Joins::filters_early) before the joins, even if they can fail.
    pub filters_early: bool,
    pub at_once: AtOnce,
    pub by_row: ByRows,
    pub groups_first: GroupsFirst,
    /// When a join [stops](compiler::Outcome::ManyPairs) because it makes far too many pairs.
    pub many_pairs: ManyPairs,
    pub added_filters: AddedFilters,
    /// How many percent of the memory limit all stored tables together may take, if they can go to disk.
    pub most_stored: usize,
    /// The most bytes of a stored table that are loaded from disk at once. It's always less if there's too little memory.
    pub largest_round: usize,
    /// For tests, where everything goes to disk that can: only about half of the tables and of the stored results do, depending on this number. Rows on disk can have found others in memory, or the other way around.
    pub on_disk: Option<u64>,
    /// Which bits of the hashes to use.
    pub hash_mask: u64,
}

impl Default for JoinOptions {
    fn default() -> Self {
        JoinOptions {
            rule: Arc::new(|joins, finished, estimates| joins.smallest_first(finished, None, estimates)),
            sample_price: 150_000,
            tables: Tables::Adaptive,
            by_code: ByCode::Adaptive,
            filters: KeyFilters::Adaptive,
            always_sorts: false,
            most_for_thread: 1 << 16,
            range_search: RangeSearch::default(),
            enough_for_pyramid: 1 << 14,
            running: true,
            filters_early: true,
            at_once: AtOnce::default(),
            by_row: ByRows::default(),
            groups_first: GroupsFirst::default(),
            many_pairs: ManyPairs::default(),
            added_filters: AddedFilters::default(),
            most_stored: 50,
            largest_round: usize::MAX,
            on_disk: None,
            hash_mask: u64::MAX,
        }
    }
}

/// Whether filters that the planner has added are [left out](compiler::Outcome::InVain) again.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AddedFilters {
    /// If they cost more than they save.
    #[default]
    Adaptive,
    AlwaysKept,
    NeverKept,
}

/// How many rows were stored, and how often rows were looked up in stored tables, by queries with joins. That's what an order costs,
/// however fast both are.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct JoinedRows {
    pub stored: usize,
    pub looked_up: usize,
    /// How many of these found their match [by code](ByCode).
    pub by_code: usize,
}

static STORED: AtomicUsize = AtomicUsize::new(0);
static LOOKED_UP: AtomicUsize = AtomicUsize::new(0);
static LOOKED_UP_BY_CODE: AtomicUsize = AtomicUsize::new(0);

impl JoinedRows {
    /// Since the process started.
    pub fn so_far() -> Self {
        JoinedRows { stored: STORED.load(Relaxed), looked_up: LOOKED_UP.load(Relaxed), by_code: LOOKED_UP_BY_CODE.load(Relaxed) }
    }

    pub fn since(self, before: Self) -> Self {
        JoinedRows { stored: self.stored - before.stored, looked_up: self.looked_up - before.looked_up, by_code: self.by_code - before.by_code }
    }
}

/// If a table looks up rows in several others on disk, there can't be more combinations of their parts than this. Each has a block for each thread, and all but one of these tables are read
/// again and again.
const MOST_COMBINATIONS: usize = 256;

/// Tables that are stored, by the number of each one in the query.
type Stored<'a> = Vec<(usize, Arc<StoredTable<'a>>)>;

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
    /// `tables` are in the order of the query. Once it's certain how many rows there can be at most, `large` returns the joins to go on with, if these are others: they have the same
    /// tables and conditions, but larger sums.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_joins(&self, tables: &[Arc<Table>], names: &[String], joins: &Joins, large: &dyn Fn(usize) -> Result<Option<Joins>>, to: Option<&dyn Target>, memory: &QueryMemory, cancel: &Cancel) -> Result<Rows> {
        let with_large = OnceCell::new();
        let spill = self.spill(memory, cancel);
        let mut run = Run { engine: self, tables, names, joins, to, memory, cancel, spill: spill.as_ref(), on_disk: vec![], loaded: Mutex::default(), started: Instant::now(), finished: vec![], stored: vec![] };
        let nothing = || self.run(&NoRows, &[(&joins.without_rows, self.options.filtering)], to, memory, cancel);
        if joins.without_rows.kind.output().limit == Some(0) {
            return nothing();
        }
        let samples = Samples::default();
        let JoinOptions { rule, at_once, by_row, running, .. } = &self.options.joins;
        loop {
            // Rows of tables on disk don't have the same numbers all the time.
            let choosing = Choosing { rule, at_once: *at_once, by_row: if run.is_split() { ByRows::Never } else { *by_row } };
            let asked = Asked::new(&run, &samples);
            let step = run.joins.next_step(&run.finished, choosing, &asked);
            asked.say_picked(step.as_ref());
            if let Some(JoinStep::Last(stage) | JoinStep::ByRow(stage, _)) = &step
                && !run.is_filter_worth_it(stage, &asked)
            {
                asked.say_picked(None);
                return Err(Error::InVain);
            }
            if let Some(JoinStep::Last(stage) | JoinStep::ByRow(stage, _)) = &step
                && with_large.get().is_none()
                && let Some(large) = large(run.joins.most_rows(stage, &run.finished))?
            {
                run.joins = with_large.get_or_init(|| large);
                continue;
            }
            match step.ok_or_else(|| compiler::Error::Unsupported("these joins, because no order for them was found".into()))? {
                JoinStep::ByRow(stage, by_row) => {
                    return run.by_row(&stage, &by_row);
                }
                JoinStep::Last(stage) => {
                    let last = run.joins.last_stage(&stage, &run.finished, *running && !run.is_split(), None)?;
                    cancel.start(|| run.describe(&stage, None, None));
                    last.running.iter().for_each(|RunningStage { table, is_between, .. }| cancel.note(|| Detail::RunningTotals { table: names[*table].clone(), is_between: *is_between }));
                    return run.last(&stage, &last, None);
                }
                JoinStep::Mark(stage) => {
                    let table = stage.marks.expect("it marks its rows");
                    let rows = run.mark(&stage, table)?;
                    if run.is_enough(table, rows) {
                        return nothing();
                    }
                }
                // In the usual order, so that it's always the same one that counts if several fail or have no rows.
                JoinStep::Store(stages) => for (stage, stored) in stages.iter().zip(run.stored_at_once(&stages)?) {
                    let stored = stored?;
                    let finished = &stored.finished;
                    let rows = finished.rows;
                    run.add(stored);
                    if run.is_enough(stage.table, rows) {
                        return nothing();
                    }
                },
            }
        }
    }
}

impl Engine {
    /// The same for a query whose last table gets its rows from somewhere else while it runs, and has no groups. All others are stored first. Returns `false`
    /// if that's not possible, because that table would have to be stored as well.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn feed_joins(&self, tables: &[Arc<Table>], names: &[String], joins: &Joins, last: usize, memory: &QueryMemory, cancel: &Cancel, rows: &mut impl Feeds) -> Result<bool> {
        // Each round needs all of the tables again, so they have to stay in memory.
        let mut run = Run { engine: self, tables, names, joins, to: None, memory, cancel, spill: None, on_disk: vec![], loaded: Mutex::default(), started: Instant::now(), finished: vec![], stored: vec![] };
        let samples = Samples::default();
        let rule: JoinRule = Arc::new(move |joins, finished, estimates| joins.smallest_first(finished, Some(last), estimates));
        let choosing = Choosing { rule: &rule, at_once: self.options.joins.at_once, by_row: ByRows::Never };
        loop {
            let asked = Asked::new(&run, &samples);
            let step = joins.next_step(&run.finished, choosing, &asked);
            asked.say_picked(step.as_ref());
            let is_about = |stage: &Stage| stage.table == last || stage.marks == Some(last);
            match step {
                Some(JoinStep::Last(stage)) if stage.table == last && !stage.again => {
                    cancel.start(|| run.describe(&stage, None, None));
                    return run.feed(&stage, rows);
                }
                Some(JoinStep::Mark(stage)) if !is_about(&stage) => {
                    let table = stage.marks.expect("it marks its rows");
                    let left = run.mark(&stage, table)?;
                    if run.is_enough(table, left) {
                        return Ok(true);
                    }
                }
                Some(JoinStep::Store(stages)) if !stages.iter().any(is_about) => {
                    for (stage, stored) in stages.iter().zip(run.stored_at_once(&stages)?) {
                        let stored = stored?;
                        let finished = &stored.finished;
                        let left = finished.rows;
                        run.add(stored);
                        if run.is_enough(stage.table, left) {
                            return Ok(true);
                        }
                    }
                }
                _ => return Ok(false),
            }
        }
    }
}

/// A query with joins while it runs.
struct Run<'a> {
    engine: &'a Engine,
    tables: &'a [Arc<Table>],
    /// For the record.
    names: &'a [String],
    joins: &'a Joins,
    /// If the rows can go to a file right away.
    to: Option<&'a dyn Target>,
    memory: &'a QueryMemory,
    cancel: &'a Cancel,
    /// If tables can go to disk, where, and the parts that are there.
    spill: Option<&'a Spill<'a>>,
    on_disk: Vec<(usize, Mutex<TableOnDisk<'a>>)>,
    /// How many rows and keys were loaded of these so far.
    loaded: Mutex<BTreeMap<usize, (usize, usize)>>,
    started: Instant,
    /// What's known about the tables that are stored, and the tables themselves.
    finished: Vec<Finished>,
    stored: Stored<'a>,
}

/// What's in memory while rows go on that have waited for it.
struct Round<'s, 'a> {
    stored: &'s Stored<'a>,
    /// If one of the tables comes first, the number of its round, or 0 for the part that was in memory from the start.
    of_first: usize,
    step: Step<'a>,
}

enum Step<'a> {
    /// Those that have waited for this combination.
    Rows(usize),
    /// Nothing else looks up rows in this part of the first table. These are the rows of each of its units, as they were on disk.
    End(Vec<Vec<spill::Rows<'a>>>),
}

/// The parts of tables on disk that are in memory now, with their rounds.
struct Loaded<'a> {
    tables: Vec<Option<(usize, Stored<'a>)>>,
    /// The rows of each unit of the first table, as they were on disk.
    rows: Vec<Vec<spill::Rows<'a>>>,
}

/// A table that was just stored.
struct NewTable<'a> {
    finished: Finished,
    table: StoredTable<'a>,
    /// The part of it that's on disk.
    on_disk: Option<TableOnDisk<'a>>,
    /// Tables that aren't needed anymore apart from the rows that the new one has matches with, which are in here.
    carried: Vec<(usize, StoredTable<'a>)>,
    /// The tables on disk that it has waited for. All of their parts were loaded.
    waited_for: Vec<usize>,
}

impl Run<'_> {
    /// Runs the last stage, with or without groups before the lookups.
    fn last(&self, stage: &Stage, last: &LastStage, by_row: Option<&ByRow>) -> Result<Rows> {
        let options = &self.engine.options;
        let rows = self.joins.tables[stage.table].facts.estimated_rows.0;
        let early = match options.joins.groups_first {
            _ if self.is_split() => None,
            GroupsFirst::Never => None,
            GroupsFirst::Adaptive if rows < ways::ENOUGH_ROWS => None,
            _ => self.joins.early_stage(stage, &self.finished, by_row, last),
        };
        let stop = Stop::new(self.cancel);
        let left = LeftTexts::new(self.memory);
        let shared = early.as_ref().map(|early| ways::early(early, options, self.memory, &stop, &left, rows));
        let pipelines = [&last.pipelines].into_iter().chain(early.as_ref().map(|early| &early.last.pipelines));
        let pipelines: Vec<(&Pipelines, Filtering)> = pipelines.map(|pipelines| (pipelines, options.filtering)).collect();
        let input = LastTable { run: self, stage, last, early: early.as_ref().zip(shared.as_ref()) };
        // Groups by rows still need the others of their columns.
        let to = self.to.filter(|_| by_row.is_none());
        self.engine.run(&input, &pipelines, to, self.memory, self.cancel).map_err(|error| self.with_counts(error))
    }

    /// If there are far too many pairs, the planner has to know more about the tables to find something better.
    fn with_counts(&self, error: Error) -> Error {
        match error {
            Error::ManyPairs(pairs) => Error::ManyPairs(compiler::ManyPairs { counted: self.count_keys(), ..pairs }),
            error => error,
        }
    }

    /// What's known about the tables that are stored.
    fn count_keys(&self) -> Vec<KeyCount> {
        /// If less than this part of a table was in memory, that says too little about the rest.
        const LEAST: usize = 20;
        let stored = self.finished.iter().filter(|finished| finished.is_stored && !finished.stage.keys.is_empty());
        let count = |Finished { stage, rows, is_split, .. }: &Finished| {
            let table = find(&self.stored, stage.table);
            let different = if *is_split {
                // Rows with the same key are in the same partition, so there are about as many for each key in the others. If another table carries its rows, only what was loaded is known.
                let (mut seen, mut keys) = self.loaded.lock().unwrap().get(&stage.table).copied().unwrap_or_default();
                if table.elsewhere.is_some() {
                    (seen, keys) = (seen + table.rows, keys + table.index.keys);
                }
                (seen * LEAST > *rows).then(|| keys * *rows / seen)?.min(*rows)
            } else {
                table.index.keys
            };
            Some(KeyCount { table: stage.table, keys: stage.keys.clone(), rows: *rows, different, is_exact: !is_split })
        };
        stored.filter_map(count).collect()
    }

    /// Remembers what was loaded of tables on disk for a round.
    fn add_loaded(&self, stored: &Stored, waits_for: &[(usize, usize)]) {
        let mut all = self.loaded.lock().unwrap();
        for (table, _) in waits_for {
            let (loaded, (rows, keys)) = (find(stored, *table), all.entry(*table).or_default());
            (*rows, *keys) = (*rows + loaded.rows, *keys + loaded.index.keys);
        }
    }

    /// If the pairs of the last stage should be counted.
    fn pairs(&self, stage: &Stage, last: &LastStage) -> Option<Arc<PairCount>> {
        let is_counted = self.joins.counts_pairs && last.running.is_none();
        is_counted.then(|| Arc::new(PairCount::new(self.engine.options.joins.many_pairs, self.rows_to_read(stage, &last.scan), self.started)))
    }

    fn rows_to_read(&self, stage: &Stage, scan: &Scan) -> usize {
        // If it's stored already, it's read from there.
        if stage.again { find(&self.stored, stage.table).rows } else { self.tables[stage.table].needed_rows(scan) }
    }

    /// Runs the last stage over rows that come from somewhere else. See [`Engine::feed_joins`].
    fn feed(&self, stage: &Stage, rows: &mut impl Feeds) -> Result<bool> {
        let options = &self.engine.options;
        let last = self.joins.last_stage(stage, &self.finished, false, None)?;
        if last.rest_of.is_some() || last.most_rows.is_some() {
            return Ok(false);
        }
        if self.is_impossible(&last.scan) {
            return Ok(true);
        }
        let Pipelines { scan, kind: Kind::Rows(select) } = &last.pipelines else { unreachable!("it has no aggregates") };
        let functions = TextKernels::new(&scan.columns, self.memory);
        let copies = Copies::new(&last, &functions, &self.stored, &self.engine.options.joins, self.memory)?;
        let across = JoinedColumns::new(&last.scan.joined, &self.stored, self.memory)?;
        let filters = self.filters(&last.scan, &self.stored, &across, copies.reads(), Pass::Only)?;
        let stop = Stop::new(self.cancel);
        let results = rows::Results::new(&select.output, self.memory, &stop, None);
        let tables = [OfTable::new(scan, TableKernel::new(&select.rows), [&select.rows], options.filtering, self.memory)];
        rows.feed(&last.scan, &select.output, &stop, &|| Ok(copies::Worker::new(&copies, Batch::new(&filters, &last.scan.columns), &stop, rows::Worker::new(&results, &tables))))?;
        Ok(true)
    }

    /// Whether this stage should go on, if its lookups are only a filter that could be left out.
    fn is_filter_worth_it(&self, stage: &Stage, asked: &Asked) -> bool {
        let Some(filter) = self.joins.filter else { return true };
        match self.engine.options.joins.added_filters {
            AddedFilters::AlwaysKept => return true,
            AddedFilters::NeverKept => return false,
            AddedFilters::Adaptive => {}
        }
        // There, a lookup takes far less time than getting the rows. A server may even look for the matches itself, and then it only sends these.
        if asked.is_remote(stage.table) {
            return true;
        }
        let filtered = Left { table: stage.table, checked: [&stage.lookups[..], &stage.filters].concat() };
        let all = asked.most(&Left { checked: vec![], ..filtered }) as f64;
        // The footers can say that other parts of the table don't even have to be read.
        let read = asked.most(&filtered) as f64;
        let is_worth_it = |left: f64| filter.is_worth_it(all, read, left);
        if is_worth_it(read) || !is_worth_it(0.0) {
            return is_worth_it(read);
        }
        if filter.is_too_small(read, asked.price(std::slice::from_ref(&filtered))) {
            return true;
        }
        let left = asked.about(&[filtered])[0];
        // If it's grouped by what's looked up, these rows also say whether there are few groups.
        let keys = self.joins.keys_of(stage.table);
        let groups = if keys.len() == filter.keys { asked.different_keys(stage.table, &keys) } else { None };
        groups.map_or(filter, |groups| filter.with_groups(groups)).is_worth_it(all, read, left)
    }

    /// Whether nothing can have a match.
    fn is_impossible(&self, scan: &Scan) -> bool {
        scan.lookups.iter().any(|lookup| lookup.keeps == Keeps::Matched && {
            let table = find(&self.stored, lookup.table);
            table.index.keys == 0 && table.elsewhere.is_none()
        })
    }

    fn names_of(&self, tables: impl IntoIterator<Item = usize>) -> Vec<String> {
        tables.into_iter().map(|table| self.names[table].clone()).collect()
    }

    /// What a stage does, for the record. `and_then` is what happens with its rows, if it isn't the last one. That can have `groups`, which are for the rows of some tables.
    fn describe(&self, stage: &Stage, and_then: Option<String>, groups: Option<String>) -> Scanning {
        let name = self.tables[stage.table].first_name(&self.names[stage.table]);
        let of_link = |table: usize| {
            let link = &self.joins.links[self.joins.link_between(stage.table, table)?];
            Some(match link.kind {
                LinkKind::Left if link.right == table => "left",
                LinkKind::Left => "right",
                LinkKind::Full => "full",
                LinkKind::Single => "single",
                LinkKind::Semi => "semi",
                LinkKind::Anti => "anti",
                LinkKind::Mark => "mark",
                LinkKind::Best { .. } => "asof",
            })
        };
        let filter = (!stage.again && self.joins.tables[stage.table].is_filtered()).then(|| "filter".to_string());
        let filters = stage.filters.iter().map(|table| format!("filter by {}", self.names[*table]));
        let probes = stage.lookups.iter().map(|table| format!("probe {}{}", self.names[*table], of_link(*table).map_or(String::new(), |kind| format!(" ({kind})"))));
        let is_last = and_then.is_none();
        let then = filter.into_iter().chain(filters).chain(probes).chain(and_then).collect();
        Scanning { table: if stage.again { format!("stored {name}") } else { name.into() }, then, is_last, groups }
    }
}

impl<'a> Run<'a> {
    /// Stores the tables of some stages that don't need each other. If the query ends with one of them, because it fails or has no rows, all
    /// after it stop. The ones before it still go on, because the first one decides what happens.
    #[allow(clippy::type_complexity)]
    fn stored_at_once(&self, stages: &[Stage]) -> Result<Vec<Result<NewTable<'a>>>> {
        let start = |stage: &Stage, cancel: &Cancel| cancel.start(|| self.describe(stage, Some("build".into()), None));
        if let [stage] = stages {
            start(stage, self.cancel);
            return Ok(vec![self.store(stage, stages, self.cancel)]);
        }
        let cancels: Vec<Cancel> = stages.iter().map(|_| self.cancel.beside()).collect();
        stages.iter().zip(&cancels).for_each(|(stage, cancel)| start(stage, cancel));
        // Each has a thread that waits for it, also if there are fewer for the work.
        let results = in_parallel(stages.len(), stages.iter().enumerate(), self.cancel, || Ok(vec![]), |results, (number, stage)| {
            let result = self.store(stage, stages, &cancels[number]);
            if result.as_ref().map_or(true, |new| self.is_enough(stage.table, new.finished.rows)) {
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

    fn add(&mut self, NewTable { finished, table, on_disk, carried, waited_for }: NewTable<'a>) {
        let number = finished.stage.table;
        self.on_disk.retain(|(other, _)| !waited_for.contains(other));
        for (other, table) in carried {
            self.stored.retain(|(number, _)| *number != other);
            // It has a row for each one of the new table now. But the plan still goes by how many matches there were before, because conditions wait for the end if there can be several.
            self.stored.push((other, Arc::new(table)));
        }
        // It may have been stored before.
        self.stored.retain(|(other, _)| *other != number);
        self.on_disk.retain(|(other, _)| *other != number);
        self.stored.push((number, Arc::new(table)));
        self.on_disk.extend(on_disk.map(|table| (number, Mutex::new(table))));
        self.finished.push(finished);
    }

    fn table_mut(&mut self, table: usize) -> &mut StoredTable<'a> {
        let table = &mut self.stored.iter_mut().find(|(number, _)| *number == table).expect("it's stored").1;
        Arc::get_mut(table).expect("nothing else has it")
    }

    /// Whether some rows of any table that's still looked up are on disk, or were.
    fn is_split(&self) -> bool {
        self.stored.iter().any(|(_, table)| table.elsewhere.is_some())
    }

    /// Whether the rows of a stage may go to disk if they don't fit. Then that has to be possible for everything that comes after it. `at_once` are all that are stored at the same time.
    fn can_be_split(&self, stage: &Stage, at_once: &[Stage], plan: &StoredStage, carries: bool) -> bool {
        let Joins { tables, links, keys, .. } = self.joins;
        let is_chosen = self.engine.options.joins.on_disk.is_none_or(|number| number.wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(stage.table as u32) >> 63 == 0);
        let has_key = is_chosen && !stage.keys.is_empty() && !stage.keys.iter().any(|key| keys[*key].is_constant);
        // Sometimes, only the last stage can look it up then, see `Progress::is_only_at_the_end`. That isn't always possible.
        let is_only_at_the_end = links.iter().any(|link| link.kind == LinkKind::Single || link.right == stage.table && link.kind.adds_all() && link.has_rest());
        // What rows carry has the same numbers as they do, which isn't the case anymore if they are read again from the disk.
        let is_possible = has_key && !links.iter().any(|link| link.kind.is_best()) && (!plan.is_read_again || !carries) && !tables.iter().any(|table| table.keeps_order);
        is_possible && plan.orders.is_empty() && plan.best.is_none() && plan.equal == 0 && (!is_only_at_the_end || self.joins.can_be_split(&self.finished, at_once))
    }

    /// The tables on disk that a stage looks up, and in how many rounds each is loaded.
    fn tables_on_disk(&self, stage: &Stage, cancel: &Cancel) -> Result<Vec<(usize, usize)>> {
        let all: Vec<_> = self.on_disk.iter().filter(|(table, _)| stage.lookups.contains(table) || stage.marks == Some(*table)).collect();
        let mut tables: Vec<_> = all.iter().map(|(table, on_disk)| (*table, on_disk.lock().unwrap())).collect();
        let count = tables.len();
        let mut rounds = tables.iter_mut().map(|(_, on_disk)| on_disk.split_large(count, cancel)).collect::<Result<Vec<usize>>>()?;
        // With too many combinations, larger parts are loaded. If these don't fit, nothing else would, either.
        while count > 1 && combinations(rounds.iter().copied()).1 > MOST_COMBINATIONS {
            let most = (0..count).max_by_key(|number| rounds[*number]).expect("there are several");
            rounds[most] = tables[most].1.load_more_at_once();
        }
        tables.iter_mut().for_each(|(_, on_disk)| on_disk.decide());
        Ok(tables.iter().map(|(table, _)| *table).zip(rounds).collect())
    }

    /// How rows go through the filters of a stage for the first time, if they may have to wait for tables on disk.
    fn first_pass(&self, scan: &Scan, waits_for: &[(usize, usize)]) -> Pass<'_> {
        if waits_for.is_empty() {
            return Pass::Only;
        }
        let lookup = |table: usize| scan.lookups.iter().position(|lookup| lookup.table == table).expect("it looks up rows there");
        let lookups = waits_for.iter().map(|(table, rounds)| (lookup(*table), *rounds)).collect();
        Pass::First { lookups, room: Room { spill: self.spill.expect("that's where they are"), options: &self.engine.options, memory: self.memory } }
    }

    /// Loads the tables on disk that a stage has to wait for, one part after the other. If there are several, that happens for each combination that some rows wait for. With `first`, all parts
    /// of that table are loaded, whether rows wait for them or not, and each of them only once. If others look up rows in the tables after that, they are `kept`. `is_alone` says that no other table
    /// is stored at the same time.
    #[allow(clippy::too_many_arguments)]
    fn each_round(&self, (waits_for, first, kept): (&[(usize, usize)], Option<usize>, bool), is_alone: bool, waiting: &mut Waiting, stop: &Stop, cancel: &Cancel, run: &mut dyn FnMut(Round<'_, 'a>, &mut Waiting) -> Result<()>) -> Result<()> {
        let on_disk = |table: usize| &self.on_disk.iter().find(|(number, _)| *number == table).expect("it's on disk").1;
        cancel.note(|| {
            let tables = waits_for.iter().map(|(table, rounds)| (self.names[*table].clone(), *rounds)).collect();
            Detail::Waiting { rows: waiting.count(), tables }
        });
        let matches = &waiting.deferring().matches;
        let round_of = |number: usize, combination: usize| matches[number].round_in(combination);
        let first = first.map(|first| waits_for.iter().position(|(table, _)| *table == first).expect("it's one of them"));
        // The first ones change the least. All parts of the others are loaded again for each part of these, so they should be the smaller ones. But if the key of one comes from a match in another
        // one, that has to be there first.
        let sizes: Vec<usize> = waits_for.iter().map(|(table, _)| on_disk(*table).lock().unwrap().size()).collect();
        let mut order: Vec<usize> = (0..waits_for.len()).collect();
        order.sort_by_key(|number| (matches[*number].level, Some(*number) != first, std::cmp::Reverse(sizes[*number])));
        if first.is_some_and(|first| order[0] != first) {
            return Err(Error::QueryMemory(self.memory.limit()));
        }
        let mut all: Vec<usize> = (1..waiting.combinations()).collect();
        all.sort_by_key(|combination| order.iter().map(|number| round_of(*number, *combination)).collect::<Vec<_>>());
        let mut loaded = Loaded { tables: waits_for.iter().map(|_| None).collect(), rows: vec![] };
        // The buffers of functions count until the end of the query, although those of a round are gone after it. A few of them stay, because they belong to whoever gets the rows. So the most
        // that a round has taken still counts. If other tables are stored at the same time, nobody knows whose buffers these are.
        let mut most_kept = 0;
        let mut run = |round: Round<'_, 'a>, waiting: &mut Waiting| -> Result<()> {
            let before = self.memory.kept();
            run(round, waiting)?;
            if is_alone {
                let kept = self.memory.kept().saturating_sub(before);
                let stays = kept.saturating_sub(most_kept);
                most_kept += stays;
                self.memory.give_back_kept(kept - stays);
            }
            Ok(())
        };
        let mut position = 0;
        for group in all.chunk_by(|a, b| first.is_none_or(|first| round_of(first, *a) == round_of(first, *b))) {
            let of_first = first.map_or(0, |first| round_of(first, group[0]));
            for combination in group {
                if stop.is_stopped() {
                    // Otherwise, whoever has asked for it would go on as if all rounds were done.
                    return if cancel.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) };
                }
                if !waiting.is_empty(*combination) {
                    let rounds = |number: usize| Some(round_of(number, *combination));
                    let stored = self.load((waits_for, first, kept), &rounds, &all[position..], waiting, &mut loaded, cancel)?;
                    run(Round { stored: &stored, of_first, step: Step::Rows(*combination) }, waiting)?;
                }
                position += 1;
            }
            if of_first > 0 {
                // The other tables stay as they are, because the next combinations may need the same parts.
                let rounds = |number: usize| (Some(number) == first).then_some(of_first);
                let stored = self.load((waits_for, first, kept), &rounds, &[], waiting, &mut loaded, cancel)?;
                run(Round { stored: &stored, of_first, step: Step::End(std::mem::take(&mut loaded.rows)) }, waiting)?;
            }
        }
        // The same goes for the last one.
        if cancel.is_cancelled() { Err(Error::Cancelled) } else { Ok(()) }
    }

    /// All tables with some rounds of them, unless it doesn't matter what's there of one. What isn't loaded yet is, and what isn't needed anymore is gone before that. `later` are all
    /// combinations from there on.
    #[allow(clippy::too_many_arguments)]
    fn load(&self, (waits_for, first, kept): (&[(usize, usize)], Option<usize>, bool), rounds: &dyn Fn(usize) -> Option<usize>, later: &[usize], waiting: &Waiting, loaded: &mut Loaded<'a>, cancel: &Cancel) -> Result<Stored<'a>> {
        let matches = &waiting.deferring().matches;
        for (number, loaded) in loaded.tables.iter_mut().enumerate() {
            loaded.take_if(|(before, _)| rounds(number).is_some_and(|round| round != *before));
        }
        for (number, ((table, _), found)) in waits_for.iter().zip(matches).enumerate() {
            let round = rounds(number).unwrap_or(0);
            if round > 0 && loaded.tables[number].is_none() {
                // As long as it's needed, it stays loaded.
                let after = later.iter().filter(|other| waiting.may_have_some(**other)).skip_while(|other| found.round_in(**other) == round);
                // The first one is written again.
                let is_last = !after.into_iter().any(|other| found.round_in(*other) == round) && (!kept || Some(number) == first);
                let on_disk = &self.on_disk.iter().find(|(number, _)| number == table).expect("it's on disk").1;
                let (own, carried, rows) = on_disk.lock().unwrap().load(round - 1, is_last, Some(number) == first, cancel)?;
                loaded.rows.extend(rows);
                loaded.tables[number] = Some((round, [(*table, own)].into_iter().chain(carried).map(|(number, table)| (number, Arc::new(table))).collect()));
            }
        }
        let mut stored: Stored = loaded.tables.iter().flatten().flat_map(|(_, tables)| tables).cloned().collect();
        let others: Stored = self.stored.iter().filter(|(number, _)| stored.iter().all(|(other, _)| other != number)).cloned().collect();
        stored.extend(others);
        Ok(stored)
    }

    /// Reads a table, and stores the rows that are left. `at_once` are all stages that do that right now.
    fn store(&self, stage: &Stage, at_once: &[Stage], cancel: &Cancel) -> Result<NewTable<'a>> {
        let stored = self.stored_rows(stage, at_once, cancel).map_err(|error| self.with_counts(error))?;
        let Finished { rows, most_matches, end, .. } = &stored.finished;
        cancel.recorder().inspect(|recorder| {
            let sorted = end.as_ref().map(|end| if matches!(end.distance, Some(0..)) { Sorted::SeparateRanges } else { Sorted::Ranges });
            recorder.note(Detail::Keys { most_rows: *most_matches, sorted });
            recorder.finish(Some(*rows));
        });
        Ok(stored)
    }

    fn stored_rows(&self, stage: &Stage, at_once: &[Stage], cancel: &Cancel) -> Result<NewTable<'a>> {
        let Run { engine, joins, memory, .. } = *self;
        let plan = joins.stored_stage(stage, &self.finished);
        let waits_for = self.tables_on_disk(stage, cancel)?;
        let is_single = |table: usize| joins.link_between(stage.table, table).is_some_and(|link| joins.links[link].kind == LinkKind::Single && joins.links[link].right == table);
        let ty = |table: usize, number: usize| joins.tables[table].facts.columns[number].ty;
        let to_carry = waits_for.iter().map(|(table, _)| Carrying::new(*table, &self.stored, ty, |table| joins.can_be_missing(table), is_single(*table))).collect();
        let shared = store::Shared::new(&plan, &joins.tables[stage.table], &self.stored, to_carry);
        let columns = self.with_no_match(shared.kept());
        let width = plan.key.width - plan.width_of_orders() - plan.equal;
        // For aggregates over ranges, each row of one table also comes on its own, without any of the others.
        let comes_alone = joins.running.as_ref().is_some_and(|running| running.table != stage.table);
        let texts = &plan.key.texts[..plan.key.texts.partition_point(|at| *at < width)];
        let layout = Layout { width, texts, columns, can_be_missing: joins.can_be_missing(stage.table) || comes_alone, only_keys: plan.only_keys, orders: &plan.orders, best: plan.best, is_sorted: plan.is_sorted, keeps_places: false, most_keys: self.most_keys(stage) };
        let collecting = self.spill.filter(|_| self.can_be_split(stage, at_once, &plan, !shared.carried.is_empty())).map(|spill| {
            let can_be_null = |kept: Kept| match kept {
                Kept::Column(number, _) => joins.tables[stage.table].facts.columns[number].bounds.nullable,
                Kept::Carried(table, Carried::Column(number, _)) => joins.can_be_missing(table) || joins.tables[table].facts.columns[number].bounds.nullable,
                _ => false,
            };
            let can_be_null: Vec<bool> = shared.kept().map(can_be_null).collect();
            Collecting::new(spill, &engine.options, memory, &layout, &can_be_null, joins.tables[stage.table].facts.estimated_rows.0)
        });
        // If there's too little memory for a table that can't go to disk, the error says so.
        let must_fit = self.spill.is_some() && collecting.is_none();
        let before = (memory.must_fit(), memory.used());
        if must_fit {
            memory.set_must_fit(Some(MustFit::Table(self.names[stage.table].split(" #").next().unwrap_or_default().into())));
        }
        let stop = Stop::new(cancel);
        // Each row comes once for each match that it carries. In memory, that's only the number of the key, and the pairs are made at the end.
        let many_pairs = engine.options.joins.many_pairs;
        let counting = (joins.counts_pairs && !shared.carried.is_empty()).then(|| PairCount::stored(many_pairs, self.rows_to_read(stage, &plan.scan), self.started));
        let mut collected: Vec<Collected> = {
            let across = JoinedColumns::new(&plan.scan.joined, &self.stored, memory)?;
            let filters = self.filters(&plan.scan, &self.stored, &across, shared.reads(), self.first_pass(&plan.scan, &waits_for))?;
            let start = || Ok(store::Worker::new(&shared, Batch::new(&filters, &plan.scan.columns), &self.stored, Collected::new(collecting.as_ref(), memory), counting.as_ref(), memory));
            let mut workers = self.scan(stage, &plan.scan, &stop, start)?;
            let waiting = filters.deferring().map(|deferring| deferring.waiting(workers.iter_mut().filter_map(|worker| worker.batch.take_deferred()).collect()));
            let mut collected: Vec<_> = workers.into_iter().map(|worker| worker.done).collect();
            if let Some(mut waiting) = waiting {
                collected.resize_with(engine.options.threads, || Collected::new(collecting.as_ref(), memory));
                let counting = counting.is_some().then(|| PairCount::stored(many_pairs, waiting.count(), self.started));
                self.each_round((&waits_for, None, false), at_once.len() == 1, &mut waiting, &stop, cancel, &mut |Round { stored, step, .. }, waiting| {
                    let Step::Rows(round) = step else { return Ok(()) };
                    counting.iter().for_each(|counting| counting.start_round(waiting.count()));
                    self.add_loaded(stored, &waits_for);
                    let across = JoinedColumns::new(&plan.scan.joined, stored, memory)?;
                    let filters = self.filters(&plan.scan, stored, &across, shared.reads(), Pass::Again(waiting.deferring(), round))?;
                    let again = waiting.start_again(collected.len());
                    let go_on = |(done, again)| store::Worker::new(&shared, Batch::new(&filters, &plan.scan.columns).deferring_to(again), stored, done, counting.as_ref(), memory);
                    let mut workers: Vec<_> = std::mem::take(&mut collected).into_iter().zip(&again).map(go_on).collect();
                    waiting.pass_on(round, 0, &stop, cancel, workers.iter_mut().map(|worker| worker as &mut (dyn Sink + Send)).collect())?;
                    collected = workers.into_iter().map(|worker| worker.done).collect();
                    waiting.add_again(again);
                    Ok(())
                })?;
            }
            collected
        };
        for Collected { rows, writer, .. } in &mut collected {
            writer.iter_mut().for_each(|writer| writer.count(&rows.chunks, &rows.texts));
        }
        let in_partitions = match &collecting {
            Some(collecting) if collecting.is_in_use() || collecting.is_too_large() => {
                let writers = std::mem::take(&mut collected).into_iter().map(|collected| (collected.writer.expect("rows can go to disk"), collected.rows, collected.without_key));
                Some(collecting.partitioned(writers.collect(), cancel)?)
            }
            _ => None,
        };
        let rows = collected.into_iter().flat_map(|collected| [collected.rows, collected.without_key]).collect();
        let (mut table, mut on_disk) = match collecting.zip(in_partitions) {
            Some((collecting, rows)) => collecting.finish(rows, cancel)?,
            None => (StoredTable::new(rows, &layout, &engine.options, memory, cancel)?, None),
        };
        table.is_needed |= joins.needs_presence(stage.table) || !plan.only_keys && table.most_matches() > 1;
        let mut carried = vec![];
        for (_, carrying) in &shared.carried {
            carried.extend(table.split_carried(carrying, memory)?);
            on_disk.iter_mut().for_each(|on_disk| on_disk.carries.push(carrying.clone()));
        }
        on_disk.iter_mut().for_each(|on_disk| on_disk.is_needed = table.is_needed);
        if must_fit && memory.used().saturating_sub(before.1) < memory.limit() / 4 {
            memory.set_must_fit(before.0);
        }
        Ok(NewTable { finished: self.finished_with(stage, &plan, &table), table, on_disk, carried, waited_for: waits_for.into_iter().map(|(table, _)| table).collect() })
    }

    /// How many keys of a stage the other tables with them want to know.
    fn most_keys(&self, stage: &Stage) -> usize {
        let others = stage.keys.iter().flat_map(|key| self.joins.keys[*key].of.keys()).filter(|table| **table != stage.table);
        others.map(|table| self.tables[*table].most_keys()).max().unwrap_or(0)
    }

    /// What's stored in each column, with the value for the row that stands for no match, see [`Kept`].
    fn with_no_match(&self, columns: impl Iterator<Item = Kept>) -> Vec<(Kept, u32)> {
        let without_match = |kept: Kept| match kept {
            Kept::Match(table) | Kept::Carried(_, Carried::Match(table)) => find(&self.stored, table).no_match(),
            Kept::Mark(_) | Kept::Carried(_, Carried::Mark(_) | Carried::HasRow | Carried::HasMatch(_)) => 0,
            // These are null, whatever is there.
            Kept::Column(..) | Kept::Carried(_, Carried::Column(..)) => 0,
        };
        columns.map(|kept| (kept, without_match(kept))).collect()
    }

    /// What's known about a stage whose rows are in this table now.
    fn finished_with(&self, stage: &Stage, plan: &StoredStage, table: &StoredTable) -> Finished {
        // If some rows are on disk, it has to be about all of them.
        let known = table.elsewhere.as_ref().map(|(elsewhere, _)| &elsewhere.known);
        let columns = table.columns.iter().map(|(number, column)| (*number, known.map_or(column.bounds, |known| known.bounds(*number)))).collect();
        let rows = known.map_or(table.rows, |known| known.rows);
        STORED.fetch_add(rows, Relaxed);
        // Strings take two numbers.
        let places = stage.keys.iter().scan(0, |next, key| {
            let at = *next;
            *next += 1 + plan.key.texts.contains(&at) as usize;
            Some((*key, at))
        });
        let key_values = places.filter_map(|(key, at)| Some((key, table.key_values(at)?))).collect();
        Finished {
            stage: stage.clone(),
            is_stored: true,
            is_split: table.elsewhere.is_some(),
            rows,
            marked: 0,
            most_matches: table.most_matches(),
            order: plan.orders.get(table.order_number).filter(|_| table.sorted().is_some()).map(|order| StoredOrder { has_ties: table.has_ties, numbers: table.numbers.clone(), ..order.clone() }),
            end: table.ends.as_ref().map(|Ends { number, distance, .. }| {
                let StoredOrder { by, null, is_smaller, .. } = &plan.orders[*number];
                StoredEnd { by: by.clone(), is_smaller: *is_smaller == Some(true), is_nullable: null.is_some(), distance: *distance, numbers: table.numbers.clone() }
            }),
            order_range: table.order_range,
            lookup_time: table.index.guess(),
            key_values,
            columns,
            matches: table.matches.iter().map(|(table, _)| *table).collect(),
            marks: table.marks.iter().map(|(link, _)| *link).collect(),
        }
    }

    /// Reads a table to mark the rows of a stored one that have a match. Returns how many of the latter are left.
    fn mark(&mut self, stage: &Stage, stored: usize) -> Result<usize> {
        let finds_best = self.joins.link_between(stage.table, stored).is_some_and(|link| self.joins.links[link].finds_best);
        self.cancel.start(|| self.describe(stage, Some(format!("{} {}", if finds_best { "find matches for" } else { "mark" }, self.names[stored])), None));
        let rows = if finds_best { self.find_best(stage, stored) } else { self.find_any(stage, stored) }?;
        self.cancel.recorder().inspect(|recorder| recorder.finish(Some(rows)));
        Ok(rows)
    }

    fn find_any(&mut self, stage: &Stage, stored: usize) -> Result<usize> {
        let (link, marks, rows, reservation, elsewhere) = self.marks(stage, stored)?;
        for (table, elsewhere) in elsewhere {
            self.table_mut(table).elsewhere.as_mut().expect("some of its rows are on disk").0 = elsewhere;
        }
        let nothing = Finished { stage: stage.clone(), is_stored: false, is_split: false, rows: 0, marked: rows, most_matches: 0, order: None, order_range: None, end: None, lookup_time: 0.0, key_values: Default::default(), columns: Default::default(), matches: vec![], marks: vec![] };
        self.finished.push(nothing);
        self.table_mut(stored).add_marks(link, marks, reservation);
        Ok(rows)
    }

    /// Reads a table to find the best match for each row of a stored one, and stores only these. Returns how many rows of the latter are left.
    fn find_best(&mut self, stage: &Stage, stored: usize) -> Result<usize> {
        let Run { engine, joins, memory, cancel, .. } = *self;
        let link = joins.link_between(stage.table, stored).expect("there's a link between them");
        let plan = joins.finding_stage(stage, &self.finished);
        if !self.tables_on_disk(stage, cancel)?.is_empty() {
            return Err(Error::QueryMemory(memory.limit()));
        }
        let left = find(&self.stored, stored);
        let slots = Slots::new(&plan, &joins.tables[stage.table], &self.stored, left.rows, memory);
        let rows = {
            let across = JoinedColumns::new(&plan.scan.joined, &self.stored, memory)?;
            let filters = self.filters(&plan.scan, &self.stored, &across, slots.reads(), Pass::Only)?;
            let workers = self.scan(stage, &plan.scan, &Stop::new(cancel), || Ok(slots::Worker::new(&slots, Batch::new(&filters, &plan.scan.columns))))?;
            slots::best_rows(&slots, workers, engine.options.threads, cancel)?
        };
        let with_own: Vec<i64> = rows.iter().flat_map(|rows| &rows.chunks).flat_map(|chunk| chunk.keys.iter().copied()).collect();
        let layout = Layout { width: 1, texts: &[], columns: self.with_no_match(slots.columns()), can_be_missing: joins.can_be_missing(stage.table), only_keys: false, orders: &[], best: None, is_sorted: false, keeps_places: false, most_keys: self.most_keys(stage) };
        let mut table = StoredTable::new(rows, &layout, &engine.options, memory, cancel)?;
        table.is_needed |= joins.needs_presence(stage.table);

        let reservation = memory.reserve(2 * left.rows * size_of::<u32>())?;
        let of_left = self.finished.iter().rfind(|finished| finished.stage.table == stored && finished.is_stored).expect("it was stored before");
        let null = of_left.order.as_ref().and_then(|order| order.null);
        let matches = slots::matches(left, null, &table, &with_own, plan.best == Some(Best::Last));
        let marks: Vec<u32> = matches.iter().map(|row| (*row != table.no_match()) as u32).collect();
        let rows = if joins.links[link].kind.needs_match() { marks.iter().sum::<u32>() as usize } else { left.rows };
        let finished = Finished { marked: rows, ..self.finished_with(stage, &plan, &table) };
        let left = self.table_mut(stored);
        left.add_marks(link, StoredColumn::of_numbers(&marks, Bounds::new(0, 1)), reservation);
        if table.is_needed {
            // From now on, it's as if these rows had looked up their matches themselves.
            left.matches.push((stage.table, StoredColumn::of_numbers(&matches, Bounds::new(0, table.rows as i64))));
            self.finished.iter_mut().rfind(|finished| finished.stage.table == stored && finished.is_stored).expect("it was stored before").matches.push(stage.table);
        }
        self.add(NewTable { finished, table, on_disk: None, carried: vec![], waited_for: vec![] });
        Ok(rows)
    }

    /// What rows of a scan and those of a stored table with this number need so that they match, apart from having the same key.
    fn check<'c>(&'c self, condition: &'c Option<PairFilter>, scan: &Scan, table: &'c StoredTable<'c>, (now, number): (&Stored, usize)) -> Result<Option<Check<'c>>> {
        condition.as_ref().map(|condition| Check::new(condition, table, scan, &[number], now, &self.engine.options.joins, self.memory)?.with_own_ends(self.memory)).transpose()
    }

    /// Returns the link that this is about, whether each row has a match, how many rows are left, and the memory for the marks. For tables on disk, also what those who look up rows after that
    /// have to know. The rows of this one that are there have their marks as well then.
    #[allow(clippy::type_complexity)]
    fn marks(&self, stage: &Stage, stored: usize) -> Result<(usize, StoredColumn, usize, Reservation<'a>, Vec<(usize, Arc<Elsewhere>)>)> {
        let Run { joins, memory, cancel, .. } = *self;
        let MarkingStage { scan, link, condition } = &joins.marking_stage(stage, &self.finished);
        let table = find(&self.stored, stored);
        let check_now = self.check(condition, scan, table, (&self.stored, stored))?;
        let marks = Marks::new(table, check_now.as_ref(), memory)?;
        let matches = scan.columns.len() + scan.lookups.len() - 1;
        let threads = self.engine.options.threads;
        // Of rows that something else rules out, nothing is needed anymore.
        let kind = joins.links[*link].kind;
        let only = match kind {
            kind if kind.needs_match() => Some(true),
            LinkKind::Anti => Some(false),
            _ => None,
        };
        let left = |rows: usize, marked: usize| only.map_or(rows, |only| if only { marked } else { rows - marked });
        // How many rows are left on disk.
        let mut left_on_disk = 0;
        let waits_for = self.tables_on_disk(stage, cancel)?;
        let on_disk = |table: usize| self.on_disk.iter().find(|(number, _)| *number == table).map(|(_, on_disk)| on_disk);
        {
            let stop = Stop::new(cancel);
            let marking = Marking { table, matches, check: check_now, marks: &marks };
            let across = JoinedColumns::new(&scan.joined, &self.stored, memory)?;
            let filters = self.filters(scan, &self.stored, &across, marking.reads(), self.first_pass(scan, &waits_for))?;
            let mut workers = self.scan(stage, scan, &stop, || Ok(marks::Worker::new(&marking, Batch::new(&filters, &scan.columns))))?;
            if let Some(deferring) = filters.deferring() {
                let mut waiting = deferring.waiting(workers.iter_mut().filter_map(|worker| worker.batch.take_deferred()).collect());
                let own = on_disk(stored);
                let mut of_round: (usize, Option<Marks>) = (0, None);
                self.each_round((&waits_for, own.map(|_| stored), true), true, &mut waiting, &stop, cancel, &mut |Round { stored: now, of_first, step }, waiting| {
                    let table = find(now, stored);
                    let check = self.check(condition, scan, table, (now, stored))?;
                    if of_first != of_round.0 {
                        of_round = (of_first, Some(Marks::new(table, check.as_ref(), memory)?));
                    }
                    let marks = of_round.1.as_ref().unwrap_or(&marks);
                    match step {
                        Step::Rows(combination) => {
                            let marking = Marking { table, matches, check, marks };
                            let across = JoinedColumns::new(&scan.joined, now, memory)?;
                            let filters = self.filters(scan, now, &across, marking.reads(), Pass::Again(waiting.deferring(), combination))?;
                            let again = waiting.start_again(threads);
                            let mut workers: Vec<_> = again.iter().map(|again| marks::Worker::new(&marking, Batch::new(&filters, &scan.columns).deferring_to(again))).collect();
                            waiting.pass_on(combination, 0, &stop, cancel, workers.iter_mut().map(|worker| worker as &mut (dyn Sink + Send)).collect())?;
                            drop(workers);
                            waiting.add_again(again);
                        }
                        Step::End(rows) => {
                            let (column, marked) = marks.column(table, threads, cancel)?;
                            left_on_disk += left(table.rows, marked);
                            own.expect("it comes first").lock().unwrap().mark(table, rows, &column, only, cancel)?;
                        }
                    }
                    Ok(())
                })?;
            }
        }
        let (column, marked) = marks.column(table, threads, cancel)?;
        let elsewhere = waits_for.iter().map(|(table, _)| {
            let mut on_disk = on_disk(*table).expect("rows have waited for it").lock().unwrap();
            (*table, if *table == stored { on_disk.end_marking(*link) } else { on_disk.start_again() })
        });
        Ok((*link, column, left_on_disk + left(table.rows, marked), marks.reservation, elsewhere.collect()))
    }

    /// The filters of a stage, including its lookups. These always run on their own, before anything else needs the rows.
    fn filters<'s>(&'s self, scan: &'s Scan, stored: &'s Stored, across: &'s JoinedColumns, needed_after: Vec<usize>, pass: Pass<'s>) -> Result<Filters<'s>> {
        let lookup = |lookup: &'s compiler::Lookup| {
            let check = lookup.condition.as_ref().map(|condition| Check::new(condition, find(stored, lookup.table), scan, &[lookup.table], stored, &self.engine.options.joins, self.memory)).transpose()?;
            Ok(Lookup::new(lookup, find(stored, lookup.table), check, &self.engine.options.joins, self.memory))
        };
        let lookups = scan.lookups.iter().map(lookup).collect::<Result<_>>()?;
        let filtering = if self.engine.options.filtering == Filtering::AnyOrder { Filtering::AnyOrder } else { Filtering::First };
        Ok(Filters::in_pass(scan, lookups, &across.columns, needed_after, filtering, pass, self.memory))
    }

    /// Reads the table of a stage, from where it's stored if it's read again.
    fn scan<S: Sink + Send>(&self, stage: &Stage, scan: &Scan, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        if self.is_impossible(scan) {
            return Ok(vec![start()?]);
        }
        if !stage.again {
            return self.engine.scan(&self.tables[stage.table], scan, Part::All, stop, self.memory, start);
        }
        let table = find(&self.stored, stage.table);
        let mut columns = vec![StoredValues::NONE; self.joins.tables[stage.table].facts.columns.len()];
        for (number, column) in &table.columns {
            columns[*number] = StoredValues { values: column.all(), width: self.joins.tables[stage.table].facts.columns[*number].ty.stored().width() };
        }
        let others = table.matches.iter().chain(&table.marks);
        columns.extend(others.map(|(_, column)| StoredValues { values: column.all(), width: ColumnType::Int32.width() }));
        // Those on disk come after the ones in memory.
        let on_disk = self.on_disk.iter().find(|(number, _)| *number == stage.table);
        let mut again = on_disk.map(|(_, on_disk)| on_disk.lock().unwrap().rows_again());
        let pieces = again.as_mut().map(RowsAgain::take_pieces).unwrap_or_default();
        let (sender, ready) = crossbeam_channel::unbounded();
        let count = memory::morsels(table.rows).count();
        let tasks = memory::morsels(table.rows).map(Task::Morsel).chain(pieces.into_iter().enumerate().map(|(number, piece)| Task::Piece(count + number, piece)));
        tasks.for_each(|task| sender.send(Ok(task)).expect("the queue is open"));
        let threads = self.engine.options.threads.min(sender.len().max(1));
        drop(sender);
        let kernels = &TextKernels::new(&scan.columns, self.memory);
        let of_table = self.joins.tables[stage.table].facts.columns.len();
        let number_of = |kept: Kept| match kept {
            Kept::Column(number, _) => Some(number),
            Kept::Match(other) => table.matches.iter().position(|(number, _)| *number == other).map(|at| of_table + at),
            Kept::Mark(link) => table.marks.iter().position(|(number, _)| *number == link).map(|at| of_table + table.matches.len() + at),
            Kept::Carried(..) => None,
        };
        let again = again.as_ref();
        schedule::run_workers(threads, ready, stop, start, |sink, task| match task {
            Task::Morsel(morsel) => memory::run(&columns, morsel, kernels, sink, stop),
            Task::Piece(number, piece) => again.expect("that's where they are from").pass_on(piece, number, columns.len(), number_of, kernels, sink, stop),
        })
    }
}

/// Some rows of a table that's read again.
enum Task<'a> {
    Morsel(std::ops::Range<usize>),
    /// They are on disk. With the number of the morsel that they are.
    Piece(usize, Piece<'a>),
}

/// The rows of the last table with all of their matches.
struct LastTable<'a, 'r> {
    run: &'a Run<'r>,
    stage: &'a Stage,
    last: &'a LastStage,
    /// If its rows can also be grouped before they are looked up.
    early: Option<(&'a EarlyStage, &'a ways::Early<'a>)>,
}

impl LastTable<'_, '_> {
    /// Chooses between both ways for every few batches.
    fn read_both_ways<S: Sink + Send>(&self, early: &EarlyStage, shared: &ways::Early, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let run = self.run;
        if run.is_impossible(&self.last.scan) {
            return Ok(vec![start()?]);
        }
        let functions = TextKernels::new(&self.last.pipelines.scan.columns, run.memory);
        let copies = Copies::new(self.last, &functions, &run.stored, &run.engine.options.joins, run.memory)?.counting(run.pairs(self.stage, self.last));
        let across = JoinedColumns::new(&self.last.scan.joined, &run.stored, run.memory)?;
        let filters = run.filters(&self.last.scan, &run.stored, &across, copies.reads(), Pass::Only)?;
        let ways = [&early.ways.aggregate, &early.ways.partition_rows];
        let early_across = JoinedColumns::new(&early.scan.joined, &run.stored, run.memory)?;
        let early_filters = match &early.scan.lookups[..] {
            [] => Filters::new(&early.scan, ways, run.engine.options.filtering, run.memory),
            _ => run.filters(&early.scan, &run.stored, &early_across, ways.iter().flat_map(|way| way.left.reads()).collect(), Pass::Only)?,
        };
        // What the groups go through after that.
        let after_functions = TextKernels::new(&early.last.pipelines.scan.columns, run.memory);
        let (after_copies, after_across, after_filters) = (Lazy::default(), Lazy::default(), Lazy::default());
        let new_after = || {
            let copies: &Copies = after_copies.get(|| Copies::new(&early.last, &after_functions, &run.stored, &run.engine.options.joins, run.memory))?;
            let across: &JoinedColumns = after_across.get(|| JoinedColumns::new(&early.last.scan.joined, &run.stored, run.memory))?;
            let filters: &Filters = after_filters.get(|| run.filters(&early.last.scan, &run.stored, across, copies.reads(), Pass::Only))?;
            Ok(copies::Worker::new(copies, Batch::new(filters, &early.last.scan.columns), stop, None))
        };
        let new_worker = || {
            let usual = copies::Worker::new(&copies, Batch::new(&filters, &self.last.scan.columns), stop, Some(start()?));
            ways::Worker::new(shared, &early_filters, usual, &new_after)
        };
        let mut workers = run.engine.scan(&run.tables[self.stage.table], &early.scan, Part::All, stop, run.memory, new_worker)?;
        workers.iter_mut().try_for_each(|worker| worker.finish())?;
        shared.choice.note(run.cancel);
        if !workers.iter().any(|worker| worker.has_groups()) {
            return Ok(workers.into_iter().map(ways::Worker::into_rest).collect());
        }
        let workers = workers.into_iter().map(ways::Worker::into_groups).collect::<Result<Vec<_>>>()?;
        let another = || {
            let mut after = new_after()?;
            after.inner = Some(start()?);
            after.inner.start_table(1);
            Ok(after)
        };
        let done = groups::before::finish(&shared.groups, workers, stop, another, |after, columns, rows| unsafe { after.batch(columns, rows) })?;
        Ok(done.into_iter().map(|after| after.inner.expect("nothing else has it anymore")).collect())
    }
}

/// Adds rows of a stored table without a match, with a thread for each worker. Returns the number of the next morsel.
fn add_rest<S: Sink + Send>(workers: &mut [copies::Worker<S>], rows: Vec<u32>, are_alone: bool, morsel: usize, stop: &Stop, run: &Run) -> Result<usize> {
    let parts = marks::parts(rows.len());
    let (count, threads) = (parts.len(), workers.len().min(parts.len()).max(1));
    // They go on with what the threads have so far.
    let workers = Mutex::new(workers.iter_mut().collect::<Vec<_>>());
    in_parallel(threads, parts.enumerate(), run.cancel, || Ok(workers.lock().unwrap().pop().expect("there's one for each thread")), |worker, (number, part)| {
        if stop.is_stopped() {
            return Ok(());
        }
        worker.add_rest(morsel + number, rows[part].chunks(BATCH).map(|rows| rows.to_vec()), are_alone)
    })?;
    Ok(morsel + count)
}

impl Input for LastTable<'_, '_> {
    fn read<S: Sink + Send>(&self, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        if let Some((early, shared)) = self.early {
            return self.read_both_ways(early, shared, stop, start);
        }
        let (run, LastStage { scan, pipelines, rest_of, running, .. }) = (self.run, self.last);
        let functions = TextKernels::new(&pipelines.scan.columns, run.memory);
        let copies = Copies::new(self.last, &functions, &run.stored, &run.engine.options.joins, run.memory)?.counting(run.pairs(self.stage, self.last));
        let marks = rest_of.map(|_| copies.new_marks(run.memory)).transpose()?;
        let copies = copies.marking(marks.clone());
        let across = JoinedColumns::new(&scan.joined, &run.stored, run.memory)?;
        let waits_for = run.tables_on_disk(self.stage, run.cancel)?;
        let filters = run.filters(scan, &run.stored, &across, copies.reads(), run.first_pass(scan, &waits_for))?;
        let start_rest = start;
        let start = || Ok(copies::Worker::new(&copies, Batch::new(&filters, &scan.columns), stop, start_rest()?));
        let mut workers = run.scan(self.stage, scan, stop, &start)?;
        let (first, mut next_morsel) = (&copies, copies.next_morsel());
        if let Some(deferring) = filters.deferring() {
            let mut waiting = deferring.waiting(workers.iter_mut().filter_map(|worker| worker.batch.take_deferred()).collect());
            let (mut all, mut morsel) = (workers.into_iter().map(|worker| worker.inner).collect::<Vec<_>>(), next_morsel);
            while all.len() < run.engine.options.threads {
                all.push(start_rest()?);
            }
            // If its rows come last, each part has to be complete once.
            let rest_on_disk = rest_of.filter(|table| waits_for.iter().any(|(other, _)| other == table));
            let mut of_round = (0, marks);
            // These rows were read already, but had no pairs so far.
            let pairs = run.joins.counts_pairs.then(|| Arc::new(PairCount::new(run.engine.options.joins.many_pairs, waiting.count(), run.started)));
            run.each_round((&waits_for, rest_on_disk, false), true, &mut waiting, stop, run.cancel, &mut |Round { stored, of_first, step }, waiting| {
                pairs.iter().for_each(|pairs| pairs.start_round(waiting.count()));
                run.add_loaded(stored, &waits_for);
                let copies = Copies::new(self.last, &functions, stored, &run.engine.options.joins, run.memory)?.counting(pairs.clone());
                if of_first != of_round.0 {
                    of_round = (of_first, Some(copies.new_marks(run.memory)?));
                }
                let copies = copies.go_on(first).marking(of_round.1.clone());
                let across = JoinedColumns::new(&scan.joined, stored, run.memory)?;
                let filters = run.filters(scan, stored, &across, copies.reads(), Pass::Again(waiting.deferring(), if let Step::Rows(combination) = step { combination } else { 0 }))?;
                let again = waiting.start_again(all.len());
                let go_on = |(rest, again)| copies::Worker::new(&copies, Batch::new(&filters, &scan.columns).deferring_to(again), stop, rest);
                let mut workers: Vec<_> = std::mem::take(&mut all).into_iter().zip(&again).map(go_on).collect();
                match step {
                    Step::Rows(combination) => morsel = waiting.pass_on(combination, morsel, stop, run.cancel, workers.iter_mut().map(|worker| worker as &mut (dyn Sink + Send)).collect())?,
                    Step::End(_) => {
                        let (table, marks) = (rest_on_disk.expect("it comes first"), copies.marks.as_ref().expect("that says which rows have none"));
                        let rows = marks.missing(find(stored, table), run.engine.options.threads, run.cancel)?;
                        morsel = add_rest(&mut workers, rows, false, morsel, stop, run)?;
                    }
                }
                all = workers.into_iter().map(|worker| worker.inner).collect();
                waiting.add_again(again);
                Ok(())
            })?;
            let go_on = |inner| copies::Worker::new(&copies, Batch::new(&filters, &scan.columns), stop, inner);
            (workers, next_morsel) = (all.into_iter().map(go_on).collect(), morsel);
        }
        // The rows that come after all others, and whether there's nothing to look up for them.
        let rest = match (rest_of, &copies.marks, running) {
            (Some(table), Some(marks), _) => Some((marks.missing(find(&run.stored, *table), run.engine.options.threads, run.cancel)?, false)),
            (.., Some(running)) => Some(((0..find(&run.stored, running.table).rows as u32).collect(), true)),
            _ => None,
        };
        if let Some((rows, are_alone)) = rest.filter(|_| !stop.is_stopped()) {
            while workers.len() < run.engine.options.threads {
                workers.push(start()?);
            }
            add_rest(&mut workers, rows, are_alone, next_morsel, stop, run)?;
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
