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
//! The kernels for converting are in the compiler. What's different between the two formats is behind the traits [`Format`]
//! and [`Finder`], in `json.rs` and `csv.rs`. The names and types of columns come from a sample (`sample.rs`).

mod batch;
mod csv;
mod json;
mod sample;
mod search;
mod split;

use crate::{
    Column, Error, Result, Schema,
    batch::TextKernels,
    bound::Start,
    schedule::{Fetch, Fetched, Stop},
    sink::Sink,
    storage::Storage,
};
use batch::Batch;
pub use batch::Buffers;
use compiler::{Converter, LINES_SLACK, Pipelines};
use sample::Density;
use split::{Joined, Piece, STATES, Shape, Split, State};
use std::sync::{Arc, Mutex};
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
    /// Values with something between them.
    Csv { delimiter: u8 },
}

/// Some whole lines. Each of them ends with a line break, and [`LINES_SLACK`] more bytes can be read after the last one.
#[derive(Clone, Copy, Debug)]
pub struct Lines<'a> {
    pub bytes: &'a [u8],
    /// Whether there could be quotes, if the format cares about that.
    pub has_quotes: bool,
}

/// Where things are in the lines of a batch, as distances from the start of [`Lines::bytes`]. If a line doesn't have a field,
/// the place of that is its line break.
#[derive(Default)]
pub struct Found {
    /// Where each line starts. Lines that aren't rows are left out.
    pub starts: Vec<u32>,
    /// For each field that the query needs, where its value starts in each line. They have room for a whole batch.
    pub places: Vec<Vec<u32>>,
}

/// Something in a file that can't be read, and where it is, as a distance from the start of [`Lines::bytes`].
#[derive(Debug)]
pub struct Broken {
    pub at: usize,
    pub what: &'static str,
}

type Read<T> = std::result::Result<T, Broken>;

/// What a format has to provide. It's made from a sample, and knows the columns of the table.
pub trait Format: Send + Sync {
    /// Whether someone who starts to read in the middle of a file can't tell where lines end.
    fn has_states(&self) -> bool;

    /// Finds the first and the last line that end in a piece.
    fn shape(&self, piece: &[u8], state: State) -> Shape;

    /// The same for every state in which the piece could start.
    fn shapes(&self, piece: &[u8]) -> [Shape; STATES] {
        std::array::from_fn(|state| self.shape(piece, State(state as u8)))
    }

    /// What's left of the first line of a file: the end of it, or nothing if it only has the names of the columns.
    fn first_line<'a>(&self, line: &'a [u8]) -> Read<&'a [u8]>;

    /// Finds some fields in every line. Each one is given by its number in [`Found::places`], and by that of its column.
    fn finder(&self, fields: &[(usize, usize)]) -> Box<dyn Finder>;

    /// The kernel for a column, and what can come after its values, see [`Fields::ends`](compiler::Fields::ends). Without a
    /// kernel, [`Format::value`] gets all of them.
    fn converter(&self, column: usize) -> (Option<Converter>, &[u8; 256]);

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

    /// Adds a string. `write` gets the free memory, and returns how many bytes it used.
    pub fn add(&mut self, write: impl FnOnce(&mut [u8]) -> usize) -> &[u8] {
        if self.used == 0 {
            self.bytes.resize(self.bytes.len().max(self.most + LINES_SLACK), 0);
        }
        let len = write(&mut self.bytes[self.used..self.most]);
        self.used += len;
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
    format: Box<dyn Format>,
    columns: Vec<Column>,
    /// See [`Schema::most_rows`].
    most_rows: usize,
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
fn first_morsels(files: &[LineFile], piece: usize) -> Vec<usize> {
    let first = |next: &mut usize, file: &LineFile| {
        let first = *next;
        *next += 2 * file.pieces(piece) + 1;
        Some(first)
    };
    files.iter().scan(0, first).collect()
}

impl LineTable {
    /// Opens files while others are still being searched for. They are sorted by their names, or stay in the order in which
    /// they were found.
    pub(crate) async fn open(mut found: UnboundedReceiver<Arc<dyn Storage>>, by_name: bool, format: LineFormat, options: &LineOptions) -> Result<Self> {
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
        let (format, columns, shortest): (Box<dyn Format>, _, _) = match format {
            LineFormat::Json => {
                let (json, columns) = json::Json::new(&sample)?;
                (Box::new(json), columns, json::SHORTEST_LINE)
            }
            LineFormat::Csv { delimiter } => {
                let (csv, columns) = csv::Csv::new(&sample, delimiter)?;
                (Box::new(csv), columns, csv::SHORTEST_LINE)
            }
        };
        // The last line doesn't need a line break.
        let most_rows = files.iter().map(|file| (file.size as usize + 1) / shortest).sum();
        let columns = columns.into_iter().map(|(name, ty)| Column::new(name, ty, true)).collect();
        let piece = if is_remote { options.remote_piece } else { options.piece };
        let in_memory = sample.iter().map(|sample| sample.bytes().len()).sum();
        Ok(LineTable { files, format, columns, most_rows, density: Density::new(&sample), piece: piece.clamp(1, 1 << 30), in_memory })
    }

    /// How much memory the table takes while nothing is read from it.
    pub(crate) fn in_memory(&self) -> usize {
        self.in_memory
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.files.iter().any(|file| file.storage.is_remote())
    }

    pub fn schema(&self) -> Schema {
        let size = self.files.iter().map(|file| file.size as usize).sum();
        let estimated_rows = self.density.rows(size).min(self.most_rows);
        Schema { most_rows: self.most_rows, estimated_rows, columns: self.columns.clone(), unsupported: vec![] }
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

    /// Makes the pieces one at a time, because a large file can have many small ones, and often the first ones are enough.
    pub(crate) fn morsels(&self, piece: usize) -> impl Iterator<Item = (Morsel, Fetch)> + Send + use<> {
        let files: Vec<LineFile> = self.files.iter().map(|file| LineFile { storage: file.storage.clone(), size: file.size }).collect();
        let first = first_morsels(&files, piece);
        files.into_iter().zip(first).enumerate().flat_map(move |(number, (file, first))| {
            (0..file.pieces(piece)).map(move |i| {
                let start = i as u64 * piece as u64;
                let range = start..file.size.min(start + piece as u64);
                let fetch = Fetch { number: first + 2 * i, file: file.storage.clone(), ranges: vec![range], padding: LINES_SLACK, least: Start::default() };
                (Morsel { file: number, piece: i, start }, fetch)
            })
        })
    }
}

/// What all threads need for a query.
pub struct Scan<'a> {
    table: &'a LineTable,
    plan: batch::ScanPlan<'a>,
    /// One for each file, and the number of its first morsel.
    splits: Vec<(Split, usize)>,
    /// Pieces that nobody works on yet, but that were in the queue already.
    ready: Mutex<Vec<(Piece, Shape)>>,
}

impl<'a> Scan<'a> {
    pub fn new(table: &'a LineTable, piece: usize, pipelines: &Pipelines, kernels: &'a TextKernels<'a>) -> Self {
        let splits = table.files.iter().map(|file| Split::new(file.pieces(piece))).zip(first_morsels(&table.files, piece)).collect();
        Scan { table, plan: batch::ScanPlan::new(table, pipelines, kernels), splits, ready: Mutex::default() }
    }

    /// Processes a piece, unless it has to wait for those before it. The thread that processes the last one of these also
    /// takes care of it, or any other one that isn't busy.
    pub fn run(&self, Morsel { file, piece, start }: Morsel, data: Fetched, buffers: &mut Buffers, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let (split, _) = &self.splits[file];
        let mut done = split.arrange(Piece { file, number: piece, start, data }, &*self.table.format).into_iter();
        let mut next = done.next();
        self.ready.lock().unwrap().extend(done.rev());
        while let Some((piece, shape)) = next.take().or_else(|| self.ready.lock().unwrap().pop()) {
            if stop.is_stopped() {
                break;
            }
            self.run_piece(&piece, &shape, buffers, sink, stop)?;
        }
        Ok(())
    }

    fn run_piece(&self, piece: &Piece, shape: &Shape, buffers: &mut Buffers, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let (split, first) = &self.splits[piece.file];
        let number = first + 2 * piece.number;
        // Later lines need it even less.
        if !stop.needs(number) {
            return Ok(());
        }
        let joined = split.join(piece, shape);
        let mut run_joined = |joined: &Joined| {
            let (lines, skipped) = self.joined_lines(piece.file, joined);
            self.run_lines(first + 2 * joined.ends_in, piece.file, lines, joined.start + skipped, buffers, sink, stop)
        };
        joined.iter().try_for_each(&mut run_joined)?;
        if shape.lines.is_none() {
            // Everyone has to know that no line ends here.
            sink.start_morsel(number);
            sink.end_morsel();
        }
        let range = shape.lines.clone().unwrap_or(0..0);
        let (lines, start) = (Lines { bytes: &piece[range.clone()], has_quotes: shape.has_quotes }, piece.start + range.start as u64);
        self.run_lines(number + 1, piece.file, Ok(lines), start, buffers, sink, stop)
    }

    /// A joined line without the part that isn't a row, and how long that is.
    fn joined_lines<'b>(&self, file: usize, joined: &'b Joined) -> (Result<Lines<'b>>, u64) {
        let lines = joined.lines();
        if lines.bytes.len() > u32::MAX as usize {
            return (Err(self.error(file, joined.start, "this line has more than 4 GB")), 0);
        }
        if joined.start > 0 {
            return (Ok(lines), 0);
        }
        match self.table.format.first_line(lines.bytes) {
            Ok(rest) => (Ok(Lines { bytes: rest, ..lines }), (lines.bytes.len() - rest.len()) as u64),
            Err(broken) => (Err(self.error(file, broken.at as u64, broken.what)), 0),
        }
    }

    /// Passes the rows in some lines to the sink, or the reason why there are none. `number` is the one of their morsel, and
    /// `start` their place in the file.
    fn run_lines(&self, number: usize, file: usize, lines: Result<Lines>, start: u64, buffers: &mut Buffers, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        sink.start_morsel(number);
        let result = lines.and_then(|lines| {
            let mut batch = Batch::new(self, file, lines, start, buffers);
            while !stop.is_stopped()
                && stop.needs(number)
                && let Some(rows) = batch.next()?
            {
                if rows == 0 {
                    continue;
                }
                match unsafe { sink.batch(&mut batch, rows) } {
                    Err(Error::File(_)) if rows > 1 && sink.ends_at_errors() => batch.repeat_carefully(),
                    result => result?,
                }
            }
            Ok(())
        });
        match result {
            Err(error @ Error::File(_)) => sink.fail(error)?,
            result => result?,
        }
        sink.end_morsel();
        Ok(())
    }

    fn error(&self, file: usize, at: u64, what: impl std::fmt::Display) -> Error {
        Error::File(format!("{}, at byte {at}: {what}", self.table.files[file].storage.name()))
    }
}
