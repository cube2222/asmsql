//! Tables in text files with a row in each line: JSON and CSV.
//!
//! Files are split into pieces, which are processed on their own (`split.rs`). For each batch of lines, there are two steps:
//!
//! 1. **Find** where the needed fields start in each line. After the last one, go straight to the next line.
//! 2. **Convert** a column to values, once something asks for it (`batch.rs`).
//!
//! So a field that's only needed in the result is only converted for the rows that are left after filtering, and one that
//! isn't needed at all costs nothing but skipping it.
//!
//! The kernels for both are in the compiler. What's different between the two formats is behind the traits [`Format`]
//! and [`Finder`], in `json.rs` and `csv.rs`. The names and types of columns come from a sample (`sample.rs`).

mod batch;
mod csv;
mod json;
mod marks;
mod sample;
mod search;
mod split;

use crate::{
    Column, Error, Estimate, Facts, Result, Schema, Zone,
    batch::{TextKernels, stored_columns},
    file_columns::{FileColumns, Folders},
    limit::{Counted, ReadMemory},
    schedule::{Fetch, Fetched, Stop},
    sink::Sink,
    storage::Storage,
};
pub use batch::Buffers;
use batch::{Batch, Finders};
use compiler::{Converter, LINES_SLACK, NullsFn, PipelineColumn, Text, grouped};
use marks::Marks;
use sample::Density;
use search::count;
use split::{Joined, Piece, STATES, Split, State};
use std::{
    collections::HashMap,
    fmt,
    ops::Range,
    sync::{Arc, Mutex, OnceLock},
};
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinSet};

/// How to read files with lines.
#[derive(Clone)]
pub struct LineOptions {
    /// How many rows to look at to find out the names and types of columns.
    pub sample: usize,
    /// The size of the pieces that local files are split into.
    pub piece: usize,
    /// The same for files where every read takes a while to start. On S3, this is one request.
    pub remote_piece: usize,
}

/// If a query only needs the first rows, and these take about this much of a file at most, a single thread reads one piece after
/// the other, until it has enough. So hardly anything else is read.
const FEW: usize = 4 << 20;

/// The smallest pieces for that.
const SMALLEST_PIECE: usize = 16 << 10;

impl Default for LineOptions {
    fn default() -> Self {
        LineOptions { sample: 1000, piece: 1 << 20, remote_piece: 2 << 20 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineFormat {
    /// An object in each line.
    Json,
    /// Values with something between them. If it's not known what, that's found out from the first rows.
    Csv { delimiter: Option<u8> },
}

/// Some whole lines. Each of them ends with a line break, and [`LINES_SLACK`] more bytes can be read after the last one.
#[derive(Clone, Copy)]
pub struct Lines<'a> {
    pub bytes: &'a [u8],
    /// What the format has found out about the bytes before. If it has marks, there can be other bytes before the first line.
    pub marks: &'a Marks,
    pub start: usize,
}

/// Where things are in the lines of a batch, as distances from the start of [`Lines::bytes`]. If a line doesn't have a field,
/// its place is one where no value can start: the line break, or 0 in JSON.
#[derive(Default)]
pub struct Found {
    /// Where each line starts. Lines that aren't rows are left out.
    pub starts: Vec<u32>,
    /// The line breaks of the same lines, if the format needs them later.
    pub ends: Vec<u32>,
    /// For each field that the query needs, where its value starts in each line. They have room for a whole batch.
    pub places: Vec<Vec<u32>>,
    /// The same for [`Fields::string_ends`](compiler::Fields::string_ends), if the format finds out about them.
    pub string_ends: Vec<Vec<u32>>,
}

/// Something in a file that can't be read, and where it is, as a distance from the start of [`Lines::bytes`].
#[derive(Debug)]
pub struct Broken {
    pub at: usize,
    pub what: &'static str,
}

/// The same as an error. Most of these never get to anybody, for example because no row needs the value. So it's only found out later which line it is.
pub struct BrokenLine {
    file: Arc<dyn Storage>,
    /// Where it is in the file.
    at: u64,
    what: String,
}

impl BrokenLine {
    /// This has to read everything before it again. That's not worth it for more than this much, which takes about a second.
    const MOST: u64 = 4 << 30;
    const MOST_REMOTE: u64 = 64 << 20;

    /// The error that also says which line it is, counted from 1.
    pub(crate) async fn with_number(self) -> Error {
        let breaks = self.breaks_before().await;
        Error::File(breaks.map_or_else(|| self.to_string(), |breaks| in_line(&self.file.name(), breaks, self.at, &self.what)))
    }

    async fn breaks_before(&self) -> Option<usize> {
        const STEP: usize = 1 << 20;
        if !self.file.is_repeatable() || self.at > if self.file.is_remote() { Self::MOST_REMOTE } else { Self::MOST } {
            return None;
        }
        let mut breaks = 0;
        for start in (0..self.at).step_by(STEP) {
            let range = start..self.at.min(start + STEP as u64);
            let len = (range.end - range.start) as usize;
            let read = self.file.read(vec![(range, vec![0; len])]).await.ok()?;
            breaks += count(&read[0][..len], b'\n');
        }
        Some(breaks)
    }
}

/// An error with the number of its line, given how many line breaks come before it. Like in editors, those within a value count as well.
fn in_line(name: &str, breaks: usize, at: u64, what: impl fmt::Display) -> String {
    format!("{name}, line {} (byte {at}): {what}", breaks + 1)
}

impl fmt::Display for BrokenLine {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}, at byte {}: {}", self.file.name(), self.at, self.what)
    }
}

impl fmt::Debug for BrokenLine {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self}")
    }
}

type Read<T> = std::result::Result<T, Broken>;

/// What a format has to provide. It's made from a sample, and knows the columns of the table.
pub trait Format: Send + Sync {
    /// Goes through a piece without knowing the state in which it starts, and returns the state after it for each of them. `None` if
    /// a line break always ends a line, so that there are no states. `columns` has the numbers of those that the query needs. Anything
    /// that's useful for finding them can be added to the marks, which may still have those of another piece.
    fn explore(&self, piece: &[u8], columns: &[usize], marks: &mut Marks) -> Option<[State; STATES]>;

    /// From the end of the first line to the end of the last one, after their line breaks. `None` if no line ends in the piece.
    fn lines(&self, piece: &[u8], state: State, marks: &mut Marks) -> Option<Range<usize>>;

    /// What's left of the first line of a file: the end of it, or nothing if it only has the names of the columns.
    fn first_line<'a>(&self, line: &'a [u8]) -> Read<&'a [u8]>;

    /// The format of a single file, given its first line, if it has its columns in other places than most. Fails if one of those that
    /// the query needs isn't there, with the reason, and the place that it's about.
    fn adapt(&self, _first_line: &[u8], _columns: &[usize]) -> std::result::Result<Option<Box<dyn Format>>, (usize, String)> {
        Ok(None)
    }

    /// Finds some fields in every line. Each one is given by its number in [`Found::places`], and by that of its column.
    fn finder(&self, fields: &[(usize, usize)]) -> Box<dyn Finder>;

    /// The kernel for a column, and what can come after its values, see [`Fields::ends`](compiler::Fields::ends). Without a
    /// kernel, [`Format::value`] gets all of them.
    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]);

    /// A kernel that finds the nulls among the values that others leave out. They have this many bytes. If there are often nulls, that's
    /// much faster than [`Format::value`].
    fn nulls(&self, _width: usize) -> Option<NullsFn> {
        None
    }

    /// Converts strings that the kernel left out, as far as that's possible for many at once. `rows` has their numbers. Returns how
    /// many are left for [`Format::value`], which are the first ones in `rows` then. Every row has room in `texts`.
    fn convert_texts(&self, _column: usize, _lines: Lines, _places: &[u32], rows: &mut [u32], _texts: &mut [Text], _memory: &mut Unescaped) -> usize {
        rows.len()
    }

    /// The value of a column at a place. This is for those that kernels leave out. There must be [`TEXT_SLACK`] readable bytes
    /// after the text, which is the case for both the lines and the memory.
    ///
    /// [`TEXT_SLACK`]: compiler::TEXT_SLACK
    fn value<'a>(&self, column: usize, lines: Lines<'a>, place: usize, memory: &'a mut Unescaped) -> Read<Value<'a>>;
}

/// What's at the place of a field.
pub enum Value<'a> {
    /// Also if the line doesn't have the field.
    Null,
    /// What the value stands for, so usually without quotes, and with the characters that escaped ones mean. If the column isn't
    /// text, it still has to be converted, and that can fail.
    Text(&'a [u8]),
    /// Something that doesn't belong into this column, as it is in the file.
    Misfit(&'a [u8]),
}

/// Finds the same fields in all lines.
pub trait Finder: Send + Sync {
    /// Goes through the lines from `at` on until there are `most` rows, or no more lines. Adds them to [`Found::starts`], which
    /// is empty, and sets the places of the fields in the same rows. Returns where the next line starts. If a line is broken,
    /// it still adds all rows before it, but not that one.
    fn next(&self, lines: Lines, at: usize, most: usize, found: &mut Found) -> Read<usize>;

    /// Sets the places in these rows, whose starts are known.
    fn find(&self, lines: Lines, rows: &[u32], found: &mut Found) -> Read<()>;
}

/// Memory for strings that aren't in the file the way they should be. They stay where they are until the next batch.
#[derive(Default)]
pub struct Unescaped {
    counted: Counted,
    /// Most batches don't need any, so this only gets its size once there's a string.
    bytes: Vec<u8>,
    used: usize,
    most: usize,
}

impl Unescaped {
    /// Starts a new batch. All of its strings together have at most this many bytes.
    fn start(&mut self, most: usize) {
        (self.used, self.most) = (0, most);
    }

    /// Has to be called after a batch. It can take as much as the lines that it's from, and long ones count themselves already.
    fn count(&mut self, memory: &ReadMemory) {
        if self.used > 0 {
            self.counted.grow_to(self.bytes.capacity(), memory);
        }
    }

    /// Adds any number of strings. `write` gets the free memory, with [`LINES_SLACK`] more bytes, and returns how many it used.
    pub fn add_all(&mut self, write: impl FnOnce(&mut [u8]) -> usize) {
        if self.used == 0 {
            self.bytes.resize(self.bytes.len().max(self.most + LINES_SLACK), 0);
        }
        self.used += write(&mut self.bytes[self.used..self.most + LINES_SLACK]);
    }

    /// Adds a string. `write` gets the free memory, and returns how many bytes it used.
    pub fn add(&mut self, write: impl FnOnce(&mut [u8]) -> usize) -> &[u8] {
        let mut len = 0;
        self.add_all(|to| {
            let most = to.len() - LINES_SLACK;
            len = write(&mut to[..most]);
            len
        });
        &self.bytes[self.used - len..self.used]
    }
}

struct LineFile {
    storage: Arc<dyn Storage>,
    size: u64,
}

impl LineFile {
    async fn open(storage: Arc<dyn Storage>) -> Result<Self> {
        let size = storage.size().await.map_err(|source| Error::Io { name: storage.name(), source })?;
        Ok(LineFile { storage, size })
    }

    /// How many there are, given their size.
    fn pieces(&self, size: usize) -> usize {
        self.size.div_ceil(size as u64) as usize
    }
}

/// One or more files with the same columns.
pub struct LineTable {
    files: Vec<LineFile>,
    format: Arc<dyn Format>,
    names: Vec<String>,
    /// The number of the column with the name of the file.
    file_columns: FileColumns,
    facts: Facts,
    density: Density,
    piece: usize,
    /// How much memory the sample takes.
    in_memory: usize,
}

/// A piece of a file.
///
/// Rows have to be in order, and joined lines come between those of two pieces. So for other parts of the engine, there are two
/// morsels for each piece: the line that ends first in it, and the lines that are only in this piece. After the last piece of a
/// file comes its last line.
pub struct Morsel {
    file: usize,
    piece: usize,
    start: u64,
}

/// The number of the first morsel of each file, in the order of the table.
fn first_morsels(files: &[LineFile], needed: &[bool], piece: usize) -> Vec<usize> {
    let first = |next: &mut usize, (file, needed): (&LineFile, &bool)| {
        let first = *next;
        *next += if *needed { 2 * file.pieces(piece) + 1 } else { 0 };
        Some(first)
    };
    files.iter().zip(needed).scan(0, first).collect()
}

fn names_of(files: &[LineFile]) -> Vec<String> {
    files.iter().map(|file| file.storage.name()).collect()
}

impl LineTable {
    pub(crate) fn files(&self) -> impl Iterator<Item = &dyn Storage> {
        self.files.iter().map(|file| &*file.storage)
    }

    /// Opens files while others are still being searched for. They are sorted by their names, or stay in the order in which
    /// they were found.
    pub(crate) async fn open(mut found: UnboundedReceiver<Arc<dyn Storage>>, by_name: bool, folders: Option<Folders>, format: LineFormat, options: &LineOptions, zone: Zone) -> Result<Self> {
        let mut opening = JoinSet::new();
        while let Some(file) = found.recv().await {
            let number = opening.len();
            opening.spawn(async move { LineFile::open(file).await.map(|file| (number, file)) });
        }
        let mut files = opening.join_all().await.into_iter().collect::<Result<Vec<_>>>()?;
        if files.is_empty() {
            return Err(Error::NoFiles);
        }
        if by_name {
            files.sort_by_cached_key(|(_, file)| file.storage.name());
        } else {
            files.sort_unstable_by_key(|(number, _)| *number);
        }
        let mut files: Vec<LineFile> = files.into_iter().map(|(_, file)| file).collect();
        let is_remote = files.iter().any(|file| file.storage.is_remote());
        let sample = sample::read(&mut files, options.sample).await?;
        let (format, columns, shortest): (Arc<dyn Format>, _, _) = match format {
            LineFormat::Json => {
                let (json, columns) = json::Json::new(&sample, zone)?;
                (Arc::new(json), columns, json::SHORTEST_LINE)
            }
            LineFormat::Csv { delimiter } => {
                let (csv, columns) = csv::Csv::new(&sample, files.len(), delimiter, zone)?;
                (Arc::new(csv), columns, csv::SHORTEST_LINE)
            }
        };
        // The last line doesn't need a line break.
        let most_rows = files.iter().map(|file| (file.size as usize + 1) / shortest).sum();
        let density = Density::new(&sample);
        let estimated_rows = Estimate(density.rows(files.iter().map(|file| file.size as usize).sum()).min(most_rows));
        let (names, columns): (Vec<String>, Vec<Column>) = columns.into_iter().map(|(name, ty)| (name, Column::any(ty, true))).unzip();
        let file_columns = FileColumns::new(names.len(), names.iter().map(|name| &name[..]), &[], folders, &names_of(&files));
        let columns = columns.into_iter().chain(file_columns.facts()).collect();
        let piece = if is_remote { options.remote_piece } else { options.piece };
        let in_memory = sample.iter().map(|sample| sample.bytes().len()).sum();
        Ok(LineTable { files, format, names, file_columns, facts: Facts { most_rows, estimated_rows, columns }, density, piece: piece.clamp(1, 1 << 30), in_memory })
    }

    /// How much memory the table takes while nothing is read from it.
    pub(crate) fn in_memory(&self) -> usize {
        self.in_memory
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.files.iter().any(|file| file.storage.is_remote())
    }

    pub(crate) fn is_repeatable(&self) -> bool {
        self.files.iter().all(|file| file.storage.is_repeatable())
    }

    pub fn schema(&self) -> Schema {
        Schema { folders: self.file_columns.folders(), hidden: self.file_columns.hidden(), ..Schema::new(&self.names, self.facts()) }
    }

    pub(crate) fn facts(&self) -> Facts {
        self.facts.clone()
    }

    /// A small table with some lines from many places of this one.
    pub(crate) async fn sample(&self) -> Result<LineTable> {
        let files = sample::lines(&self.files, self.density, &self.format).await?;
        let file_columns = self.file_columns.of_files(&names_of(&files));
        Ok(LineTable { files, format: self.format.clone(), names: vec![], file_columns, facts: self.facts.clone(), density: self.density, piece: self.piece, in_memory: 0 })
    }

    /// About how much of the files a query needs, given how many rows are enough.
    pub(crate) fn usual_size(&self, rows: usize) -> usize {
        self.density.bytes(rows)
    }

    /// The size of the pieces for a query, and whether to read one after the other.
    pub(crate) fn piece_size(&self, enough: Option<usize>) -> (usize, bool) {
        let few = enough.map(|rows| self.usual_size(rows)).filter(|bytes| *bytes <= FEW);
        few.map_or((self.piece, false), |bytes| (bytes.max(SMALLEST_PIECE).min(self.piece), true))
    }

    /// About how much memory a thread needs for these columns, apart from the piece itself.
    pub(crate) fn usual_memory(&self, columns: &[PipelineColumn], piece: usize) -> usize {
        stored_columns(columns).len() * batch::FIXED + piece
    }

    /// Whether a scan needs each of the files, going by their names.
    fn needed_files(&self, scan: &compiler::Scan) -> Vec<bool> {
        self.file_columns.needed_files(scan)
    }

    /// For the record of a statement: how much of it a scan reads, unless it ends early.
    pub(crate) fn reading(&self, scan: &compiler::Scan) -> String {
        let needed = self.needed_files(scan);
        let bytes: u64 = self.files.iter().zip(&needed).filter(|(_, needed)| **needed).map(|(file, _)| file.size).sum();
        let count = needed.iter().filter(|needed| **needed).count();
        format!("  reading {}{}: {} of {} files, {:.1} MB", self.files[0].storage.name(), if self.files.len() > 1 { " and others" } else { "" }, grouped(count), grouped(self.files.len()), bytes as f64 / 1e6)
    }

    /// Makes the pieces one at a time, because a large file can have many small ones, and often the first ones are enough.
    pub(crate) fn morsels(&self, scan: &compiler::Scan, piece: usize) -> impl Iterator<Item = (Morsel, Fetch)> + Send + use<> {
        let files: Vec<LineFile> = self.files.iter().map(|file| LineFile { storage: file.storage.clone(), size: file.size }).collect();
        let needed = self.needed_files(scan);
        let first = first_morsels(&files, &needed, piece);
        files.into_iter().zip(first).enumerate().filter(move |(number, _)| needed[*number]).flat_map(move |(number, (file, first))| {
            (0..file.pieces(piece)).map(move |i| {
                let start = i as u64 * piece as u64;
                let range = start..file.size.min(start + piece as u64);
                let fetch = Fetch { number: first + 2 * i, file: file.storage.clone(), ranges: vec![range], padding: LINES_SLACK, least: vec![] };
                (Morsel { file: number, piece: i, start }, fetch)
            })
        })
    }
}

/// What all threads need for a query.
pub struct Scan<'a> {
    table: &'a LineTable,
    plan: batch::ScanPlan<'a>,
    files: Vec<FileScan<'a>>,
    /// Pieces that nobody works on yet, but that were in the queue already.
    ready: Mutex<Vec<(Piece, Option<State>)>>,
    /// Memory for the marks of the next pieces.
    spare: Mutex<Vec<Marks>>,
    /// For files that have their own format, by their first line. Others may have the same one.
    adapted: Mutex<HashMap<Vec<u8>, Arc<Finders>>>,
}

struct FileScan<'a> {
    split: Split<'a>,
    /// The number of its first morsel.
    first: usize,
    /// If the file has its own format, what finds the fields there. This is set before anything else of the file is processed, but
    /// only if there are formats for single files.
    finders: OnceLock<std::result::Result<Option<Arc<Finders>>, (usize, String)>>,
}

impl<'a> Scan<'a> {
    pub fn new(table: &'a LineTable, piece: usize, scan: &compiler::Scan, kernels: &'a TextKernels<'a>) -> Self {
        let first = first_morsels(&table.files, &table.needed_files(scan), piece).into_iter();
        let files = table.files.iter().zip(first).map(|(file, first)| FileScan { split: Split::new(file.pieces(piece), kernels.memory), first, finders: OnceLock::new() }).collect();
        Scan { table, plan: batch::ScanPlan::new(table, scan, kernels), files, ready: Mutex::default(), spare: Mutex::default(), adapted: Mutex::default() }
    }

    /// Processes a piece, unless it has to wait for those before it. The thread that processes the last one of these also
    /// takes care of it, or any other one that isn't busy.
    pub fn run(&self, Morsel { file, piece, start }: Morsel, data: Fetched, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let piece = Piece { file, number: piece, start, data, marks: self.spare_marks() };
        let split = &self.files[file].split;
        let mut done = split.arrange(piece, &*self.table.format, &self.plan.columns, memory, |line| self.see_first_line(file, line))?.into_iter();
        let mut next = done.next();
        self.ready.lock().unwrap().extend(done.rev());
        while let Some((mut piece, state)) = next.take().or_else(|| self.ready.lock().unwrap().pop()) {
            if stop.is_stopped() {
                break;
            }
            self.run_piece(&mut piece, state, buffers, memory, sink, stop)?;
            self.spare.lock().unwrap().push(piece.marks);
        }
        Ok(())
    }

    fn spare_marks(&self) -> Marks {
        self.spare.lock().unwrap().pop().unwrap_or_default()
    }

    fn see_first_line(&self, file: usize, line: &[u8]) {
        self.files[file].finders.get_or_init(|| {
            if let Some(finders) = self.adapted.lock().unwrap().get(line) {
                return Ok(Some(finders.clone()));
            }
            let Some(format) = self.table.format.adapt(line, &self.plan.columns)? else { return Ok(None) };
            let finders = Arc::new(self.plan.finders_for(&*format));
            self.adapted.lock().unwrap().insert(line.to_vec(), finders.clone());
            Ok(Some(finders))
        });
    }

    fn finders(&self, file: usize) -> Result<&Finders> {
        match self.files[file].finders.get() {
            Some(Err((at, what))) => Err(self.error(file, *at as u64, what)),
            Some(Ok(Some(finders))) => Ok(finders),
            _ => Ok(&self.plan.finders),
        }
    }

    fn run_piece(&self, piece: &mut Piece, state: Option<State>, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let FileScan { split, first, .. } = &self.files[piece.file];
        let number = first + 2 * piece.number;
        // Later lines need it even less.
        if !stop.needs(number) {
            return Ok(());
        }
        let lines = self.table.format.lines(&piece.data.ranges[0], state.unwrap_or_default(), &mut piece.marks);
        for joined in split.join(piece, &lines)? {
            self.run_joined(piece.file, &joined, buffers, memory, sink, stop)?;
        }
        if lines.is_none() {
            // Everyone has to know that no line ends here.
            sink.start_morsel(number);
            sink.end_morsel();
        }
        let range = lines.unwrap_or(0..0);
        // Marks count from the start of the piece. Without them, there's no need for what comes before the first line.
        let from = if state.is_some() { 0 } else { range.start };
        let lines = Lines { bytes: &piece[from..range.end], start: range.start - from, marks: &piece.marks };
        self.run_lines(number + 1, piece.file, Ok(lines), piece.start + from as u64, buffers, memory, sink, stop)
    }

    /// Processes a joined line, without the part that isn't a row.
    fn run_joined(&self, file: usize, joined: &Joined, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let format = &*self.table.format;
        let mut marks = self.spare_marks();
        let mut start = joined.start;
        let mut find_row = || {
            let mut bytes = joined.bytes();
            if bytes.len() > u32::MAX as usize {
                return Err(self.error(file, joined.start, "this line has more than 4 GB"));
            }
            if joined.start == 0 {
                self.see_first_line(file, bytes);
                bytes = format.first_line(bytes).map_err(|broken| self.error(file, broken.at as u64, broken.what))?;
                start = (joined.bytes().len() - bytes.len()) as u64;
            }
            if !bytes.is_empty() {
                let before = marks.size();
                format.explore(bytes, &self.plan.columns, &mut marks);
                format.lines(bytes, State::default(), &mut marks);
                memory.add(marks.size() - before);
            }
            Ok(bytes)
        };
        let row = find_row().map(|bytes| Lines { bytes, start: 0, marks: &marks });
        self.run_lines(self.files[file].first + 2 * joined.ends_in, file, row, start, buffers, memory, sink, stop)?;
        self.spare.lock().unwrap().push(marks);
        Ok(())
    }

    /// Passes the rows in some lines to the sink, or the reason why there are none. `number` is the one of their morsel, and
    /// `start` the place of their bytes in the file.
    fn run_lines(&self, number: usize, file: usize, lines: Result<Lines>, start: u64, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        sink.start_morsel(number);
        let result = lines.and_then(|lines| {
            let mut batch = Batch::new(self, file, self.finders(file)?, lines, start, buffers, memory);
            while !stop.is_stopped()
                && stop.needs(number)
                && let Some(rows) = batch.next()?
            {
                if rows == 0 {
                    continue;
                }
                match unsafe { sink.batch(&mut batch, rows) } {
                    Err(Error::Line(_)) if rows > 1 && sink.ends_at_errors() => batch.repeat_carefully(),
                    result => result?,
                }
            }
            Ok(())
        });
        match result {
            Err(error @ Error::Line(_)) => sink.fail(error)?,
            result => result?,
        }
        sink.end_morsel();
        Ok(())
    }

    fn error(&self, file: usize, at: u64, what: impl std::fmt::Display) -> Error {
        Error::Line(Box::new(BrokenLine { file: self.table.files[file].storage.clone(), at, what: what.to_string() }))
    }
}
