//! Runs queries: reads tables, calls generated code on them, and merges the results.

mod batch;
mod bound;
mod first;
mod groups;
mod kernels;
mod limit;
mod memory;
mod order;
mod parquet;
mod process;
mod result;
mod rows;
mod s3;
mod schedule;
mod sink;
mod snappy;
mod sort;
mod storage;
mod text;
mod totals;

pub use batch::Filtering;
pub use compiler::{Column, ColumnType, Schema, Type};
pub use groups::{GroupOptions, Strategy};
pub use kernels::Compiled;
pub use memory::{MemoryColumn, MemoryTable};
pub use parquet::ParquetTable;
pub use process::{allow_many_files, use_large_regions};
pub use result::{QueryResult, Rows, Value};
pub use s3::S3Options;
pub use schedule::Cancel;
pub use sort::SortOptions;
pub use storage::{BoxFuture, Bytes, End, LocalFile, Storage};

use batch::{Batch, Filters, TableKernel, TextKernels};
use compiler::{Kind, Pipelines};
use limit::QueryMemory;
use s3::S3;
use schedule::{Budget, BufferPool, Fetched, Stop};
use sink::Sink;
use std::{collections::HashMap, io, ops::Range, path::{Path, PathBuf}, sync::{Arc, Mutex}};
use tokio::sync::mpsc::unbounded_channel;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Compiler(#[from] compiler::Error),
    #[error("there is no table `{0}`")]
    UnknownTable(String),
    #[error("there are no files")]
    NoFiles,
    #[error("{name}: {source}")]
    Io { name: String, source: io::Error },
    /// Something about a Parquet file that we can't read.
    #[error("{0}")]
    File(String),
    #[error("the query needs more than the limit of {} MB of memory", .0 >> 20)]
    QueryMemory(usize),
    #[error("the query was cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

pub enum Table {
    Memory(MemoryTable),
    Parquet(ParquetTable),
}

impl From<MemoryTable> for Table {
    fn from(table: MemoryTable) -> Self {
        Table::Memory(table)
    }
}

impl From<ParquetTable> for Table {
    fn from(table: ParquetTable) -> Self {
        Table::Parquet(table)
    }
}

impl Table {
    pub fn schema(&self) -> Schema {
        match self {
            Table::Memory(table) => table.schema(),
            Table::Parquet(table) => table.schema(),
        }
    }
}

/// A piece of a table that a worker processes at once.
enum Morsel {
    Memory(Range<usize>),
    Parquet(parquet::Morsel, Fetched),
}

pub struct Options {
    pub threads: usize,
    /// The most memory that data from files may take, before decompressing it. A single morsel can
    /// still take more.
    pub memory: usize,
    /// The most memory that a query may take for its groups, for rows that are sorted, and for its result. If
    /// it needs more, it fails.
    pub query_memory: usize,
    pub filtering: Filtering,
    pub groups: GroupOptions,
    pub sort: SortOptions,
    pub s3: S3Options,
}

impl Default for Options {
    fn default() -> Self {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let installed = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) as usize * libc::sysconf(libc::_SC_PAGESIZE) as usize };
        Options {
            threads,
            memory: 1 << 30,
            query_memory: installed / 2,
            filtering: Filtering::Adaptive,
            groups: GroupOptions::default(),
            sort: SortOptions::default(),
            s3: S3Options::default(),
        }
    }
}

/// How much of the memory for files a query may use at first, if they are local. Reading further ahead makes
/// queries slightly slower.
const START_MEMORY: usize = 32 << 20;

/// Runs queries over the tables that were added to it.
pub struct Engine {
    options: Options,
    io: tokio::runtime::Runtime,
    s3: S3,
    tables: HashMap<String, Arc<Table>>,
    /// Buffers that no query is using, for reading files, and for the columns that a worker reads.
    read_buffers: Arc<BufferPool>,
    column_buffers: Mutex<Vec<Vec<parquet::Buffers>>>,
}

impl Engine {
    pub fn new(options: Options) -> Self {
        let mut io = tokio::runtime::Builder::new_multi_thread();
        // Reading local files that are cached mostly copies memory, so more threads don't help.
        // For files on S3, a thread handles about 1.5 GB/s.
        io.enable_all().worker_threads((options.threads / 4).max(2)).max_blocking_threads(options.threads);
        let io = io.build().expect("the operating system can start threads");
        let s3 = S3::new(options.s3.clone());
        Engine { options, io, s3, tables: HashMap::new(), read_buffers: Default::default(), column_buffers: Default::default() }
    }

    pub fn add(&mut self, name: impl Into<String>, table: impl Into<Table>) {
        self.tables.insert(name.into(), Arc::new(table.into()));
    }

    /// Opens local Parquet files as a single table, with their rows in this order.
    pub fn open(&self, paths: &[impl AsRef<Path>]) -> Result<ParquetTable> {
        self.open_storage(parquet::local_files(paths)?)
    }

    pub fn open_storage(&self, files: Vec<Arc<dyn Storage>>) -> Result<ParquetTable> {
        let (sender, found) = unbounded_channel();
        files.into_iter().for_each(|file| sender.send(file).expect("the channel is open"));
        drop(sender);
        self.io.block_on(ParquetTable::open(found, false, self.memory_for_files()))
    }

    /// Opens all Parquet files that match a URL such as `s3://bucket/path/*.parquet` as a single table.
    pub fn open_s3(&self, url: &str, cancel: &Cancel) -> Result<ParquetTable> {
        let (sender, found) = unbounded_channel();
        let open = async { tokio::try_join!(self.s3.find(url, sender), ParquetTable::open(found, true, self.memory_for_files())) };
        self.io.block_on(async {
            tokio::select! {
                opened = open => opened.map(|((), table)| table),
                () = cancel.cancelled() => Err(Error::Cancelled),
            }
        })
    }

    /// How much memory files may take that are read as a whole when they are opened.
    fn memory_for_files(&self) -> usize {
        self.options.memory / 8 * 7
    }

    pub fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_with(sql, &Cancel::new())
    }

    /// Runs a query that can be cancelled from another thread.
    pub fn query_with(&self, sql: &str, cancel: &Cancel) -> Result<QueryResult> {
        let before = Compiled::so_far();
        let mut table = None;
        let query = compiler::parse(sql, |name| {
            let table = table.insert(self.table(name, cancel)?);
            Ok::<_, Error>(table.schema())
        })?;
        let table = table.expect("the query has a table");
        let pipelines = Pipelines::new(&query.plan, self.options.groups.hash_mask)?;
        let rows = self.run(&table, &pipelines, cancel)?.with_constants(query.plan.constant_texts());
        // Unmapping files that were opened for this query takes a while, and nobody has to wait for it.
        self.io.spawn_blocking(move || drop(table));
        Ok(QueryResult { names: query.names, rows, compiled: Compiled::so_far().since(before) })
    }

    fn run(&self, table: &Table, pipelines: &Pipelines, cancel: &Cancel) -> Result<Rows> {
        if pipelines.kind.output().limit == Some(0) {
            return Ok(Rows::default());
        }
        let memory = QueryMemory::new(self.options.query_memory);
        let stop = Stop::new(cancel);
        let filtering = self.options.filtering;
        match &pipelines.kind {
            Kind::Rows(select) => {
                let (kernel, filters) = (TableKernel::new(&select.rows), Filters::new(pipelines, [&select.rows], filtering));
                let shared = rows::Results::new(&select.output, &memory, &stop);
                let workers = self.scan(table, pipelines, &stop, || Ok(rows::Worker::new(&shared, &kernel, Batch::new(&filters, &pipelines.columns))))?;
                rows::finish(&shared, workers, &self.options, cancel)
            }
            Kind::Totals(totals) => {
                let kernels = totals::Kernels::new(totals);
                let filters = Filters::new(pipelines, totals.aggregates.iter().chain(&totals.texts), filtering);
                let workers = self.scan(table, pipelines, &stop, || Ok(totals::Worker::new(totals, &kernels, &memory, Batch::new(&filters, &pipelines.columns))))?;
                totals::finish(totals, workers)
            }
            Kind::Groups(grouping) => {
                let filters = Filters::new(pipelines, [&grouping.aggregate, &grouping.partition_rows], filtering);
                let shared = groups::Groups::new(grouping, &self.options, &memory);
                let workers = self.scan(table, pipelines, &stop, || groups::Worker::new(&shared, Batch::new(&filters, &pipelines.columns)))?;
                groups::finish(&shared, workers, cancel)
            }
        }
    }

    /// A table that was added, or the Parquet files that a pattern such as `hits_*.parquet` matches.
    fn table(&self, name: &str, cancel: &Cancel) -> Result<Arc<Table>> {
        if let Some(table) = self.tables.get(name) {
            return Ok(table.clone());
        }
        let unknown = || Error::UnknownTable(name.into());
        if !name.ends_with(".parquet") {
            return Err(unknown());
        }
        if name.starts_with("s3://") {
            let table = self.open_s3(name, cancel).map_err(|error| if matches!(error, Error::NoFiles) { unknown() } else { error });
            return Ok(Arc::new(table?.into()));
        }
        let paths: Vec<PathBuf> = glob::glob(name).map_err(|_| unknown())?.flatten().collect();
        if paths.is_empty() {
            return Err(unknown());
        }
        Ok(Arc::new(self.open(&paths)?.into()))
    }

    /// Reads a whole table with several threads, and returns the sinks that they filled.
    fn scan<S: Sink + Send>(
        &self,
        table: &Table,
        pipelines: &Pipelines,
        stop: &Stop,
        start: impl Fn() -> Result<S> + Sync,
    ) -> Result<Vec<S>> {
        let Pipelines { columns, enough, .. } = pipelines;
        let (sender, ready) = crossbeam_channel::unbounded();
        let mut fetching = None;
        match table {
            Table::Memory(table) => {
                table.morsels(*enough).for_each(|m| sender.send(Ok(Morsel::Memory(m))).expect("the queue is open"));
                drop(sender);
            }
            Table::Parquet(table) => {
                let (mut morsels, pool) = (table.morsels(pipelines), self.read_buffers.clone());
                let best = pipelines.best_first().map(|(key, needed)| table.best_first(&mut morsels, key, needed));
                if let Some(bound) = best.clone().filter(|_| !pipelines.is_filtered) {
                    stop.tighten(bound);
                }
                let first = |count: usize| morsels.iter().take(count).map(|(_, fetch)| fetch.bytes()).sum::<usize>();
                // The network should be busy right away.
                let most = if table.is_remote() { self.options.memory } else { START_MEMORY.max(first(2 * self.options.threads)) };
                let start = match &best {
                    // At least the ones that can be this good are read in any case.
                    Some(bound) => first(morsels.partition_point(|(_, fetch)| bound.admits(&fetch.least)).max(self.options.threads)).min(most),
                    // The first morsel of each thread can be enough.
                    None if pipelines.can_end_early() => first(self.options.threads).min(START_MEMORY),
                    None => most,
                };
                let budget = Budget::new(start, self.options.memory - table.in_memory());
                let fetch = schedule::fetch_all(morsels, Morsel::Parquet, sender, budget, pool, stop.clone());
                fetching = Some(self.io.spawn(fetch));
            }
        }
        let columns = &TextKernels::new(columns);
        let start = || Ok((start()?, self.column_buffers.lock().unwrap().pop().unwrap_or_default()));
        let workers = schedule::run_workers(self.options.threads, ready, stop, start, |(sink, buffers), morsel| match (table, morsel) {
            (Table::Memory(table), Morsel::Memory(rows)) => table.run(rows, columns, sink, stop),
            (Table::Parquet(table), Morsel::Parquet(morsel, data)) => table.run(morsel, &data, columns, buffers, sink, stop),
            _ => unreachable!("morsels belong to their table"),
        });
        if let Some(fetching) = fetching {
            // If it panicked, the queue ended early, and the result would be missing rows.
            self.io.block_on(fetching).unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        }
        let (sinks, mut buffers): (Vec<S>, Vec<_>) = workers?.into_iter().unzip();
        self.column_buffers.lock().unwrap().append(&mut buffers);
        Ok(sinks)
    }
}
