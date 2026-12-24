//! Reads the first rows of a table, to find out its columns.

use super::LineFile;
use crate::{
    Error, Result,
    storage::{BoxFuture, Bytes, End, Storage},
};
use compiler::LINES_SLACK;
use std::{io, ops::Range, sync::Arc};
use tokio::task::JoinSet;

/// The start of a file.
pub struct Sample {
    pub name: String,
    /// Ends with a line break, unless it's empty, and has [`LINES_SLACK`] more bytes after that.
    bytes: Arc<Vec<u8>>,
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
        self.bytes().iter().filter(|byte| **byte == b'\n').count()
    }

    pub fn error(&self, at: usize, what: impl std::fmt::Display) -> Error {
        Error::File(format!("{}, at byte {at}: {what}", self.name))
    }
}

/// How much to read of a file at first, and if every read takes a while.
const START: u64 = 256 << 10;
const REMOTE_START: u64 = 1 << 20;

/// If there's at least one line in this much, that has to be enough.
const MOST: usize = 32 << 20;

/// If the first file is too short, this many of them are used in total.
const MOST_FILES: usize = 32;

/// A file of which the start is in memory, so that it doesn't have to be read again.
struct Started {
    storage: Arc<dyn Storage>,
    start: Arc<Vec<u8>>,
}

impl Storage for Started {
    fn name(&self) -> String {
        self.storage.name()
    }

    fn is_remote(&self) -> bool {
        self.storage.is_remote()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        self.storage.read_end(len)
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        self.storage.read(ranges)
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<Bytes> {
        if range.end as usize + padding.max(LINES_SLACK) <= self.start.len() {
            return Some(Bytes::Shared(self.start.clone(), range.start as usize..range.end as usize));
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

/// Reads about this many rows, from the first file if it has enough, or else from several. Keeps what it has read.
pub async fn read(files: &mut [LineFile], lines: usize) -> Result<Vec<Sample>> {
    // There can also be a header.
    let with_header = lines.saturating_add(1);
    let mut samples = vec![read_file(&files[0], with_header).await?];
    if samples[0].breaks() < with_header {
        let mut reading = JoinSet::new();
        for (i, file) in files.iter().enumerate().take(MOST_FILES).skip(1) {
            let file = LineFile { storage: file.storage.clone(), size: file.size };
            reading.spawn(async move { read_file(&file, with_header).await.map(|sample| (i, sample)) });
        }
        let mut others = reading.join_all().await.into_iter().collect::<Result<Vec<_>>>()?;
        others.sort_by_key(|(i, _)| *i);
        samples.extend(others.into_iter().map(|(_, sample)| sample));
    }
    // All of them together.
    let mut left = lines;
    for sample in &mut samples {
        sample.lines = left;
        left = left.saturating_sub(sample.breaks());
    }
    for (file, sample) in files.iter_mut().zip(&samples) {
        file.storage = Arc::new(Started { storage: file.storage.clone(), start: sample.bytes.clone() });
    }
    Ok(samples)
}

async fn read_file(LineFile { storage, size }: &LineFile, lines: usize) -> Result<Sample> {
    let (mut bytes, mut found, mut next) = (vec![], 0, if storage.is_remote() { REMOTE_START } else { START });
    while found < lines && (bytes.len() as u64) < *size && (found == 0 || bytes.len() < MOST) {
        let start = bytes.len() as u64;
        let end = (*size).min(start.saturating_add(next));
        let more = storage.read(vec![(start..end, vec![0; (end - start) as usize])]).await;
        let more = more.map_err(|source| Error::Io { name: storage.name(), source })?.swap_remove(0);
        found += more.iter().filter(|byte| **byte == b'\n').count();
        if bytes.is_empty() { bytes = more } else { bytes.extend(more) }
        // A bit more than what's needed if the other lines are as long as these.
        next = if found == 0 { next * 4 } else { (bytes.len() / found * 5 / 4).saturating_mul(lines.saturating_sub(found)) as u64 }.max(START);
    }
    let is_whole = bytes.len() as u64 == *size;
    if !is_whole {
        // The last line isn't complete. In CSV, this can also cut a value in quotes.
        bytes.truncate(bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1));
    } else if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    bytes.resize(bytes.len() + LINES_SLACK, 0);
    Ok(Sample { name: storage.name(), bytes: Arc::new(bytes), is_whole, lines })
}
