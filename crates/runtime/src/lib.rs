//! Runs queries: reads tables, calls generated code on them, and merges the results.

mod kernels;
mod memory;
mod parquet;
mod program;
mod schedule;
mod snappy;
mod storage;

pub use compiler::{Column, ColumnType, Schema};
pub use kernels::Compiled;
pub use memory::{MemoryColumn, MemoryTable};
pub use parquet::ParquetTable;
pub use schedule::Cancel;
pub use storage::{BoxFuture, LocalFile, MappedBytes, Storage};

use program::{Program, Worker};
use schedule::{Budget, BufferPool, Fetched};
use std::{collections::HashMap, io, ops::Range, path::{Path, PathBuf}, sync::{Arc, Mutex}};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Compiler(#[from] compiler::Error),
    #[error("there is no table `{0}`")]
    UnknownTable(String),
    #[error("{name}: {source}")]
    Io { name: String, source: io::Error },
    /// Something about a Parquet file that we can't read.
    #[error("{0}")]
    File(String),
    #[error("the query was cancelled")]
    Cancelled,
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct QueryResult {
    pub names: Vec<String>,
    pub rows: Vec<Vec<Option<i64>>>,
    /// The kernels that had to be generated. If several queries run at once, it can include some of
    /// the others'.
    pub compiled: Compiled,
}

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
}

impl Default for Options {
    fn default() -> Self {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        Options { threads, memory: 1 << 30 }
    }
}

/// How much of the memory for files a query may use at first.
const START_MEMORY: usize = 32 << 20;

/// Runs queries over the tables that were added to it.
pub struct Engine {
    options: Options,
    io: tokio::runtime::Runtime,
    tables: HashMap<String, Arc<Table>>,
    /// Buffers that no query is using, for reading files, and for the columns that a worker reads.
    read_buffers: Arc<BufferPool>,
    column_buffers: Mutex<Vec<Vec<parquet::Buffers>>>,
}

impl Engine {
    pub fn new(options: Options) -> Self {
        let mut io = tokio::runtime::Builder::new_multi_thread();
        // Reading local files that are cached mostly copies memory, so more threads don't help.
        io.enable_all().worker_threads(2).max_blocking_threads(options.threads);
        let io = io.build().expect("the operating system can start threads");
        Engine { options, io, tables: HashMap::new(), read_buffers: Default::default(), column_buffers: Default::default() }
    }

    pub fn add(&mut self, name: impl Into<String>, table: impl Into<Table>) {
        self.tables.insert(name.into(), Arc::new(table.into()));
    }

    /// Opens local Parquet files as a single table.
    pub fn open(&self, paths: &[impl AsRef<Path>]) -> Result<ParquetTable> {
        self.open_storage(parquet::local_files(paths)?)
    }

    pub fn open_storage(&self, files: Vec<Arc<dyn Storage>>) -> Result<ParquetTable> {
        self.io.block_on(ParquetTable::open(files))
    }

    pub fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_with(sql, &Cancel::new())
    }

    /// Runs a query that can be cancelled from another thread.
    pub fn query_with(&self, sql: &str, cancel: &Cancel) -> Result<QueryResult> {
        let before = Compiled::so_far();
        let mut table = None;
        let query = compiler::parse(sql, |name| {
            let table = table.insert(self.table(name)?);
            Ok::<_, Error>(table.schema())
        })?;
        let table = table.expect("the query has a table");
        let program = Program::new(&query.plan);
        let totals = self.run(&program, &table, cancel)?;
        // Unmapping files that were opened for this query takes a while, and nobody has to wait for it.
        self.io.spawn_blocking(move || drop(table));
        let rows = vec![program.finish(&totals)?];
        Ok(QueryResult { names: query.names, rows, compiled: Compiled::so_far().since(before) })
    }

    /// A table that was added, or the Parquet files that a pattern such as `hits_*.parquet` matches.
    fn table(&self, name: &str) -> Result<Arc<Table>> {
        if let Some(table) = self.tables.get(name) {
            return Ok(table.clone());
        }
        let unknown = || Error::UnknownTable(name.into());
        if !name.ends_with(".parquet") {
            return Err(unknown());
        }
        let paths: Vec<PathBuf> = glob::glob(name).map_err(|_| unknown())?.flatten().collect();
        if paths.is_empty() {
            return Err(unknown());
        }
        Ok(Arc::new(self.open(&paths)?.into()))
    }

    /// Runs a program over a whole table, and returns the added up states of all workers.
    fn run(&self, program: &Program, table: &Table, cancel: &Cancel) -> Result<Vec<i128>> {
        let (sender, ready) = crossbeam_channel::unbounded();
        let mut fetching = None;
        match table {
            Table::Memory(table) => {
                table.morsels().for_each(|m| sender.send(Ok(Morsel::Memory(m))).expect("the queue is open"));
                drop(sender);
            }
            Table::Parquet(table) => {
                let budget = Budget::new(START_MEMORY, self.options.memory);
                let (morsels, pool) = (table.morsels(program, self.options.threads), self.read_buffers.clone());
                let fetch = schedule::fetch_all(morsels, Morsel::Parquet, sender, budget, pool, cancel.clone());
                fetching = Some(self.io.spawn(fetch));
            }
        }
        let start = || (Worker::new(program), self.column_buffers.lock().unwrap().pop().unwrap_or_default());
        let workers = schedule::run_workers(self.options.threads, ready, cancel, start, |(worker, buffers), morsel| {
            match (table, morsel) {
                (Table::Memory(table), Morsel::Memory(rows)) => table.run(rows, worker),
                (Table::Parquet(table), Morsel::Parquet(morsel, data)) => table.run(morsel, &data, worker, buffers, cancel)?,
                _ => unreachable!("morsels belong to their table"),
            }
            Ok(())
        });
        if let Some(fetching) = fetching {
            // If it panicked, the queue ended early, and the result would be missing rows.
            self.io.block_on(fetching).unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        }
        let mut totals = vec![0; program.pipeline.slots];
        for (worker, buffers) in workers? {
            totals.iter_mut().zip(worker.totals()).for_each(|(total, part)| *total += part);
            self.column_buffers.lock().unwrap().push(buffers);
        }
        Ok(totals)
    }
}
