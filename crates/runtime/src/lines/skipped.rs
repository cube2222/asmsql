//! Files where something else comes before the first line that counts, such as a title. For everybody else, such a file starts later.

use super::{LineFile, search::count};
use crate::{
    Error, Result,
    decompress::Kind,
    storage::{BoxFuture, End, FileBytes, Storage},
};
use std::{io, ops::Range, sync::Arc};

struct Skipped {
    storage: Arc<dyn Storage>,
    /// How many lines and bytes come before it.
    lines: usize,
    start: u64,
}

/// How much to read at once to find the lines.
const STEP: u64 = 64 << 10;

/// The same file without its first lines.
pub async fn without_lines(LineFile { storage, size }: LineFile, lines: usize) -> Result<LineFile> {
    if lines == 0 {
        return Ok(LineFile { storage, size });
    }
    let (mut at, mut left) = (0, lines);
    while left > 0 && at < size {
        let end = size.min(at + STEP);
        let read = storage.read(vec![(at..end, vec![0; (end - at) as usize])]).await;
        let bytes = read.map_err(|source| Error::Io { name: storage.name(), source })?.swap_remove(0);
        if at == 0 && Kind::of(&bytes) != Kind::None {
            return Err(Error::File(format!("{}: skipping lines of a compressed file isn't supported", storage.name())));
        }
        let breaks = count(&bytes, b'\n');
        if breaks < left {
            (at, left) = (end, left - breaks);
            continue;
        }
        let last = bytes.iter().enumerate().filter(|(_, byte)| **byte == b'\n').nth(left - 1).expect("there are as many").0;
        (at, left) = (at + last as u64 + 1, 0);
    }
    let (before, start) = storage.before();
    Ok(LineFile { size: size - at, storage: Arc::new(Skipped { storage, lines: before + lines, start: start + at }) })
}

impl Storage for Skipped {
    fn name(&self) -> String {
        self.storage.name()
    }

    fn held(&self) -> usize {
        self.storage.held()
    }

    fn is_remote(&self) -> bool {
        self.storage.is_remote()
    }

    fn is_repeatable(&self) -> bool {
        self.storage.is_repeatable()
    }

    fn version(&self) -> Vec<u8> {
        self.storage.version()
    }

    fn will_be_read_again(&self, again: bool) {
        self.storage.will_be_read_again(again);
    }

    fn before(&self) -> (usize, u64) {
        (self.lines, self.start)
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let (end, start) = (self.storage.read_end(len), self.start);
        Box::pin(async move {
            let End { size, bytes } = end.await?;
            let left = bytes.len().min((size - start) as usize);
            Ok(End { size: size - start, bytes: bytes[bytes.len() - left..].to_vec().into() })
        })
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let later = |(range, buffer): (Range<u64>, Vec<u8>)| (range.start + self.start..range.end + self.start, buffer);
        self.storage.read(ranges.into_iter().map(later).collect())
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<FileBytes> {
        self.storage.cached(range.start + self.start..range.end + self.start, padding)
    }
}
