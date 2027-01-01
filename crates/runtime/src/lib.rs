//! Runs queries: reads tables, calls generated code on them, and merges the results.

// Tests in here share some code with those outside.
#[cfg(test)]
extern crate self as runtime;

mod attach;
mod batch;
mod best;
mod bound;
mod broken;
mod choice;
mod chosen;
mod converted;
mod copy;
mod each_value;
mod describe;
mod extremes;
mod file_columns;
mod file_table;
mod find;
mod first;
mod formats;
mod from_file;
mod group_table;
mod groups;
mod growing;
mod helping;
mod joins;
mod kernels;
mod limit;
mod made;
mod memory;
mod opening;
mod order;
mod outputs;
mod pipes;
mod patterns;
mod pieces;
mod process;
mod program;
mod progression;
mod quantiles;
mod record;
mod recursion;
mod reader;
mod reduce;
mod repeats;
mod result;
mod rows;
mod s3;
mod schedule;
mod seen;
mod sink;
mod skipping;
mod sort;
mod spill;
mod storage;
mod text;
mod totals;
mod union;
mod unnest;
mod wanted;
mod web;

pub use batch::Filtering;
pub use compiler::{AtOnce, Bounds, ByRows, Column, ColumnType, ComparingPairs, Estimate, Estimates, Facts, GroupingTables, Linking, Optimization, OptimizerOptions, SubqueryFilters, Finished, Init, JoinRule, Joins, Left, Link, LinkKind, Progress, Schema, Stage, Type, Zone};
pub use copy::CopyOptions;
pub use groups::{GroupOptions, MergeEarly, Strategy, rows_by_code};
pub use recursion::RoundOptions;
pub use joins::{AddedFilters, ByCode, RangeSearch, GroupsFirst, JoinOptions, JoinedRows, KeyFilters, ManyPairs, Tables};
pub use kernels::Compiled;
pub use file_table::FileTable;
pub use made::ResultOptions;
pub use memory::{MemoryColumn, MemoryTable};
/// For tests that write files.
#[doc(hidden)]
pub use process::{allow_many_files, clean_up_at_signals, give_memory_back, use_large_regions};
pub use record::Note;
pub use result::{QueryResult, Rows, Value};
pub use s3::S3Options;
pub use schedule::Cancel;
pub use sort::SortOptions;
pub use spill::{Disk, Folder, Place, SpillOptions, UseZstd};
pub use storage::{BoxFuture, End, FileBytes, LocalFile, Storage};

#[cfg(test)]
#[global_allocator]
static ALLOCATOR: random::guard::Guard = random::guard::Guard;

// Everything in here finds them as its own modules.
use extension::{Budget, BufferPool, Detailed, FileFormat, GivenOption, Hints, NewTable, Opener, Own, Part as PartOfTable, ReadWith, Reading, SourceKind};
use batch::{OfTable, TableKernel, TextKernels};
use broken::catch;
use chosen::ChosenTable;
use compiler::{Command, ConstantText, CopyTo, Entry, Kind, Output, Pipelines, Scan, SortedGroups, Statement, with_levels};
use converted::Casts;
use copy::{Copy, Remote, Target};
use file_columns::Folders;
use file_table::NewFiles;
use find::{File, Opened};
use growing::GrowingTable;
pub use limit::MustFit;
use limit::{QueryMemory, ReadMemory};
pub use formats::SQL_TYPES;
use opening::Opening;
use program::{Execution, Notes};
use progression::ProgressionTable;
use reader::{Giving, ScanProgress, fitting, note_given};
use record::Record;
use s3::S3;
use web::files::Web;
use schedule::{Helpers, Stop};
use sink::Sink;
use sort::on_disk::SortOnDisk;
use spill::Spill;
use text::LeftTexts;
use ::kernels::{compress, decompress, zstd};
use std::{collections::{HashMap, VecDeque}, io, ops::Range, path::Path, sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering::Relaxed}}};
use union::UnionTable;
use unnest::UnnestTable;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Compiler(#[from] compiler::Error),
    #[error("in {place}: {error}")]
    In { place: String, error: Box<Error> },
    #[error("there is no table `{0}`")]
    UnknownTable(String),
    #[error("there is no file `{0}`")]
    UnknownFile(String),
    #[error("there are no files")]
    NoFiles,
    #[error("{name}: {source}")]
    Io { name: String, source: io::Error },
    /// See [`compiler::PartitionBy::overwrites`].
    #[error("{0}: the folder isn't empty. With `OVERWRITE_OR_IGNORE`, files with the same names are replaced, and all others stay")]
    NotEmpty(String),
    /// Something in a file that we can't read.
    #[error("{0}")]
    File(String),
    /// The same with details that take a while to find out. Before anybody sees it, it becomes an [`Error::File`] with these.
    #[doc(hidden)]
    #[error("{0}")]
    Detailed(Box<dyn Detailed>),
    #[error("the query needs more than the limit of {} MB of memory", .0 >> 20)]
    QueryMemory(usize),
    /// The same if there's a disk for what doesn't fit, but not for this.
    #[error("the query needs more than the limit of {} MB of memory. {what}", .limit >> 20)]
    MustFit { limit: usize, what: MustFit },
    #[error("a text has more than 4 GB")]
    TextTooLong,
    #[error("a list has more than 4 GB")]
    ListTooLong,
    #[error("the lists or series of a table have more than 4 billion values in total, which is too many")]
    TooManyRows,
    #[error("a series has more than 280 trillion values, which would take too long")]
    SeriesTooLong,
    #[error("there has to be exactly one query")]
    NotASingleQuery,
    #[error("the query was cancelled")]
    Cancelled,
    /// It's better to know all files before reading any of them, see [`growing`]. Then the statement starts again.
    #[doc(hidden)]
    #[error("not all files are open")]
    NeedsAllFiles,
    /// Nobody needs the result, because there are too many rows. That never gets to whoever runs a statement.
    #[doc(hidden)]
    #[error("there are too many rows")]
    TooMany,
    /// See [`compiler::Outcome::InVain`]. That never gets there either.
    #[doc(hidden)]
    #[error("a filter isn't worth it")]
    InVain,
    /// See [`compiler::Outcome::ManyPairs`]. Neither does this.
    #[doc(hidden)]
    #[error("a join makes too many pairs of rows")]
    ManyPairs(compiler::ManyPairs),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<extension::Error> for Error {
    fn from(error: extension::Error) -> Self {
        match error {
            extension::Error::Io { name, source } => Error::Io { name, source },
            extension::Error::Unreadable(what) => Error::File(what),
            extension::Error::Detailed(error) => Error::Detailed(error),
            extension::Error::Unsupported(what) => compiler::Error::Unsupported(what).into(),
            extension::Error::OutOfRange => compiler::Error::OutOfRange.into(),
            extension::Error::QueryMemory(limit) => Error::QueryMemory(limit),
            extension::Error::Engine(error) => *error.downcast().expect("it's one of these"),
        }
    }
}

/// For errors on their way through an extension.
impl From<Error> for extension::Error {
    fn from(error: Error) -> Self {
        match error {
            Error::Io { name, source } => extension::Error::Io { name, source },
            Error::File(what) => extension::Error::Unreadable(what),
            Error::Detailed(error) => extension::Error::Detailed(error),
            Error::QueryMemory(limit) => extension::Error::QueryMemory(limit),
            other => extension::Error::Engine(Box::new(other)),
        }
    }
}

pub enum Table {
    Memory(MemoryTable),
    Files(FileTable),
    /// Only in queries.
    #[doc(hidden)]
    Union(UnionTable),
    #[doc(hidden)]
    Unnest(UnnestTable),
    #[doc(hidden)]
    Chosen(ChosenTable),
    #[doc(hidden)]
    Progression(ProgressionTable),
    #[doc(hidden)]
    Growing(GrowingTable),
}

impl From<MemoryTable> for Table {
    fn from(table: MemoryTable) -> Self {
        Table::Memory(table)
    }
}

impl From<FileTable> for Table {
    fn from(table: FileTable) -> Self {
        Table::Files(table)
    }
}

impl From<UnionTable> for Table {
    fn from(table: UnionTable) -> Self {
        Table::Union(table)
    }
}

impl From<UnnestTable> for Table {
    fn from(table: UnnestTable) -> Self {
        Table::Unnest(table)
    }
}

impl Table {
    pub fn schema(&self) -> Schema {
        match self {
            Table::Memory(table) => table.schema(),
            Table::Files(table) => table.schema(),
            Table::Growing(table) => table.schema(),
            Table::Union(_) | Table::Unnest(_) | Table::Chosen(_) | Table::Progression(_) => unreachable!("only queries have these"),
        }
    }

    fn facts(&self) -> Facts {
        match self {
            Table::Memory(table) => table.facts(),
            Table::Files(table) => table.facts(),
            Table::Union(table) => table.facts(),
            Table::Unnest(table) => table.facts(),
            Table::Chosen(table) => table.facts(),
            Table::Progression(table) => table.facts(),
            Table::Growing(table) => table.facts(),
        }
    }

    /// For those that are nothing else.
    fn as_files(&self) -> &FileTable {
        let Table::Files(table) = self else { unreachable!("it's made of files") };
        table
    }

    /// See [`Storage::held`].
    fn held(&self) -> usize {
        match self {
            Table::Files(table) => table.held(),
            Table::Growing(table) => table.first().held(),
            _ => 0,
        }
    }

    /// See [`Storage::will_be_read_again`].
    fn will_be_read_again(&self, again: bool) {
        if let Table::Files(table) = self {
            table.files().iter().for_each(|file| file.will_be_read_again(again));
        }
    }

    /// Whether several threads couldn't share the work of a scan. It only has to say what the scan can skip.
    fn is_for_one_thread(&self, scan: &Scan) -> bool {
        match self {
            Table::Memory(table) => table.morsels(None, scan.per_row).nth(1).is_none(),
            Table::Files(table) => table.is_for_one_thread(scan),
            // Its tables come one after the other.
            Table::Union(table) => table.is_for_one_thread(scan),
            Table::Unnest(table) => table.below().is_for_one_thread(&table.scan_below(scan).scan),
            Table::Chosen(table) => table.table.is_for_one_thread(scan),
            Table::Progression(table) => table.morsels(scan).len() <= 1,
            Table::Growing(_) => false,
        }
    }

    /// About how many rows a scan reads after skipping what it can.
    fn needed_rows(&self, scan: &Scan) -> usize {
        match self {
            Table::Files(table) => table.needed_rows(scan),
            Table::Union(table) => table.needed_rows(scan),
            Table::Unnest(table) => table.below().needed_rows(&table.scan_below(scan).scan),
            Table::Progression(table) => table.needed_rows(scan),
            _ => self.facts().estimated_rows.0,
        }
    }

    /// See [`extension::Table::most_keys`].
    fn most_keys(&self) -> usize {
        match self {
            Table::Files(table) => table.most_keys(),
            Table::Union(table) => table.most_keys(),
            Table::Unnest(table) => table.below().most_keys(),
            _ => extension::FEW_KEYS,
        }
    }

    /// For tables that [`Part::Sample`] isn't for: one with some of their rows.
    async fn small_enough(&self) -> Result<Option<Table>> {
        Ok(match self {
            Table::Files(table) => table.sample().await?.map(Table::Files),
            Table::Union(table) => table.small_enough().await?.map(Table::Union),
            Table::Unnest(table) => table.below().small_enough().await?.map(|below| Table::Unnest(table.with_below(below))),
            _ => None,
        })
    }

    /// Whether every read takes a while to start.
    fn is_remote(&self) -> bool {
        match self {
            Table::Memory(_) | Table::Progression(_) => false,
            Table::Files(table) => table.is_remote(),
            Table::Union(table) => table.is_remote(),
            Table::Unnest(table) => table.below().is_remote(),
            Table::Chosen(table) => table.table.is_remote(),
            Table::Growing(table) => table.first().is_remote(),
        }
    }
}

/// A piece of a table that a worker processes at once.
enum Morsel {
    /// With their numbers, because they can have any size.
    Memory(usize, Range<usize>),
    Progression(usize, Range<usize>),
    OfFile(PartOfTable),
}

/// Which rows of a table a scan reads.
#[derive(Clone, Copy, PartialEq)]
enum Part {
    /// All that it needs.
    All,
    /// A few of these, from many places. Not for files with lines, see [`FileTable::sample`].
    Sample,
}

pub struct Options {
    pub threads: usize,
    /// The most memory that data from files may take, before decompressing it. A single morsel can
    /// still take more.
    pub memory: usize,
    /// The most memory that a query may take for its groups, for rows that are sorted, for tables that are joined, and for its
    /// result. If it needs more, it fails.
    pub query_memory: usize,
    /// How much freed memory the process may keep for the next query, besides twice of what the largest one has needed. That's only after
    /// [`use_large_regions`], because otherwise, the system decides about it.
    pub kept_memory: usize,
    /// If the footers of files answer a query for only some of the rows, the others need a scan of their own. So for local files, it's only worth it
    /// if at least this many rows don't have to be read.
    pub enough_known: usize,
    pub filtering: Filtering,
    pub groups: GroupOptions,
    pub sort: SortOptions,
    pub joins: JoinOptions,
    pub rounds: RoundOptions,
    pub results: ResultOptions,
    pub optimizer: OptimizerOptions,
    /// Whether results say what was decided while the query ran.
    pub record: bool,
    pub s3: S3Options,
    pub copy: CopyOptions,
    pub spill: SpillOptions,
    /// Whether folders such as `year=2024` are columns, see [`file_columns`].
    pub folders: bool,
    /// Whether all files of a table say together what its columns are, and not the first one. A query can also say that, with `union_by_name`.
    pub by_name: bool,
    /// The time zone of all timestamps that have one. Usually, that's the one of the machine.
    pub time_zone: Zone,
    /// Whether queries can start before all files were found and opened, see [`growing`].
    pub starts_early: bool,
    /// What runs before each call.
    pub init: Option<Init>,
}

impl Default for Options {
    fn default() -> Self {
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let installed = unsafe { libc::sysconf(libc::_SC_PHYS_PAGES) as usize * libc::sysconf(libc::_SC_PAGESIZE) as usize };
        Options {
            threads,
            memory: 1 << 30,
            query_memory: installed / 2,
            kept_memory: 1 << 30,
            enough_known: 500_000,
            filtering: Filtering::Adaptive,
            groups: GroupOptions::default(),
            sort: SortOptions::default(),
            joins: JoinOptions::default(),
            rounds: RoundOptions::default(),
            results: ResultOptions::default(),
            optimizer: OptimizerOptions::default(),
            record: false,
            s3: S3Options::default(),
            copy: CopyOptions::default(),
            spill: SpillOptions::default(),
            folders: true,
            by_name: false,
            // As for most programs, it's UTC if the machine has one that doesn't exist.
            time_zone: Zone::local().unwrap_or_else(|_| Zone::utc()),
            starts_early: true,
            init: None,
        }
    }
}

/// Runs queries over the tables that were added to it.
pub struct Engine {
    options: Options,
    formats: Vec<Arc<dyn FileFormat>>,
    sources: Vec<Arc<dyn SourceKind>>,
    io: tokio::runtime::Runtime,
    s3: S3,
    web: Arc<Web>,
    tables: HashMap<String, Arc<Table>>,
    /// What was read from pipes, by their paths, because nobody can read it again.
    pipes: Mutex<HashMap<String, pipes::Pipe>>,
    /// Buffers that no query is using, for reading files, and for the columns that a worker reads.
    read_buffers: Arc<BufferPool>,
    column_buffers: Mutex<Vec<ColumnBuffers>>,
    /// How much memory the largest query so far has needed.
    most_needed: AtomicUsize,
}

/// What a thread keeps for the columns of a table.
#[derive(Default)]
struct ColumnBuffers {
    /// Those of readers.
    own: Own,
    /// For what's calculated from each column of a file.
    outputs: Vec<outputs::OutputsBuffers>,
}

impl Engine {
    pub fn new(options: Options) -> Self {
        let mut io = tokio::runtime::Builder::new_multi_thread();
        // Reading local files that are cached mostly copies memory, so more threads don't help.
        // For files on S3, a thread handles about 1.5 GB/s.
        io.enable_all().worker_threads((options.threads / 4).max(2)).max_blocking_threads(options.threads);
        let io = io.build().expect("the operating system can start threads");
        let s3 = S3::new(options.s3.clone());
        let web = Web::new(options.s3.patience, options.query_memory);
        let read_buffers = Arc::<BufferPool>::default();
        Engine { formats: vec![], sources: vec![], options, io, s3, web, tables: HashMap::new(), read_buffers, pipes: Default::default(), column_buffers: Default::default(), most_needed: Default::default() }
    }

    /// Adds a file format. Without any, the engine can't read files. If there's one with the same name already, this one takes its place. It also comes first if a file doesn't say by its name what it
    /// is, so CSV has to be added before all others, because it takes any text.
    pub fn with_format(mut self, format: impl FileFormat + 'static) -> Self {
        self.formats.insert(0, Arc::new(format));
        self
    }

    /// Adds a kind of source for `ATTACH`, such as from another crate.
    pub fn with_source(mut self, kind: impl SourceKind + 'static) -> Self {
        self.sources.insert(0, Arc::new(kind));
        self
    }

    /// As in other engines, it makes no difference how the letters of its name are written.
    pub fn add(&mut self, name: impl Into<String>, table: impl Into<Table>) {
        self.tables.insert(name.into().to_lowercase(), Arc::new(table.into()));
    }

    /// A table that something else than our formats knows how to read.
    pub fn add_from(&mut self, name: &str, table: Arc<dyn extension::Table>) {
        self.add(name, FileTable::without_files(name, table));
    }

    fn added(&self, name: &str) -> Option<&Arc<Table>> {
        self.tables.get(&name.to_lowercase())
    }

    /// Opens local files as a single table, with their rows in this order. The name of the first one says which format they have.
    pub fn open(&self, paths: &[impl AsRef<Path>]) -> Result<Table> {
        let first = paths.first().ok_or(Error::NoFiles)?.as_ref();
        let ending = first.extension().map(|ending| ending.to_string_lossy().to_lowercase()).unwrap_or_default();
        let format = self.formats.iter().find(|format| format.names().endings.contains(&&ending[..]));
        let format = format.ok_or_else(|| Error::File(format!("{}: there's no format for files with this ending", first.display())))?;
        self.open_with(format.opener(&self.new_table()), paths.iter().map(|path| File::Local(path.as_ref().into())).collect())
    }

    /// The same for files from somewhere else, given the name of their format, and what a query could say about them.
    pub fn open_storage(&self, format: &str, options: &[GivenOption], files: Vec<Arc<dyn Storage>>) -> Result<Table> {
        let format = self.formats.iter().find(|other| other.names().name == format).ok_or_else(|| Error::File(format!("there's no format `{format}`")))?;
        self.open_with(format.opener(&NewTable { options, ..self.new_table() }), files.into_iter().map(File::Remote).collect())
    }

    /// One that no query says anything about.
    fn new_table(&self) -> NewTable<'static> {
        NewTable { path: String::new(), options: &[], by_name: self.options.by_name, zone: self.options.time_zone, types: SQL_TYPES }
    }

    fn open_with(&self, opener: Arc<dyn Opener>, files: Vec<File>) -> Result<Table> {
        if files.is_empty() {
            return Err(Error::NoFiles);
        }
        self.io.block_on(async {
            let opening = Opening::new(opener.clone(), self.memory_for_files());
            let files = opening.open_all(files, self.options.threads).await?;
            // The columns from folders, unless the names of the files say which ones there are.
            let folders = (!self.options.folders).then(Folders::default);
            FileTable::open(&opener, NewFiles { files, in_memory: self.memory_for_files() - opening.left(), folders }, None).await.map(Table::Files)
        })
    }

    /// Opens all files that match a URL such as `s3://bucket/path/*.parquet` as a single table.
    pub fn open_s3(&self, url: &str, cancel: &Cancel) -> Result<Table> {
        let table = self.table(url, &mut Opened::default(), cancel)?;
        Ok(Arc::into_inner(table).expect("nobody else has it"))
    }

    fn wait_for<T>(&self, work: impl Future<Output = Result<T>>, cancel: &Cancel) -> Result<T> {
        self.io.block_on(async {
            tokio::select! {
                done = work => done,
                () = cancel.cancelled() => Err(Error::Cancelled),
            }
        })
    }

    /// Waits until a table has read what it needs to know more about itself. If nobody needs its rows anymore, the scan notices that itself.
    fn prepare(&self, files: &FileTable, hints: &Hints, memory: &QueryMemory, stop: &Stop) -> Result<()> {
        self.io.block_on(async {
            tokio::select! {
                done = files.prepare(hints, memory) => Ok(done?),
                () = stop.stopped() => Ok(()),
            }
        })
    }

    /// How much memory files may take that are read as a whole when they are opened.
    fn memory_for_files(&self) -> usize {
        self.options.memory / 8 * 7
    }

    /// Runs a single query. There can be statements before it that return nothing, such as `CREATE VIEW`.
    pub fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_with(sql, &Cancel::new())
    }

    /// Runs a query that can be cancelled from another thread.
    pub fn query_with(&self, sql: &str, cancel: &Cancel) -> Result<QueryResult> {
        let entries = self.entries(sql)?;
        if entries.iter().filter(|entry| entry.command.returns_rows()).count() != 1 {
            return Err(Error::NotASingleQuery);
        }
        let mut result = None;
        self.run_entries(entries, cancel, |only| result = Some(only))?;
        Ok(result.expect("one of them returns something"))
    }

    /// Runs any number of statements, one after the other, until one of them fails. Each result is passed on before the next statement starts. Mistakes in the syntax are
    /// found before the first one starts.
    pub fn run_all(&self, sql: &str, cancel: &Cancel, pass_on: impl FnMut(QueryResult)) -> Result<()> {
        self.run_entries(self.entries(sql)?, cancel, pass_on)
    }

    fn entries(&self, sql: &str) -> Result<Vec<Entry>> {
        let functions: Vec<&str> = self.sources.iter().filter_map(|kind| kind.names().query).collect();
        Ok(compiler::commands(sql, self.options.init.as_ref(), self.options.time_zone, &self.formats, &functions)?)
    }

    fn run_entries(&self, entries: Vec<Entry>, cancel: &Cancel, pass_on: impl FnMut(QueryResult)) -> Result<()> {
        let mut opened = Opened::default();
        let result = self.run_each(entries, &mut opened, cancel, pass_on);
        self.finish_sources(std::mem::take(&mut opened.attached));
        drop(opened);
        result
    }

    fn run_each(&self, entries: Vec<Entry>, opened: &mut Opened, cancel: &Cancel, mut pass_on: impl FnMut(QueryResult)) -> Result<()> {
        let mut entries = VecDeque::from(entries);
        while let Some(Entry { command, views, is_first }) = entries.pop_front() {
            opened.later = entries.iter().filter_map(|entry| entry.command.statement()).flat_map(|statement| statement.tables()).cloned().collect();
            let result = with_levels(command.statement().map_or(0, Statement::levels), || match command {
                Command::Query(statement) => self.run_statement(statement, None, self.can_spill(), self.usual_notes(), opened, cancel).map(Some),
                Command::Copy { statement, to } => self.run_statement(statement, Some(&to), false, self.usual_notes(), opened, cancel).map(|result| Some(result).filter(|_| !to.is_output())),
                Command::View { place, statement } => self.check_view(place, &statement, &entries, opened, cancel).map(|()| None),
                Command::Table { name, columns, statement } => self.store_table(name, &columns, statement, opened, cancel).map(|()| None),
                Command::DropTable(name) => {
                    opened.temporary.remove(&name);
                    Ok(None)
                }
                Command::Attach(attach) => self.attach(attach, opened, cancel).map(|()| None),
                Command::Describe(statement) => self.describe(&statement, opened, cancel).map(Some),
                Command::Explain { statement, to, runs } => self.explain(statement, to.as_ref(), runs, opened, cancel).map(Some),
            });
            let result = result.map_err(|error| self.with_place(error, views, is_first, opened, cancel))?;
            result.into_iter().for_each(&mut pass_on);
        }
        Ok(())
    }

    fn usual_notes(&self) -> Notes {
        if self.options.record { Notes::Short } else { Notes::None }
    }

    fn can_spill(&self) -> bool {
        self.options.spill.to.is_some()
    }

    /// With `to`, the rows go to a file, and the result says how many there are. `makes_table` says whether they become a table instead.
    fn run_statement(&self, statement: Statement, to: Option<&CopyTo>, makes_table: bool, notes: Notes, opened: &mut Opened, cancel: &Cancel) -> Result<QueryResult> {
        let before = (Compiled::so_far(), JoinedRows::so_far());
        let record = (notes != Notes::None).then(|| Arc::new(Record::new()));
        let recording = record.clone().map(|record| cancel.recording(record));
        let cancel = recording.as_ref().unwrap_or(cancel);
        let memory = QueryMemory::new(self.options.query_memory);
        // Without all files, some of the rows would have to be written twice if it starts again.
        let growing = if to.is_none() { self.only_files(&statement, opened, cancel)? } else { None };
        let (mut tables, mut started) = (vec![], None);
        if let Some(growing) = growing {
            tables.push(Arc::new(Table::Growing(growing)));
            match catch(|| Execution::new(self, &tables, &memory, notes).making_table(makes_table).run(&statement, cancel)) {
                // If all files say what the columns are, nothing is wrong yet if a value doesn't fit, or if there's no such calculation for these types.
                Err(error) if matches!(error, Error::NeedsAllFiles) || matches!((&error, &*tables[0]), (Error::Detailed(_) | Error::Compiler(_), Table::Growing(growing)) if growing.are_by_name()) => {
                    let Table::Growing(growing) = &*tables[0] else { unreachable!("it's this one") };
                    tables = vec![self.all_files(&statement, growing, cancel)?];
                }
                result => started = Some(result),
            }
        } else {
            tables = self.tables_of(&statement, opened, cancel)?;
        }
        let _held = memory.reserve(tables.iter().map(|table| table.held()).sum::<usize>() + opened.stored_bytes())?;
        let copy = to.map(|to| Copy::new(to, &self.options.copy, self.options.threads, &memory, Remote { s3: &self.s3, io: self.io.handle(), cancel })).transpose()?;
        let result = started.unwrap_or_else(|| catch(|| Execution::new(self, &tables, &memory, notes).copying(copy.as_ref()).making_table(makes_table).run(&statement, cancel)));
        self.keep_memory(memory.most());
        let (rows, names) = result.map_err(|error| match error {
            Error::Detailed(error) => self.io.block_on(error.with_details()).into(),
            Error::QueryMemory(limit) => memory.take_disk_error().unwrap_or_else(|| memory.must_fit().filter(|_| self.can_spill()).map_or(Error::QueryMemory(limit), |what| Error::MustFit { limit, what })),
            error => error,
        })?;
        if let Some(copy) = copy {
            copy.finish()?;
            // Later statements may read the new file.
            opened.clear();
        }
        if tables.iter().any(|table| matches!(&**table, Table::Files(table) if !table.has_files)) {
            // Then a source knows that the statement is over.
            drop(tables);
        } else {
            // Unmapping files that were opened for this query takes a while, and nobody has to wait for it.
            self.io.spawn_blocking(move || drop(tables));
        }
        Ok(QueryResult { names, rows, compiled: Compiled::so_far().since(before.0), joined: JoinedRows::so_far().since(before.1), record: record.map_or(vec![], |record| record.take()) })
    }

    /// Runs a query, and stores its rows as a table for the statements after it.
    fn store_table(&self, name: String, columns: &[String], statement: Statement, opened: &mut Opened, cancel: &Cancel) -> Result<()> {
        let QueryResult { names, rows, .. } = self.run_statement(statement, None, true, Notes::None, opened, cancel)?;
        if columns.len() > names.len() {
            return Err(compiler::Error::TooManyNames(columns.len(), names.len()).into());
        }
        let names: Vec<String> = columns.iter().chain(&names[columns.len()..]).cloned().collect();
        let memory = QueryMemory::new(self.options.query_memory);
        let _held = memory.reserve(opened.stored_bytes() + rows.bytes().iter().sum::<usize>())?;
        let table = MemoryTable::of_statement(rows, compiler::different_names(&names), self.options.threads);
        let bytes = table.bytes();
        opened.temporary.insert(name, (Arc::new(table.into()), bytes));
        Ok(())
    }

    /// See [`Options::kept_memory`]. This query has needed so much.
    fn keep_memory(&self, needed: usize) {
        let most = self.most_needed.fetch_max(needed, Relaxed).max(needed);
        process::keep_at_most(self.options.kept_memory + 2 * most);
    }

    /// Runs a query over a single table.
    fn run_table(&self, table: &Table, pipelines: &Pipelines, to: Option<&dyn Target>, memory: &QueryMemory, cancel: &Cancel) -> Result<Rows> {
        let input = WholeTable { engine: self, table, scan: &pipelines.scan, memory };
        self.run(&input, &[(pipelines, self.filtering(table))], to, memory, cancel)
    }

    /// The same for several tables, one after the other, see [`Pipelines::over_sides`].
    fn run_tables(&self, tables: &[Arc<Table>], pipelines: &[Pipelines], to: Option<&dyn Target>, memory: &QueryMemory, cancel: &Cancel) -> Result<Rows> {
        let input = WholeTables { engine: self, tables: tables.iter().zip(pipelines).map(|(table, pipelines)| (&**table, &pipelines.scan)).collect(), memory };
        let pipelines: Vec<(&Pipelines, Filtering)> = pipelines.iter().zip(tables).map(|(pipelines, table)| (pipelines, self.filtering(table))).collect();
        self.run(&input, &pipelines, to, memory, cancel)
    }

    fn filtering(&self, table: &Table) -> Filtering {
        // Finding and converting fields is so expensive that everything else hardly matters.
        let is_text = match table {
            Table::Files(table) => table.is_text(),
            Table::Growing(table) => table.first().is_text(),
            _ => false,
        };
        let is_expensive = is_text && self.options.filtering == Filtering::Adaptive;
        if is_expensive { Filtering::First } else { self.options.filtering }
    }

    /// Runs the pipelines of a query over all rows of the input. If these are from several tables, each of them has its own. With `to`, rows that aren't sorted go to a
    /// file right away, and aren't part of the result.
    fn run(&self, input: &impl Input, tables: &[(&Pipelines, Filtering)], to: Option<&dyn Target>, memory: &QueryMemory, cancel: &Cancel) -> Result<Rows> {
        let rows = self.run_kind(input, tables, to, memory, cancel)?;
        // What's calculated last isn't copied anymore, such as after sorting or grouping.
        let constants: Vec<ConstantText> = tables.iter().flat_map(|(pipelines, _)| pipelines.constant_texts()).collect();
        to.into_iter().for_each(|to| to.keep_constants(constants.clone()));
        Ok(rows.with_constants(constants))
    }

    /// For what doesn't fit into memory, if there's a place for it.
    fn spill<'a>(&'a self, memory: &'a QueryMemory, cancel: &'a Cancel) -> Option<Spill<'a>> {
        let SpillOptions { to, zstd, .. } = &self.options.spill;
        to.as_ref().map(|place| Spill::new(place.clone(), *zstd, self.io.handle(), memory, cancel))
    }

    /// The same for the rows of a result that's sorted.
    fn sort_on_disk<'a>(&'a self, output: &'a Output, spill: Option<&'a Spill<'a>>, memory: &'a QueryMemory) -> Option<SortOnDisk<'a>> {
        SortOnDisk::new(spill?, output, &self.options, memory)
    }

    fn run_kind(&self, input: &impl Input, tables: &[(&Pipelines, Filtering)], to: Option<&dyn Target>, memory: &QueryMemory, cancel: &Cancel) -> Result<Rows> {
        let kind = &tables[0].0.kind;
        if kind.output().limit == Some(0) {
            return Ok(Rows::default());
        }
        let stop = Stop::with_keys(cancel, kind.best_first().map_or(1, |best| best.keys.len()));
        match kind {
            Kind::Rows(select) => {
                let of_tables = tables.iter().map(|(Pipelines { scan, kind }, filtering)| {
                    let Kind::Rows(select) = kind else { unreachable!("they are all of the same kind") };
                    OfTable::new(scan, TableKernel::new(&select.rows), [&select.rows], *filtering, memory)
                });
                let tables: Vec<OfTable<_>> = of_tables.collect();
                let spill = self.spill(memory, cancel);
                let on_disk = self.sort_on_disk(&select.output, spill.as_ref(), memory);
                let shared = rows::Results::new(&select.output, memory, &stop, input.rows_if_few()).going_to(to).with_disk(on_disk.as_ref());
                memory.needs(on_disk.is_none().then(|| needs_windows(&select.output)).flatten(), || {
                    let workers = input.read(&stop, || Ok(rows::Worker::new(&shared, &tables)))?;
                    rows::finish(&shared, workers, &self.options, cancel)
                })
            }
            Kind::Totals(totals) => {
                let of_tables = tables.iter().map(|(Pipelines { scan, kind }, filtering)| {
                    let Kind::Totals(totals) = kind else { unreachable!("they are all of the same kind") };
                    OfTable::new(scan, totals::Kernels::new(totals), totals.aggregates.iter().chain(&totals.texts).chain(&totals.sketches), *filtering, memory)
                });
                let tables: Vec<OfTable<_>> = of_tables.collect();
                let workers = input.read(&stop, || totals::Worker::new(totals, &tables, memory, &stop, self.options.threads))?;
                totals::finish(totals, workers, memory, &self.options, &stop, cancel)
            }
            Kind::Groups(grouped) => {
                let of_tables = tables.iter().map(|(Pipelines { scan, kind }, filtering)| {
                    let Kind::Groups(grouped) = kind else { unreachable!("they are all of the same kind") };
                    let groupings = grouped.scan.iter().flat_map(|ways| [&ways.aggregate, &ways.partition_rows]);
                    OfTable::new(scan, groups::Kernels::new(grouped, &self.options, memory), groupings.chain(grouped.sorted.iter().filter_map(SortedGroups::rows_of_table)), *filtering, memory)
                });
                let tables: Vec<OfTable<_>> = of_tables.collect();
                let spill = self.spill(memory, cancel);
                let numbered = input.running().last().map_or(0, |groups| *groups as usize);
                let sorted: Vec<Option<SortOnDisk>> = grouped.sorted.iter().map(|sorted| SortOnDisk::of_groups(spill.as_ref()?, sorted, &self.options, memory)).collect();
                let left = LeftTexts::new(memory);
                let shared = groups::Groups::new(grouped, &tables, &self.options, memory, &stop, numbered, input.expected_rows(), (spill.as_ref(), &sorted), &left);
                let on_disk = self.sort_on_disk(&grouped.output, spill.as_ref(), memory);
                let needs_values = sorted.iter().any(Option::is_none).then_some(MustFit::Values);
                memory.needs(needs_values.or_else(|| needs_windows(&grouped.output).filter(|_| on_disk.is_none())), || {
                    let workers = input.read(&stop, || groups::Worker::new(&shared))?;
                    groups::finish(&shared, workers, input.running(), (to, on_disk.as_ref()), cancel)
                })
            }
        }
    }

    /// Reads a table with several threads, and returns the sinks that they filled.
    fn scan<S: Sink + Send>(&self, table: &Table, scan: &Scan, part: Part, stop: &Stop, memory: &QueryMemory, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        match table {
            Table::Union(union) => self.scan_union(union, scan, part, stop, memory, start),
            Table::Unnest(unnest) => self.scan_unnested(unnest, scan, part, stop, memory, start),
            Table::Growing(table) => self.scan_growing(table, scan, stop, memory, start),
            _ => self.scan_one(table, scan, part, stop, memory, start),
        }
    }

    /// The same for one that isn't made of others.
    fn scan_one<S: Sink + Send>(
        &self,
        table: &Table,
        scan: &Scan,
        part: Part,
        stop: &Stop,
        memory: &QueryMemory,
        start: impl Fn() -> Result<S> + Sync,
    ) -> Result<Vec<S>> {
        let (table, chosen) = if let Table::Chosen(ChosenTable { table, rows }) = table { (&**table, Some(rows)) } else { (table, None) };
        let Scan { columns, enough, .. } = scan;
        let (sender, ready) = crossbeam_channel::unbounded();
        let mut fetching = None;
        let kernels = &TextKernels::new(columns, memory);
        let facts = || table.facts();
        let casts = &Casts::new(scan, &facts, memory);
        let in_files = if let Table::Files(files) = table { Some(files.wanted(scan)) } else { None };
        let of_files = || in_files.as_ref().expect("it's made of files");
        let own_progress = Arc::new(ScanProgress::new(stop));
        let progress: Arc<dyn extension::Progress> = own_progress.clone();
        let (mut reader, mut threads) = (None, self.options.threads);
        // If there are only few parts, others can help with them later.
        let (mut most, given) = (0, AtomicUsize::new(0));
        let rows = AtomicUsize::new(0);
        // The reader can have threads of its own that make more parts.
        let mut for_feeders = None;
        // For stored results, some of which may be on disk.
        let mut from_disk = None;
        match table {
            Table::Memory(table) => {
                // With chosen rows, nobody knows where the first ones are.
                let morsels: Vec<_> = if part == Part::Sample { table.sample().collect() } else { table.morsels(enough.filter(|_| chosen.is_none()), scan.per_row).collect() };
                from_disk = table.from_disk(columns.iter().filter(|column| !column.is_calculated(columns)).map(|column| column.number), &morsels, memory, stop);
                morsels.into_iter().for_each(|(number, rows)| sender.send(Ok(Morsel::Memory(number, rows))).expect("the queue is open"));
                // A sample is done sooner than other threads could start.
                threads = if part == Part::Sample { 1 } else { threads.min(sender.len().max(1)) };
                drop(sender);
            }
            Table::Files(files) => {
                let with = ReadWith {
                    wanted: &of_files().wanted,
                    chosen: chosen.map(|chosen| chosen as _),
                    finds_places: scan.finds_places,
                    is_sample: part == Part::Sample,
                    is_alone: true,
                    threads,
                    most: self.options.memory - files.in_memory.min(self.options.memory / 2),
                    first: 0,
                    memory,
                    buffers: &self.read_buffers,
                    progress: &progress,
                };
                self.prepare(files, &of_files().wanted.hints, memory, stop)?;
                let Reading { parts, reader: own, count, may_share, each, ahead: [first, all], in_order, .. } = files.start(scan, with);
                most = if in_order { 1 } else { fitting(threads, each, memory, stop) };
                let feeders = own.feeders();
                threads = if may_share { most.min(count.map_or(most, |count| count.max(1))) } else { most };
                let budget = Budget::new(first, all);
                for_feeders = (feeders > 0).then(|| (feeders.min(threads), sender.clone(), budget.clone()));
                reader = Some((own, budget.clone()));
                let fetch = schedule::fetch_all(parts, |part, data| Morsel::OfFile(PartOfTable { data: Some(data), ..part }), sender, budget, self.read_buffers.clone(), stop.clone());
                fetching = Some(self.io.spawn(fetch));
            }
            Table::Progression(table) => {
                let morsels = if part == Part::Sample { table.sample(scan).collect() } else { table.morsels(scan) };
                threads = if part == Part::Sample { 1 } else { threads.min(morsels.len().max(1)) };
                morsels.into_iter().for_each(|(number, rows)| sender.send(Ok(Morsel::Progression(number, rows))).expect("the queue is open"));
                drop(sender);
            }
            Table::Union(_) | Table::Unnest(_) | Table::Chosen(_) | Table::Growing(_) => unreachable!("only what they are made of is read here"),
        }
        let start = || Ok((start()?, self.column_buffers.lock().unwrap().pop().unwrap_or_default(), ReadMemory::new(memory)));
        let work = |(sink, buffers, memory): &mut (S, ColumnBuffers, ReadMemory), morsel, helpers: &Helpers, give: &dyn Fn(Morsel)| match (table, morsel) {
            (Table::Memory(table), Morsel::Memory(number, rows)) => table.run((number, rows), chosen, from_disk.as_ref(), kernels, sink, stop),
            (Table::Progression(table), Morsel::Progression(number, rows)) => table.run((number, rows), kernels, sink, stop),
            (Table::Files(files), Morsel::OfFile(part)) => {
                let give = |part| {
                    given.fetch_add(1, Relaxed);
                    give(Morsel::OfFile(part));
                };
                let (reader, _) = reader.as_ref().expect("it was made for the scan");
                files.run((&**reader, part), (kernels, of_files(), casts), chosen, (buffers, memory, files.row_limit(&rows)), sink, &Giving { helpers, give: &give })
            }
            _ => unreachable!("morsels belong to their table"),
        };
        let workers = std::thread::scope(|scope| {
            // They drop their senders at the end, so that the queue can end.
            if let Some((count, sender, budget)) = for_feeders.take() {
                let (reader, _) = reader.as_ref().expect("it was made for the scan");
                for _ in 0..count {
                    let (sender, budget) = (sender.clone(), budget.clone());
                    scope.spawn(move || reader.feed(&budget, threads, &|part| sender.send(part.map(Morsel::OfFile).map_err(Error::from)).is_ok()));
                }
            }
            schedule::run_sharing(threads, most.max(threads), ready, stop, start, work)
        });
        if let Some(fetching) = fetching {
            // If it panicked, the queue ended early, and the result would be missing rows.
            self.io.block_on(fetching).unwrap_or_else(|error| std::panic::resume_unwind(error.into_panic()));
        }
        if let Some((reader, budget)) = &reader {
            reader.finish(budget.reads());
        }
        note_given(&given, stop);
        let (sinks, mut buffers): (Vec<S>, Vec<_>) = workers?.into_iter().map(|(sink, buffers, _)| (sink, buffers)).unzip();
        self.column_buffers.lock().unwrap().append(&mut buffers);
        own_progress.take_failure().map_or(Ok(sinks), Err)
    }
}

/// Where the rows of a query come from.
trait Input {
    /// Passes all of them to sinks, one for each thread, and returns these.
    fn read<S: Sink + Send>(&self, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>>;

    /// About how many rows there are before the filter, if that's known.
    fn expected_rows(&self) -> Option<usize> {
        None
    }

    /// If each group also needs those before it, the numbers of the ones that don't have any before them, and at the end how many groups
    /// there are. See [`RunningGroups`](compiler::RunningGroups).
    fn running(&self) -> &[u32] {
        &[]
    }

    /// If the result is [only needed if it has few rows](Scan::only_if_few): about how many rows there are before the filter.
    fn rows_if_few(&self) -> Option<usize> {
        None
    }
}

/// Whether window functions calculate the rows of a result. Then these all have to be there at once, unless they can go to disk.
fn needs_windows(output: &Output) -> Option<MustFit> {
    output.order.as_ref()?.windows.as_ref().map(|_| MustFit::Windows)
}

/// A query over a single table.
struct WholeTable<'a> {
    engine: &'a Engine,
    table: &'a Table,
    scan: &'a Scan,
    memory: &'a QueryMemory,
}

impl Input for WholeTable<'_> {
    fn read<S: Sink + Send>(&self, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        self.engine.scan(self.table, self.scan, Part::All, stop, self.memory, start)
    }

    fn expected_rows(&self) -> Option<usize> {
        Some(self.table.needed_rows(self.scan))
    }

    fn rows_if_few(&self) -> Option<usize> {
        self.scan.only_if_few.then(|| self.table.needed_rows(self.scan))
    }
}

/// A query over several tables, one after the other. The threads keep what they have so far when the next one starts.
struct WholeTables<'a> {
    engine: &'a Engine,
    tables: Vec<(&'a Table, &'a Scan)>,
    memory: &'a QueryMemory,
}

impl Input for WholeTables<'_> {
    fn read<S: Sink + Send>(&self, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let sinks = Mutex::new(vec![]);
        for (number, (table, scan)) in self.tables.iter().enumerate() {
            if stop.has_enough() {
                break;
            }
            stop.start_table();
            let next = || {
                let before = sinks.lock().unwrap().pop();
                let mut sink = before.map_or_else(&start, Ok)?;
                sink.start_table(number);
                Ok(sink)
            };
            let used = self.engine.scan(table, scan, Part::All, stop, self.memory, next)?;
            sinks.lock().unwrap().extend(used);
        }
        Ok(sinks.into_inner().unwrap())
    }
}
