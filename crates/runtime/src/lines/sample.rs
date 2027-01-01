//! Reads the first rows of a table, to find out its columns. And some lines from many places, to find out what the rows are like.

use super::{Format, LineFile, Marks, in_line, marks, objects::{self, Objects, are_apart}, search::count, split::Before};
use crate::{
    Error, Result,
    broken::{reading, require},
    decompress::{Decompressor, Kind},
    storage::{BoxFuture, End, FileBytes, InMemory, Storage},
};
use extension::{Fetched, sample::{PLACES, pick}};
use futures_util::future::try_join_all;
use ::kernels::generate::lines::LINES_SLACK;
use std::{io, ops::Range, sync::Arc};
use tokio::task::JoinSet;

/// The start of a file.
pub struct Sample {
    pub name: String,
    /// See [`Storage::before`].
    before: (usize, u64),
    /// Ends with a line break, unless it's empty, and has [`LINES_SLACK`] more bytes after that.
    bytes: Arc<Vec<u8>>,
    /// If the file is compressed, how much of it was read, with [`LINES_SLACK`] more bytes, and how many of these are in `bytes`.
    compressed: Option<(Arc<Vec<u8>>, usize)>,
    /// If the file doesn't have an object in each line, but `bytes` do.
    apart: Option<Apart>,
    /// Whether that's all of it.
    pub is_whole: bool,
    /// How many rows to look at.
    pub lines: usize,
}

impl Sample {
    pub fn bytes(&self) -> &[u8] {
        &self.bytes[..self.bytes.len() - LINES_SLACK]
    }

    fn breaks(&self) -> usize {
        count(self.bytes(), b'\n')
    }

    pub fn are_apart(&self) -> bool {
        self.apart.is_some()
    }

    /// The same sample, with a line for each object, also if the first line had a whole one.
    pub fn apart(&self) -> Sample {
        let mut apart = Apart::default();
        let mut bytes = vec![];
        apart.add(self.bytes(), &mut bytes);
        if !self.is_whole {
            bytes.truncate(bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1));
        } else if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            bytes.push(b'\n');
        }
        Sample { name: self.name.clone(), bytes: Arc::new(with_slack(bytes)), compressed: None, apart: Some(apart.finish()), ..*self }
    }

    pub fn error(&self, at: usize, what: impl std::fmt::Display) -> Error {
        let (bytes, at) = match &self.apart {
            None => (&self.bytes, at),
            Some(Apart { file, added, .. }) => (file, at - added.partition_point(|added| *added < at)),
        };
        Error::File(in_line(&self.name, self.before, count(&bytes[..at], b'\n'), at as u64, what))
    }
}

/// The start of a file that doesn't have an object in each line, see `objects.rs`.
#[derive(Default)]
struct Apart {
    /// As it is in the file, with [`LINES_SLACK`] more bytes.
    file: Arc<Vec<u8>>,
    /// Where line breaks were added in the sample.
    added: Vec<usize>,
    before: Before,
}

impl Apart {
    /// Makes lines of the next bytes of the file.
    fn add(&mut self, more: &[u8], to: &mut Vec<u8>) {
        let file = Arc::get_mut(&mut self.file).expect("nobody else has it yet");
        file.extend_from_slice(more);
        let (mut objects, pool) = (Objects::default(), Arc::default());
        let mut piece = Fetched::new(FileBytes::Buffer([more, &[0; LINES_SLACK]].concat(), more.len()), Arc::clone(&pool), None);
        let after = objects.mark(&mut piece, &pool);
        objects.separate(&mut piece, self.before, &pool);
        self.before = after.of(self.before);
        self.added.extend(objects.added().iter().map(|added| to.len() + *added as usize));
        to.extend_from_slice(&piece.ranges[0]);
    }

    fn finish(self) -> Apart {
        let file = Arc::into_inner(self.file).expect("nobody else has it yet");
        Apart { file: Arc::new(with_slack(file)), ..self }
    }
}

fn with_slack(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.resize(bytes.len() + LINES_SLACK, 0);
    bytes
}

/// How much to read of a file at first, and if every read takes a while.
const START: u64 = 256 << 10;
const REMOTE_START: u64 = 1 << 20;

/// If there's at least one line in this much, that has to be enough.
const MOST: usize = 32 << 20;

/// If the first file is too short, this many of them are used in total.
pub const MOST_FILES: usize = 32;

/// If all files say together what the columns are, about how many rows to look at in total, and how many at least in each of them.
const ROWS_OF_ALL: usize = 100_000;
const LEAST_ROWS: usize = 20;

/// How much to read at first in each of them, for so many lines. That's more than what most of them need.
fn start_for(lines: usize) -> u64 {
    (4 * USUAL_LINE * lines).clamp(16 << 10, START as usize) as u64
}

/// How much of these is kept in memory, so that nobody has to read it again.
const MOST_KEPT: usize = 256 << 20;

/// About how many bytes a line has, before anything is known about it.
const USUAL_LINE: usize = 50;

/// A file of which the start is in memory, so that it doesn't have to be read again.
struct Started {
    storage: Arc<dyn Storage>,
    start: Arc<Vec<u8>>,
}

impl Storage for Started {
    fn name(&self) -> String {
        self.storage.name()
    }

    fn held(&self) -> usize {
        self.storage.held()
    }

    fn is_remote(&self) -> bool {
        self.storage.is_remote()
    }

    fn version(&self) -> Vec<u8> {
        self.storage.version()
    }

    fn will_be_read_again(&self, again: bool) {
        self.storage.will_be_read_again(again);
    }

    fn before(&self) -> (usize, u64) {
        self.storage.before()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        self.storage.read_end(len)
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        self.storage.read(ranges)
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<FileBytes> {
        if range.end as usize + padding.max(LINES_SLACK) <= self.start.len() {
            return Some(FileBytes::Shared(self.start.clone(), range.start as usize..range.end as usize));
        }
        self.storage.cached(range, padding)
    }
}

/// How long lines are in the sample, for estimates. All other lines can be much longer or shorter.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Density {
    lines: usize,
    bytes: usize,
}

impl Density {
    pub fn new(samples: &[Sample]) -> Self {
        let sum = |of: &dyn Fn(&Sample) -> usize| samples.iter().map(of).sum::<usize>().max(1);
        Density { lines: sum(&|sample| sample.breaks()), bytes: sum(&|sample| sample.bytes().len()) }
    }

    /// About how many rows there are in this many bytes.
    pub fn rows(self, bytes: usize) -> usize {
        (bytes as u128 * self.lines as u128 / self.bytes as u128) as usize
    }

    /// About how many bytes this many rows take.
    pub fn bytes(self, rows: usize) -> usize {
        (rows as u128 * self.bytes as u128).div_ceil(self.lines as u128).try_into().unwrap_or(usize::MAX)
    }
}

/// If files are compressed, about how many bytes a single one stands for.
pub fn ratio(samples: &[Sample]) -> Option<f64> {
    let is_compressed = samples.iter().any(|sample| sample.compressed.is_some());
    let of_file = samples.iter().map(|sample| sample.compressed.as_ref().map_or(sample.bytes().len(), |(_, used)| *used)).sum::<usize>();
    let bytes = samples.iter().map(|sample| sample.bytes().len()).sum::<usize>();
    is_compressed.then(|| (bytes.max(1) as f64 / of_file.max(1) as f64).max(0.5))
}

/// Reads about this many rows, from the first file if it has enough, or else from several. With `of_all`, it's up to so many from each of them. Keeps what it has read. Files can also be
/// compressed if their names don't say so. In JSON, objects can have several lines, or be in a single one.
pub async fn read(files: &mut [LineFile], lines: usize, of_all: bool, are_compressed: bool, is_json: bool) -> Result<Vec<Sample>> {
    let of_all = of_all && files.len() > 1;
    // If the query wants to look at all rows, it gets that.
    let lines = if of_all && lines != usize::MAX { lines.min((ROWS_OF_ALL / files.len()).max(LEAST_ROWS)) } else { lines };
    // There can also be a header.
    let with_header = lines.saturating_add(1);
    let read_others = |are_compressed: bool| {
        let mut reading = JoinSet::new();
        for (i, file) in files.iter().enumerate().take(if of_all { usize::MAX } else { MOST_FILES }).skip(1) {
            let file = file.clone();
            let start = of_all.then(|| start_for(with_header));
            reading.spawn(async move { read_file(&file, with_header, start, are_compressed, is_json).await.map(|sample| (i, sample)) });
        }
        reading
    };
    // If the first file is so small that it probably isn't enough, waiting for it would take longer than reading the others at the same time.
    let is_small = files[0].size < lines.saturating_mul(USUAL_LINE) as u64;
    let early = (files[0].storage.is_remote() && (is_small || of_all)).then(|| read_others(are_compressed));
    let mut samples = vec![read_file(&files[0], with_header, None, are_compressed, is_json).await?];
    let is_compressed = samples[0].compressed.is_some();
    if samples[0].breaks() < with_header || of_all {
        let reading = early.filter(|_| is_compressed == are_compressed).unwrap_or_else(|| read_others(is_compressed));
        let mut others = reading.join_all().await.into_iter().collect::<Result<Vec<_>>>()?;
        others.sort_by_key(|(i, _)| *i);
        samples.extend(others.into_iter().map(|(_, sample)| sample));
    }
    // All of them together.
    let mut left = lines;
    for sample in samples.iter_mut().filter(|_| !of_all) {
        sample.lines = left;
        left = left.saturating_sub(sample.breaks());
    }
    let mut kept = 0;
    for (file, sample) in files.iter_mut().zip(&samples) {
        let start = match sample {
            Sample { compressed: Some((start, _)), .. } | Sample { apart: Some(Apart { file: start, .. }), .. } => start,
            Sample { bytes, .. } => bytes,
        };
        kept += start.len();
        if of_all && kept > MOST_KEPT {
            break;
        }
        file.storage = Arc::new(Started { storage: file.storage.clone(), start: start.clone() });
    }
    Ok(samples)
}

/// A compressed file is an error if there's still no line after this many bytes.
const LONGEST_LINE: usize = 1 << 30;

/// `start` is how much to read at first, if that's not the usual size.
async fn read_file(LineFile { storage, size }: &LineFile, lines: usize, start: Option<u64>, is_compressed: bool, is_json: bool) -> Result<Sample> {
    let (mut bytes, mut found, mut next) = (Vec::<u8>::new(), 0, start.unwrap_or(if storage.is_remote() { REMOTE_START } else { START }));
    // If it's compressed, everything that was read, and what makes the bytes from it.
    let mut compressed: Option<(Vec<u8>, Decompressor)> = None;
    // Only spaces may come before what says whether there's an object in each line.
    let (mut apart, mut is_sure): (Option<Apart>, _) = (None, !is_json);
    let mut add = |bytes: &mut Vec<u8>, more: Vec<u8>| {
        if !is_sure && let Some(are_apart) = are_apart(&more) {
            is_sure = true;
            if are_apart {
                apart = Some(Apart { file: Arc::new(std::mem::take(bytes)), ..Default::default() });
            }
        }
        let from = bytes.len();
        match &mut apart {
            Some(apart) => apart.add(&more, bytes),
            None if bytes.is_empty() => *bytes = more,
            None => bytes.extend(more),
        }
        count(&bytes[from..], b'\n')
    };
    let mut done = 0u64;
    let mut is_whole = *size == 0;
    while found < lines && !is_whole && (found == 0 || bytes.len() < MOST) {
        let end = (*size).min(done.saturating_add(next));
        let more = storage.read(vec![(done..end, vec![0; (end - done) as usize])]).await;
        let more = more.map_err(|source| Error::Io { name: storage.name(), source })?.swap_remove(0);
        if done == 0 && (is_compressed || Kind::of(&more) != Kind::None) {
            compressed = Some(Default::default());
        }
        done = end;
        is_whole = done == *size;
        let Some((file, decompressor)) = &mut compressed else {
            found += add(&mut bytes, more);
            // A bit more than what's needed if the other lines are as long as these.
            next = if found == 0 { next * 4 } else { (bytes.len() / found * 5 / 4).saturating_mul(lines.saturating_sub(found)) as u64 }.max(START);
            continue;
        };
        decompressor.add(&more, is_whole);
        file.extend(more);
        reading(|| storage.name(), || {
            while found < lines && (found == 0 || bytes.len() < MOST) {
                let output = decompressor.next(START as usize);
                if output.is_empty() {
                    return Ok(());
                }
                found += add(&mut bytes, output.to_vec());
                require(found > 0 || bytes.len() < LONGEST_LINE, "there's no end of a line in the first GB of the compressed file");
            }
            // There may be more.
            is_whole = false;
            Ok(())
        })?;
        next = if found == 0 { next.saturating_mul(4) } else { next };
    }
    if !is_whole {
        // The last line isn't complete. In CSV, this can also cut a value in quotes.
        bytes.truncate(bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1));
    } else if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    let compressed = compressed.map(|(file, decompressor)| {
        let used = file.len() - decompressor.left();
        (Arc::new(with_slack(file)), used)
    });
    Ok(Sample { name: storage.name(), before: storage.before(), bytes: Arc::new(with_slack(bytes)), compressed, apart: apart.map(Apart::finish), is_whole, lines })
}

/// How many lines to read in each of many places, and how many bytes that may take.
const LINES_IN_PLACE: usize = 64;
const PLACE: Range<usize> = 4 << 10..64 << 10;

/// The most files with such places.
const PLACES_IN_FILES: usize = 16;

/// Makes small files of lines from many places. Each of them starts like the one that it's from, because the first line can say where
/// the columns are.
///
/// Nobody can start in the middle of a compressed file, so it's only the first lines of these.
pub async fn lines(files: &[LineFile], density: Density, format: &Arc<dyn Format>, are_compressed: bool, are_apart: bool) -> Result<Vec<LineFile>> {
    let size = density.bytes(LINES_IN_PLACE).clamp(PLACE.start, PLACE.end) as u64;
    let files: Vec<&LineFile> = pick(files.len(), PLACES_IN_FILES).map(|i| &files[i]).collect();
    let places = PLACES.div_ceil(files.len());
    if are_compressed {
        return try_join_all(files.into_iter().map(|file| first_lines(file, LINES_IN_PLACE * places, are_apart))).await;
    }
    try_join_all(files.into_iter().map(|file| lines_of(file, places, size, format, are_apart))).await
}

async fn first_lines(file: &LineFile, lines: usize, are_apart: bool) -> Result<LineFile> {
    let sample = read_file(file, lines, None, false, are_apart).await?;
    // Others in the table may be different, or later objects in this one.
    let sample = if are_apart && !sample.are_apart() { sample.apart() } else { sample };
    let bytes = sample.bytes().to_vec();
    Ok(LineFile { size: bytes.len() as u64, storage: Arc::new(InMemory::new(sample.name, bytes, LINES_SLACK)) })
}

async fn lines_of(LineFile { storage, size }: &LineFile, places: usize, len: u64, format: &Arc<dyn Format>, are_apart: bool) -> Result<LineFile> {
    let more = pick((*size / len) as usize, places).filter(|i| *i > 0).map(|i| i as u64 * len);
    let ranges = [0].into_iter().chain(more).map(|start| start..(*size).min(start + len));
    let pieces = storage.read(ranges.map(|range| (range.clone(), vec![0; (range.end - range.start) as usize + LINES_SLACK])).collect()).await;
    let pieces = pieces.map_err(|source| Error::Io { name: storage.name(), source })?;
    let mut bytes = vec![];
    for (i, piece) in pieces.iter().enumerate() {
        let piece = &piece[..piece.len() - LINES_SLACK];
        if are_apart {
            bytes.extend(objects::some_lines(&pieces[0], piece, i == 0));
            continue;
        }
        let is_break = |byte: &u8| *byte == b'\n';
        let start = if i == 0 { Some(0) } else { piece.iter().position(is_break).map(|at| at + 1) };
        let (Some(start), Some(end)) = (start, piece.iter().rposition(is_break)) else { continue };
        let lines = &piece[start..end + 1];
        // In CSV, it could also start or end in the middle of a value in quotes, and then the next lines would be wrong as well.
        if !lines.is_empty() && format.mark(lines, &[], &mut Marks::default()).is_none_or(|ends| ends[marks::START.0 as usize] == marks::START) {
            bytes.extend(lines);
        }
    }
    Ok(LineFile { size: bytes.len() as u64, storage: Arc::new(InMemory::new(storage.name(), bytes, LINES_SLACK)) })
}
