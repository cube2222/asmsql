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
//!
//! Compressed files are decompressed on the way, in several threads if there are many files (`compressed.rs`).

mod batch;
mod blocks;
mod compressed;
mod csv;
mod json;
mod marks;
mod objects;
mod options;
mod reading;
mod sample;
mod search;
mod skipped;
mod split;

use crate::{
    Column, Error, Estimate, Facts, Result, Schema, Table, Zone,
    batch::{TextKernels, stored_columns},
    broken::{broken, catch, fail},
    decompress::{self, Decompressor},
    file_columns::{self, FileColumns, Folders, with_file},
    formats::{NewTable, TableFiles, TableFormat, TableOpener},
    limit::{Counted, ReadMemory},
    schedule::{BufferPool, Fetch, Fetched, Stop},
    sink::Sink,
    storage::Storage,
};
use extension::{BoxFuture, Detailed, FileFormat, GivenOption, Names, Opener, OpenFile, WrongOption};
pub use batch::Buffers;
use batch::{Batch, Finders};
use options::Given;
pub use compressed::{Pieces, Progress, Streams};
use compressed::{More, PieceStart};
use compiler::{Bytes, Converter, LINES_SLACK, NullsFn, PipelineColumn, ReadAs, grouped};
use marks::Marks;
pub use sample::MOST_FILES as FIRST_FILES;
use reading::Check;
use sample::Density;
use search::count;
use split::{After, Before, Joined, Piece, STATES, Split, State};
use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    ops::{Deref, Range},
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::Instant,
};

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

/// The smallest pieces of a compressed file. That's only for tests, because each of them takes some time on its own.
const SMALLEST_PART: usize = 50;

/// The largest compressed file that a single thread decompresses and goes through.
const LARGEST_WHOLE: usize = 8 << 20;

/// The most that comes out of a compressed file at once.
const LARGEST_CHUNK: usize = 16 << 20;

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
    /// What the format has found out about the piece that they're from.
    pub marks: &'a Marks,
    /// How many bytes of the piece come before them.
    pub before: usize,
    /// Where the first line starts. Only if there are [marks for all bytes](Format::marks_all), there are others before it.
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
    /// If the file is compressed, that's a place in what comes out of it from here on.
    from: Option<PieceStart>,
    what: String,
}

/// How much of a compressed file comes before something.
#[derive(Default)]
struct BreaksBefore {
    breaks: usize,
    bytes: u64,
}

impl BreaksBefore {
    /// Goes on as far as there's input, or up to this byte of the output. That one is returned, with all breaks before it. The outer result is missing if the file is broken.
    fn add(&mut self, decompressor: &mut Decompressor, until: u64) -> Option<Option<(usize, u64)>> {
        loop {
            let output = catch(|| Ok(decompressor.next(4 << 20))).ok()?;
            let left = until - self.bytes;
            if left <= output.len() as u64 {
                return Some(Some((self.breaks + count(&output[..left as usize], b'\n'), until)));
            }
            if output.is_empty() {
                return Some(None);
            }
            self.breaks += count(output, b'\n');
            self.bytes += output.len() as u64;
        }
    }
}

/// If only the pieces of a compressed file know their places in what comes out of it, the number of the piece comes before these bits.
const BITS_IN_PIECE: u32 = 36;

impl BrokenLine {
    /// This has to read everything before it again. That's not worth it for more than this much, which takes about a second.
    const MOST: u64 = 4 << 30;
    const MOST_REMOTE: u64 = 64 << 20;

    /// The error that also says which line it is, counted from 1.
    async fn with_number(self) -> extension::Error {
        if let Some(from) = self.from {
            let found = self.breaks_in_compressed(from).await;
            return extension::Error::Unreadable(found.map_or_else(|| self.to_string(), |(breaks, at)| in_line(&self.file.name(), self.file.before(), breaks, at, &self.what)));
        }
        let breaks = self.breaks_before().await;
        extension::Error::Unreadable(breaks.map_or_else(|| self.to_string(), |breaks| in_line(&self.file.name(), self.file.before(), breaks, self.at, &self.what)))
    }

    /// The same for a compressed file, together with its place.
    async fn breaks_in_compressed(&self, from: PieceStart) -> Option<(usize, u64)> {
        const STEP: u64 = 4 << 20;
        let (from, block) = match from {
            PieceStart::Frame(byte) => (byte, None),
            PieceStart::Block(bit) => (bit / 8, Some(bit % 8)),
            PieceStart::Unknown => return None,
        };
        if !self.file.is_repeatable() || self.file.is_remote() && from > Self::MOST_REMOTE {
            return None;
        }
        let size = self.file.size().await.ok()?;
        let mut decompressor = Decompressor::default();
        decompressor.start();
        let (mut before, mut start) = (BreaksBefore::default(), 0);
        // The place counts from the first output after this one.
        let mut first = (from == 0).then_some(0);
        while start < size && before.bytes <= Self::MOST {
            let is_block = first.is_none() && start == from;
            let end = if start < from { from.min(start + STEP) } else { size.min(start + STEP) };
            let read = self.file.read(vec![(start..end, vec![0; (end - start) as usize])]).await.ok()?;
            let bytes = &read[0][..(end - start) as usize];
            if is_block {
                // Up to there, and not further.
                decompressor.go_on_in(bytes, block, end == size);
                before.add(&mut decompressor, u64::MAX)?;
                first = Some(before.bytes);
                decompressor.go_on_in(&[], None, end == size);
            } else {
                decompressor.add(bytes, end == size);
            }
            if let Some(found) = before.add(&mut decompressor, first.map_or(u64::MAX, |first| first + self.at))? {
                return Some(found);
            }
            start = end;
            if start == from && block.is_none() {
                first = Some(before.bytes);
            }
        }
        None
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
/// `before` has the lines and bytes that come before all of that.
fn in_line(name: &str, (lines, bytes): (usize, u64), breaks: usize, at: u64, what: impl fmt::Display) -> String {
    format!("{name}, line {} (byte {}): {what}", lines + breaks + 1, bytes + at)
}

impl Detailed for BrokenLine {
    fn with_details(self: Box<Self>) -> BoxFuture<extension::Error> {
        Box::pin(self.with_number())
    }
}

impl fmt::Display for BrokenLine {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.from.is_some_and(|from| from != PieceStart::Frame(0)) {
            return write!(f, "{}: {}", self.file.name(), self.what);
        }
        write!(f, "{}, at byte {}: {}", self.file.name(), self.file.before().1 + self.at, self.what)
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
    /// Goes through a piece without knowing what comes before it, and returns what comes after it. `None` if a line break always ends a line, so
    /// that nothing has to wait. Anything that's useful later can be added to the marks, which may still have those of another piece. It can also give the piece a buffer of its
    /// own, and change it.
    fn explore(&self, piece: &mut Fetched, columns: &[usize], marks: &mut Marks, _pool: &Arc<BufferPool>) -> Option<After> {
        self.mark(&piece.ranges[0], columns, marks).map(After::new)
    }

    /// The same for some lines, if a line break doesn't always end one. Returns the state after them, for each one before them. `columns` has the numbers of those that the
    /// query needs.
    fn mark(&self, _lines: &[u8], _columns: &[usize], _marks: &mut Marks) -> Option<[State; STATES]> {
        None
    }

    /// Whether [`Self::mark`] has a mark for each byte, so that lines need everything that comes before them in their piece.
    fn marks_all(&self) -> bool {
        false
    }

    /// Makes lines of a piece, once it's known what comes before it. This is for formats that change it.
    fn separate(&self, _piece: &mut Fetched, _before: Before, _marks: &mut Marks, _pool: &Arc<BufferPool>) {}

    /// Why a file can't end where it does, given what comes before that. Also returns whether this is about the last line, and not only about what comes after it.
    fn missing(&self, _before: Before) -> Option<(&'static str, bool)> {
        None
    }

    /// From the end of the first line to the end of the last one, after their line breaks. `None` if no line ends in the piece.
    fn lines(&self, piece: &[u8], state: State, marks: &mut Marks) -> Option<Range<usize>>;

    /// What's left of the first line of a file: the end of it, or nothing if it only has the names of the columns.
    fn first_line<'a>(&self, line: &'a [u8]) -> Read<&'a [u8]>;

    /// Whether [`Self::adapt`] does anything.
    fn needs_first_line(&self) -> bool {
        false
    }

    /// The format of a single file, given its first line, if it has its columns in other places than most. Fails if one of those that
    /// the query needs isn't there, with the reason, and the place that it's about. `first` is the name of the first file.
    fn adapt(&self, _first_line: &[u8], _columns: &[usize], _first: &str) -> std::result::Result<Option<Box<dyn Format>>, (usize, String)> {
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
    fn convert_texts(&self, _column: usize, _lines: Lines, _places: &[u32], rows: &mut [u32], _texts: &mut [Bytes], _memory: &mut Unescaped) -> usize {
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

#[derive(Clone)]
pub struct LineFile {
    storage: Arc<dyn Storage>,
    size: u64,
}

impl LineFile {
    pub fn name(&self) -> String {
        self.storage.name()
    }
}

pub struct CsvFormat {
    pub options: LineOptions,
}

impl FileFormat for CsvFormat {
    fn names(&self) -> &'static Names {
        &options::CSV
    }

    /// Anything can be CSV.
    fn recognizes(&self, _: &[u8]) -> bool {
        true
    }

    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Given::new(options).map(|_| ())
    }
}

impl TableFormat for CsvFormat {
    fn opener(&self, table: &NewTable) -> Arc<dyn TableOpener> {
        let delimiter = table.uncompressed_path().ends_with(".tsv").then_some(b'\t');
        Arc::new(LineOpener::new(LineFormat::Csv { delimiter }, &self.options, table))
    }
}

pub struct JsonFormat {
    pub options: LineOptions,
}

impl FileFormat for JsonFormat {
    fn names(&self) -> &'static Names {
        &options::JSON
    }

    fn recognizes(&self, start: &[u8]) -> bool {
        matches!(start.trim_ascii_start(), [b'{' | b'[', ..])
    }

    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Given::new(options).map(|_| ())
    }
}

impl TableFormat for JsonFormat {
    fn opener(&self, table: &NewTable) -> Arc<dyn TableOpener> {
        Arc::new(LineOpener::new(LineFormat::Json, &self.options, table))
    }
}

/// Opens the files of a table, and makes that.
pub struct LineOpener {
    format: LineFormat,
    given: Given,
    options: LineOptions,
    /// The moments in the table are shown in this one.
    zone: Zone,
}

impl Opener for LineOpener {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<extension::Result<OpenFile>> {
        Box::pin(async move {
            let size = file.size().await.map_err(|source| Error::Io { name: file.name(), source })?;
            let LineFile { storage: file, size } = skipped::without_lines(LineFile { storage: file, size }, self.given.skip).await?;
            Ok(OpenFile { file, size, content: Arc::new(()), again: None })
        })
    }
}

impl LineOpener {
    pub fn new(format: LineFormat, options: &LineOptions, table: &NewTable) -> LineOpener {
        let given = Given { by_name: table.by_name, ..Given::new(table.options).expect("they were checked") };
        LineOpener { format, given, options: options.clone(), zone: table.zone }
    }
}

impl TableOpener for LineOpener {
    fn knows_columns(&self) -> bool {
        false
    }

    fn table(self: Arc<Self>, TableFiles { files, folders, like, .. }: TableFiles) -> BoxFuture<Result<Table>> {
        let files = files.into_iter().map(LineFile::from).collect();
        Box::pin(async move {
            match like.as_deref() {
                Some(Table::Lines(like)) => Ok(like.with_files(files, folders).into()),
                _ => Ok(LineTable::of_files(files, folders, self.format, &self.options, &self.given, self.zone).await?.into()),
            }
        })
    }
}

impl From<OpenFile> for LineFile {
    fn from(OpenFile { file, size, .. }: OpenFile) -> Self {
        LineFile { storage: file, size }
    }
}

/// One or more files with the same columns.
pub struct LineTable {
    files: Vec<LineFile>,
    /// The name of the one that says what the columns are.
    first: Arc<str>,
    format: Arc<dyn Format>,
    names: Vec<String>,
    /// The number of the column with the name of the file.
    file_columns: FileColumns,
    facts: Facts,
    density: Density,
    /// See [`facts_of`].
    shortest: usize,
    piece: usize,
    /// How much memory the sample takes.
    in_memory: usize,
    /// If the files are compressed, about how many bytes a single one stands for.
    ratio: Option<f64>,
    /// Whether files with JSON don't have an object in each line, see `objects.rs`.
    are_apart: bool,
    /// What the query makes of some columns, see [`Schema::read_as`].
    read_as: BTreeMap<usize, ReadAs>,
    /// If rows with a value that doesn't fit are left out: when that is, for each column.
    checks: Option<Arc<[Option<Check>]>>,
    /// The columns without any value in the sample.
    uncertain: Vec<String>,
    /// Whether a number with a fraction doesn't fit into a column of whole numbers. Otherwise, it's rounded.
    is_exact: bool,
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
    more: More,
}

/// The number of the first morsel of each file, in the order of the table. The first one of all has this number.
fn first_morsels(files: &[LineFile], needed: &[bool], pieces: Pieces, first: usize) -> Vec<usize> {
    let next = |next: &mut usize, (file, needed): (&LineFile, &bool)| {
        let first = *next;
        *next += if *needed { 2 * pieces.count(file.size) + 1 } else { 0 };
        Some(first)
    };
    files.iter().zip(needed).scan(first, next).collect()
}

fn names_of(files: &[LineFile]) -> Vec<String> {
    files.iter().map(|file| file.storage.name()).collect()
}

/// What's known about the rows of some files, given their columns. `shortest` is how many bytes a line takes at least.
fn facts_of(files: &[LineFile], columns: impl Iterator<Item = Column>, density: Density, ratio: Option<f64>, shortest: usize) -> Facts {
    // How much comes out of a compressed file at most.
    let most = |file: &LineFile| if ratio.is_some() { (file.size as usize).saturating_mul(decompress::Kind::most(&file.storage.name())) } else { file.size as usize };
    // The last line doesn't need a line break.
    let most_rows = files.iter().fold(0usize, |rows, file| rows.saturating_add(most(file).saturating_add(1) / shortest));
    let size = files.iter().map(|file| file.size as usize).sum::<usize>() as f64 * ratio.unwrap_or(1.0);
    let estimated_rows = Estimate(density.rows(size as usize).min(most_rows));
    // Hardly any file comes close to that. With so many rows, some plans wouldn't be possible, so there's another limit, see [`Scan::count_rows`].
    let most_rows = if ratio.is_some() { most_rows.min(estimated_rows.0.saturating_mul(1000).max(u32::MAX as usize)) } else { most_rows };
    Facts { most_rows, estimated_rows, columns: columns.chain([file_columns::row_numbers(files.len(), files.last().map_or(0, most))]).collect() }
}

impl LineTable {
    pub(crate) fn files(&self) -> impl Iterator<Item = &dyn Storage> {
        self.files.iter().map(|file| &*file.storage)
    }

    /// With their rows in this order. There has to be at least one. `given` is what a query says about them.
    pub(crate) async fn of_files(mut files: Vec<LineFile>, folders: Option<Folders>, format: LineFormat, options: &LineOptions, given: &Given, zone: Zone) -> Result<Self> {
        let is_remote = files.iter().any(|file| file.storage.is_remote());
        let is_compressed = files.iter().any(|file| decompress::is_compressed(&file.storage.name()));
        let mut sample = sample::read(&mut files, given.sample.unwrap_or(options.sample), given.by_name, is_compressed, format == LineFormat::Json).await?;
        let mut are_apart = sample.iter().any(|sample| sample.are_apart());
        let ratio = sample::ratio(&sample);
        let (format, columns, shortest): (Arc<dyn Format>, _, _) = match format {
            LineFormat::Json => {
                let separate = |samples: &mut Vec<sample::Sample>| samples.iter_mut().filter(|sample| !sample.are_apart()).for_each(|sample| *sample = sample.apart());
                if are_apart {
                    separate(&mut sample);
                }
                let made = match json::Json::new(&sample, are_apart, given, zone) {
                    // Maybe only the first object has a line of its own.
                    Err(error) if !are_apart => {
                        separate(&mut sample);
                        are_apart = true;
                        json::Json::new(&sample, true, given, zone).map_err(|_| error)
                    }
                    made => made,
                };
                let (json, columns) = made?;
                // Between two objects, there can be nothing at all.
                (Arc::new(json), columns, if are_apart { json::SHORTEST_LINE - 1 } else { json::SHORTEST_LINE })
            }
            LineFormat::Csv { delimiter } => {
                let given = Given { delimiter: given.delimiter.or(delimiter), ..given.clone() };
                let (csv, columns) = csv::Csv::new(&sample, files.len(), &given, zone)?;
                (Arc::new(csv), columns, csv::SHORTEST_LINE)
            }
        };
        let density = Density::new(&sample);
        let checks = given.ignores_errors.then(|| columns.iter().map(|(name, reading)| reading.check(name, &given.nulls)).collect::<Result<_>>()).transpose()?;
        let uncertain = columns.iter().filter(|(_, reading)| !reading.is_certain).map(|(name, _)| name.clone()).collect();
        let read_as = columns.iter().enumerate().filter_map(|(number, (_, reading))| Some((number, reading.read_as.clone()?))).collect();
        let (names, columns): (Vec<String>, Vec<Column>) = columns.into_iter().map(|(name, reading)| (name, Column::any(reading.stored, true))).unzip();
        let file_columns = FileColumns::new(names.len(), names.iter().map(|name| &name[..]), &[], folders, &names_of(&files));
        let facts = facts_of(&files, columns.into_iter().chain(file_columns.facts()), density, ratio, shortest);
        let piece = if is_remote { options.remote_piece } else { options.piece };
        let in_memory = sample.iter().map(|sample| sample.bytes().len()).sum();
        Ok(LineTable { first: files[0].name().into(), files, format, names, file_columns, facts, density, shortest, piece: piece.clamp(1, 1 << 30), in_memory, ratio, are_apart, read_as, checks, uncertain, is_exact: false })
    }

    /// A table with other files that are probably like these. They can also have other folders.
    pub(crate) fn with_files(&self, files: Vec<LineFile>, folders: Option<Folders>) -> LineTable {
        let names = names_of(&files);
        let file_columns = match folders {
            None => self.file_columns.of_files(&names),
            folders => FileColumns::new(self.names.len(), self.names.iter().map(|name| &name[..]), &[], folders, &names),
        };
        let columns = self.facts.columns[..self.names.len()].iter().copied().chain(file_columns.facts());
        let facts = facts_of(&files, columns, self.density, self.ratio, self.shortest);
        LineTable { file_columns, files, first: self.first.clone(), format: self.format.clone(), names: self.names.clone(), facts, read_as: self.read_as.clone(), checks: self.checks.clone(), uncertain: self.uncertain.clone(), ..*self }
    }

    /// The same if all of its files say together what the columns are, but only some of them have been asked. Then more values mean that it needs the others.
    pub(crate) fn of_first_files(self) -> LineTable {
        LineTable { is_exact: true, ..self }
    }

    /// The names of the columns whose types other files can only make larger.
    pub(crate) fn certain_names(&self) -> Vec<String> {
        let of_files = self.file_columns.folders().into_iter().chain(self.file_columns.hidden());
        self.names.iter().filter(|name| !self.uncertain.contains(name)).cloned().chain(of_files).collect()
    }

    pub(crate) fn line_files(&self) -> impl Iterator<Item = &LineFile> {
        self.files.iter()
    }

    pub(crate) fn is_folder(&self, column: usize) -> bool {
        self.file_columns.is_folder(column)
    }

    pub(crate) fn folders(&self) -> Folders {
        self.file_columns.all_folders()
    }

    /// See [`file_columns::first_number`].
    pub(crate) fn numbers_rows(&self, column: usize) -> bool {
        self.file_columns.has(column) && self.file_columns.numbers_rows(column)
    }

    /// How many numbers the morsels of a scan have, and how many of these are read from the files.
    pub(crate) fn count_morsels(&self, scan: &compiler::Scan, pieces: Pieces) -> (usize, usize) {
        let counts = self.files.iter().zip(self.needed_files(scan)).filter(|(_, needed)| *needed).map(|(file, _)| pieces.count(file.size));
        counts.fold((0, 0), |(numbers, read), count| (numbers + 2 * count + 1, read + count))
    }

    /// How much room one of these pieces takes in memory at most.
    pub(crate) fn usual_bytes(&self, pieces: Pieces) -> usize {
        pieces.size.max(if self.ratio.is_some() { pieces.whole } else { 0 }) + LINES_SLACK + if self.ratio.is_some() { pieces.size + 2 * pieces.chunk } else { 0 }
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
        Schema { folders: self.file_columns.folders(), hidden: self.file_columns.hidden(), numbers_rows: true, read_as: self.read_as.clone(), ..Schema::new(&self.names, self.facts()) }
    }

    pub(crate) fn facts(&self) -> Facts {
        self.facts.clone()
    }

    /// A small table with some lines from many places of this one.
    pub(crate) async fn sample(&self) -> Result<LineTable> {
        let files = sample::lines(&self.files, self.density, &self.format, self.ratio.is_some(), self.are_apart).await?;
        let file_columns = self.file_columns.of_files(&names_of(&files));
        Ok(LineTable { files, first: self.first.clone(), format: self.format.clone(), names: self.names.clone(), file_columns, facts: self.facts.clone(), density: self.density, shortest: self.shortest, piece: self.piece, in_memory: 0, ratio: None, are_apart: self.are_apart, read_as: BTreeMap::new(), checks: self.checks.clone(), uncertain: vec![], is_exact: self.is_exact })
    }

    /// About how much of the files a query needs, given how many rows are enough.
    pub(crate) fn usual_size(&self, rows: usize) -> usize {
        self.density.bytes(rows)
    }

    /// The pieces for a query with this many threads, and whether to read one after the other.
    pub(crate) fn pieces(&self, enough: Option<usize>, threads: usize) -> (Pieces, bool) {
        let few = enough.map(|rows| self.usual_size(rows)).filter(|bytes| *bytes <= FEW);
        let (size, in_order) = few.map_or((self.piece, false), |bytes| (bytes.max(SMALLEST_PIECE).min(self.piece), true));
        let Some(ratio) = self.ratio else { return (Pieces { size, whole: 0, chunk: size }, in_order) };
        // Other threads can take other files, as long as none of them takes much longer than the rest.
        let all = self.files.iter().map(|file| file.size as usize).sum::<usize>();
        let of_file = |size: usize| ((size as f64 / ratio) as usize).max(SMALLEST_PART);
        let whole = |size: usize| if in_order { of_file(size) } else { (all / (4 * threads)).min(LARGEST_WHOLE).max(of_file(size)) };
        // If several threads share a file, each piece takes some time on its own. So with enough of them for all threads, they're larger.
        let large = self.files.iter().filter(|file| file.size as usize > whole(size)).count();
        let size = if !in_order && large > 0 && 2 * large < threads { ((all as f64 * ratio) as usize / (8 * threads)).clamp(size, 4 * size) } else { size };
        let (of_file, whole) = (of_file(size), whole(size));
        (Pieces { size: of_file, whole, chunk: (2 * size).min(LARGEST_CHUNK) }, in_order)
    }

    /// About how much memory a thread needs for these columns, apart from the piece itself.
    pub(crate) fn usual_memory(&self, columns: &[PipelineColumn], pieces: Pieces) -> usize {
        let for_decompressing = if self.ratio.is_some() { 3 * pieces.chunk } else { 0 };
        // They're copied, with some marks for each block.
        let for_objects = if self.are_apart { 2 * pieces.size } else { 0 };
        stored_columns(columns).len() * batch::FIXED + pieces.size + for_decompressing + for_objects
    }

    /// Whether a scan only needs a single piece.
    pub(crate) fn has_one_piece(&self, scan: &compiler::Scan) -> bool {
        let (pieces, _) = self.pieces(None, 1);
        self.files.iter().zip(self.needed_files(scan)).filter(|(_, needed)| *needed).map(|(file, _)| pieces.count(file.size)).sum::<usize>() <= 1
    }

    /// The files that need a thread of their own for decompressing them.
    pub(crate) fn streams(&self, scan: &compiler::Scan, pieces: Pieces) -> Vec<usize> {
        if self.ratio.is_none() {
            return vec![];
        }
        let is_one = |(number, needed): (usize, bool)| (needed && pieces.count(self.files[number].size) > 1).then_some(number);
        self.needed_files(scan).into_iter().enumerate().filter_map(is_one).collect()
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

    /// Makes the pieces one at a time, because a large file can have many small ones, and often the first ones are enough. Those of [streams](Self::streams) aren't there.
    /// `first` is the number of the first one.
    pub(crate) fn morsels(&self, scan: &compiler::Scan, pieces: Pieces, first: usize) -> impl Iterator<Item = (Morsel, Fetch)> + Send + use<> {
        let files: Vec<LineFile> = self.files.iter().map(|file| LineFile { storage: file.storage.clone(), size: file.size }).collect();
        let needed = self.needed_files(scan);
        let first = first_morsels(&files, &needed, pieces, first);
        let is_compressed = self.ratio.is_some();
        files.into_iter().zip(first).enumerate().filter(move |(number, _)| needed[*number]).flat_map(move |(number, (file, first))| {
            let count = pieces.count(file.size);
            (0..if is_compressed && count > 1 { 0 } else { count }).map(move |i| {
                let start = i as u64 * pieces.size as u64;
                let range = if is_compressed { 0..file.size } else { start..file.size.min(start + pieces.size as u64) };
                let fetch = Fetch { number: first + 2 * i, file: file.storage.clone(), ranges: vec![range], padding: LINES_SLACK, least: vec![] };
                (Morsel { file: number, piece: i, start, more: if is_compressed { More::Compressed(pieces.chunk) } else { More::Nothing } }, fetch)
            })
        })
    }
}

/// Something that somebody else has, or that nobody else needs.
pub enum OwnOr<'a, T> {
    Own(Box<T>),
    Of(&'a T),
}

impl<T> Deref for OwnOr<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        match self {
            OwnOr::Own(own) => own,
            OwnOr::Of(other) => other,
        }
    }
}

/// The first line of all that can't be read, and the number of its morsel. Other threads may find another one sooner.
#[derive(Default)]
pub struct Failure(Mutex<Option<(usize, Error)>>);

impl Failure {
    /// Then nobody needs what comes later, but what's before that can still have another one.
    fn note(&self, morsel: usize, error: Error, stop: &Stop) {
        let mut first = self.0.lock().unwrap();
        if first.as_ref().is_none_or(|(earlier, _)| morsel < *earlier) {
            *first = Some((morsel, error));
        }
        stop.end_before(morsel);
    }

    pub fn take(&self) -> Option<Error> {
        self.0.lock().unwrap().take().map(|(_, error)| error)
    }
}

/// What all threads need for a query.
pub struct Scan<'a> {
    table: OwnOr<'a, LineTable>,
    pieces: Pieces,
    plan: batch::ScanPlan<'a>,
    files: Vec<FileScan<'a>>,
    pool: &'a Arc<BufferPool>,
    /// See [`Self::count_rows`], and [`Self::with_limit`].
    rows: AtomicUsize,
    limit: Option<(&'a AtomicUsize, usize)>,
    failure: &'a Failure,
    /// Pieces that nobody works on yet, but that were in the queue already.
    ready: Mutex<Vec<(Piece, Option<Before>)>>,
    /// Memory for the marks of the next pieces.
    spare: Mutex<Vec<Marks>>,
    /// For files that have their own format, by their first line. Others may have the same one.
    adapted: Mutex<HashMap<Vec<u8>, Arc<Finders>>>,
}

struct FileScan<'a> {
    split: Split<'a>,
    /// The number of its first morsel.
    first: usize,
    /// Where each piece starts, if a file isn't decompressed from start to end.
    starts: Mutex<Vec<PieceStart>>,
    /// If the file has its own format, what finds the fields there. This is set before anything else of the file is processed, but
    /// only if there are formats for single files.
    finders: OnceLock<std::result::Result<Option<Arc<Finders>>, (usize, String)>>,
}

impl<'a> Scan<'a> {
    /// `first` is the number of the first morsel.
    pub fn new(table: OwnOr<'a, LineTable>, pieces: Pieces, first: usize, scan: &compiler::Scan, kernels: &'a TextKernels<'a>, pool: &'a Arc<BufferPool>, failure: &'a Failure) -> Self {
        let first = first_morsels(&table.files, &table.needed_files(scan), pieces, first).into_iter();
        let file = |(file, first): (&LineFile, usize)| FileScan { split: Split::new(pieces.count(file.size), table.format.needs_first_line(), kernels.memory), first, starts: Mutex::default(), finders: OnceLock::new() };
        let files = table.files.iter().zip(first).map(file).collect();
        Scan { pieces, plan: batch::ScanPlan::new(&table, scan, kernels), table, files, pool, rows: AtomicUsize::new(0), limit: None, failure, ready: Mutex::default(), spare: Mutex::default(), adapted: Mutex::default() }
    }

    /// Processes a piece, unless it has to wait for those before it. The thread that processes the last one of these also
    /// takes care of it, or any other one that isn't busy.
    pub fn run(&self, morsel: Morsel, data: Fetched, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<()> {
        with_file(self.plan.kernels, &self.table.file_columns, morsel.file, sink, |sink| self.run_morsel(morsel, data, buffers, memory, sink, stop))
    }

    fn run_morsel(&self, Morsel { file, piece, start, more }: Morsel, data: Fetched, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<()> {
        let FileScan { split, first, .. } = &self.files[file];
        if !stop.needs(first + 2 * piece) {
            // Neither are those after it.
            split.abandon();
            return Ok(());
        }
        let is_needed = || !stop.is_stopped() && stop.needs(first + 2 * piece);
        let links = more.links();
        let Some((data, more)) = more.start(data, self, file, &mut buffers.decompressing, memory, &is_needed)? else {
            split.abandon();
            return Ok(());
        };
        let now = Instant::now();
        let piece = Piece { file, number: piece, start, data, marks: self.spare_marks(), after: None, more };
        let mut done = split.arrange(piece, &*self.table.format, &self.plan.columns, self.pool, memory, |line| self.see_first_line(file, line))?.into_iter();
        let mut next = done.next();
        self.ready.lock().unwrap().extend(done.rev());
        while let Some((mut piece, before)) = next.take().or_else(|| self.ready.lock().unwrap().pop()) {
            if stop.is_stopped() {
                break;
            }
            // It can be from another one than the morsel.
            sink.start_file(piece.file);
            if let More::Nothing = piece.more { self.run_piece(&mut piece, before, buffers, memory, sink, stop)? } else {
                let others = self.run_chunks(&mut piece, before, buffers, memory, sink, stop)?;
                self.ready.lock().unwrap().extend(others.into_iter().rev());
            }
            self.spare.lock().unwrap().push(piece.marks);
        }
        if let Some(links) = links {
            links.count_lines(now.elapsed());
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
            let Some(format) = self.table.format.adapt(line, &self.plan.columns, &self.table.first)? else { return Ok(None) };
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

    fn run_piece(&self, piece: &mut Piece, before: Option<Before>, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<()> {
        let FileScan { split, first, .. } = &self.files[piece.file];
        let number = first + 2 * piece.number;
        // Later lines need it even less.
        if !stop.needs(number) {
            return Ok(());
        }
        if let Some(before) = before {
            self.table.format.separate(&mut piece.data, before, &mut piece.marks, self.pool);
        }
        let lines = self.table.format.lines(&piece.data.ranges[0], before.unwrap_or_default().state, &mut piece.marks);
        for joined in split.join(piece, &lines)? {
            self.run_joined(piece.file, &joined, buffers, memory, sink, stop)?;
        }
        if lines.is_none() {
            // Everyone has to know that no line ends here.
            sink.start_morsel(number);
            sink.end_morsel();
        }
        let range = lines.unwrap_or(0..0);
        let from = if self.table.format.marks_all() { 0 } else { range.start };
        let lines = Lines { bytes: &piece[from..range.end], start: range.start - from, before: from, marks: &piece.marks };
        self.run_lines(number + 1, piece.file, Ok(lines), piece.start, buffers, memory, sink, stop)
    }

    /// The same if the bytes of the piece come in several chunks. Returns pieces that had to wait for this one.
    ///
    /// ```text
    /// chunk 0                chunk 1                chunk 2
    /// ...⏎line⏎line⏎li       ne⏎line⏎line⏎lin       e⏎line⏎li...
    /// └─┘└─────────────────────────────────────────────────┘└──┘   the lines in the middle are one morsel, like those of any other piece
    /// ```
    fn run_chunks(&self, piece: &mut Piece, before: Option<Before>, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<Vec<(Piece, Option<Before>)>> {
        let (file, format) = (piece.file, &*self.table.format);
        let FileScan { split, first, .. } = &self.files[file];
        let number = first + 2 * piece.number;
        // A line that isn't complete, and whether another one has ended in this piece.
        let (mut open, mut has_line, mut is_first) = (split.part(piece.start), false, true);
        let (mut start, mut state) = (piece.start, before);
        loop {
            if stop.is_stopped() || !stop.needs(number) {
                split.abandon();
                return Ok(vec![]);
            }
            if let Some(before) = state {
                format.separate(&mut piece.data, before, &mut piece.marks, self.pool);
            }
            let bytes = &piece.data.ranges[0];
            let lines = format.lines(bytes, state.unwrap_or_default().state, &mut piece.marks);
            let has_end = lines.is_some();
            let Range { start: from, end: to } = lines.unwrap_or(bytes.len()..bytes.len());
            open.add(&bytes[..from])?;
            // Whoever found out what comes before it has already seen the first chunk.
            if state.is_some() && !has_line && !is_first {
                split.go_on_with_first_line(&bytes[..from], has_end, |line| self.see_first_line(file, line))?;
            }
            if has_end {
                let line = std::mem::replace(&mut open, split.part(start + piece.marks.place(to)));
                open.add(&bytes[to..])?;
                let mut is_fine = true;
                if has_line {
                    let line = split.line_of(line, piece.number)?;
                    is_fine = self.run_row(file, number + 1, &line, buffers, memory, sink, stop)?;
                } else {
                    if let Some(joined) = split.end_line(piece.number, line)? {
                        self.run_joined(file, &joined, buffers, memory, sink, stop)?;
                    }
                    sink.start_morsel(number + 1);
                    has_line = true;
                }
                let before = if format.marks_all() { 0 } else { from };
                let lines = Lines { bytes: &bytes[before..to], start: from - before, before, marks: &piece.marks };
                if !is_fine || !self.run_batches(number + 1, file, Ok(lines), start, buffers, memory, sink, stop)? {
                    // Nobody needs what comes after a line that fails.
                    sink.end_morsel();
                    split.abandon();
                    return Ok(vec![]);
                }
            }
            is_first = false;
            state = state.map(|before| piece.after.expect("there are states").of(before));
            start += piece.marks.place(bytes.len());
            let Some(next) = piece.more.next(self, file, &mut buffers.decompressing, memory)? else { break };
            piece.data = next;
            let before = piece.marks.size();
            piece.after = format.explore(&mut piece.data, &self.plan.columns, &mut piece.marks, self.pool);
            memory.add(piece.marks.size().saturating_sub(before));
        }
        let joined = if has_line {
            sink.end_morsel();
            split.start_line(piece.number, open)?
        } else {
            for number in [number, number + 1] {
                sink.start_morsel(number);
                sink.end_morsel();
            }
            split.middle_of_line(piece.number, open)?
        };
        let others = state.map_or(Ok(vec![]), |before| split.close(before, format, |line| self.see_first_line(file, line)))?;
        if let Some(joined) = joined {
            self.run_joined(file, &joined, buffers, memory, sink, stop)?;
        }
        Ok(others)
    }

    /// Processes a joined line, without the part that isn't a row.
    fn run_joined(&self, file: usize, joined: &Joined, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<()> {
        let number = self.files[file].first + 2 * joined.ends_in;
        sink.start_morsel(number);
        self.run_row(file, number, joined, buffers, memory, sink, stop)?;
        sink.end_morsel();
        Ok(())
    }

    /// The same within a morsel. Returns whether there was no error.
    fn run_row(&self, file: usize, number: usize, joined: &Joined, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<bool> {
        let format = &*self.table.format;
        let mut marks = self.spare_marks();
        let mut start = joined.start;
        let mut find_row = || {
            let mut bytes = joined.bytes();
            if bytes.len() > u32::MAX as usize {
                return Err(self.error(file, joined.start, "this line has more than 4 GB"));
            }
            if joined.ends_in == self.pieces.count(self.table.files[file].size)
                && let Some((what, is_about_line)) = format.missing(self.files[file].split.end())
            {
                let at = if is_about_line { bytes.len() - bytes.trim_ascii_start().len() } else { bytes.trim_ascii_end().len() };
                return Err(self.error(file, joined.start + at as u64, what));
            }
            if joined.is_first {
                self.see_first_line(file, bytes);
                bytes = format.first_line(bytes).map_err(|broken| self.error(file, broken.at as u64, broken.what))?;
                start = (joined.bytes().len() - bytes.len()) as u64;
            }
            if !bytes.is_empty() {
                let before = marks.size();
                format.mark(bytes, &self.plan.columns, &mut marks);
                format.lines(bytes, State::default(), &mut marks);
                memory.add(marks.size() - before);
            }
            Ok(bytes)
        };
        let row = find_row().map(|bytes| Lines { bytes, start: 0, before: 0, marks: &marks });
        let is_fine = self.run_batches(number, file, row, start, buffers, memory, sink, stop)?;
        self.spare.lock().unwrap().push(marks);
        Ok(is_fine)
    }

    /// Passes the rows in some lines to the sink, or the reason why there are none. `number` is the one of their morsel, and
    /// `start` the place of their piece in the file.
    fn run_lines(&self, number: usize, file: usize, lines: Result<Lines>, start: u64, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<()> {
        sink.start_morsel(number);
        self.run_batches(number, file, lines, start, buffers, memory, sink, stop)?;
        sink.end_morsel();
        Ok(())
    }

    /// The same within a morsel. Returns whether there was no error.
    fn run_batches(&self, number: usize, file: usize, lines: Result<Lines>, start: u64, buffers: &mut Buffers, memory: &ReadMemory, sink: &mut dyn Sink, stop: &Stop) -> Result<bool> {
        let result = lines.and_then(|lines| {
            let mut batch = Batch::new(self, file, self.finders(file)?, lines, start, buffers, memory);
            while !stop.is_stopped()
                && stop.needs(number)
                && let Some(rows) = batch.next()?
            {
                if rows == 0 {
                    continue;
                }
                self.count_rows(rows);
                match unsafe { sink.batch(&mut batch, rows) } {
                    Err(Error::Detailed(_)) if rows > 1 && sink.ends_at_errors() => batch.repeat_carefully(),
                    result => result?,
                }
            }
            Ok(())
        });
        match result {
            Err(error @ Error::Detailed(_)) => {
                if let Err(error) = sink.fail(error) {
                    self.failure.note(number, error, stop);
                }
                Ok(false)
            }
            result => result.map(|()| true),
        }
    }

    /// If the files are compressed, nobody knows how many rows they have at most. But everything else relies on that, so it's an error if there are far more than expected.
    fn count_rows(&self, rows: usize) {
        if self.table.ratio.is_some() && self.rows.fetch_add(rows, Relaxed) + rows > self.table.facts.most_rows {
            broken("the compressed files have over a thousand times as many rows as their start suggests");
        }
        if let Some((all, most)) = self.limit
            && all.fetch_add(rows, Relaxed) + rows > most
        {
            fail(Error::NeedsAllFiles);
        }
    }

    /// If this is only a part of a table: how many rows all of them had so far, and for how many the query was planned.
    pub fn with_limit(self, rows: &'a AtomicUsize, most: usize) -> Self {
        Scan { limit: Some((rows, most)), ..self }
    }

    fn error(&self, file: usize, at: u64, what: impl std::fmt::Display) -> Error {
        let from = self.table.ratio.map(|_| self.files[file].starts.lock().unwrap().get((at >> BITS_IN_PIECE) as usize).copied());
        let (at, from) = match from {
            None => (at, None),
            Some(None) => (at, Some(PieceStart::Frame(0))),
            Some(from) => (at & ((1 << BITS_IN_PIECE) - 1), from),
        };
        Error::Detailed(Box::new(BrokenLine { file: self.table.files[file].storage.clone(), at, from, what: what.to_string() }))
    }
}
