//! Files that can only be read once, and that don't say how large they are: named pipes, and what another program writes to us.
//!
//! ```text
//! cat x.csv | asmsql "SELECT count(*) FROM '/dev/stdin'"
//! ```
//!
//! All of it is read into memory, once for each path. After that, it's like any other file.

use crate::{
    Engine, Error, Result,
    decompress::{Decompressor, Kind},
    broken::catch,
    storage::{BoxFuture, End, FileBytes, InMemory, Storage},
};
use compiler::{FileKind, LINES_SLACK};
use std::{
    fs::File,
    io::{self, Read},
    ops::Range,
    path::Path,
    sync::Arc,
};

/// How much to decompress for finding out what kind of file it is.
pub const START: usize = 4096;

/// What came out of one.
#[derive(Clone)]
pub(crate) struct Pipe {
    pub storage: Arc<dyn Storage>,
    /// What kind of file it is, going by its first bytes.
    pub kind: FileKind,
}

/// Everything that came out.
struct Contents(InMemory);

impl Storage for Contents {
    fn name(&self) -> String {
        self.0.name()
    }

    fn held(&self) -> usize {
        self.0.len()
    }

    fn version(&self) -> Vec<u8> {
        self.0.version()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        self.0.read_end(len)
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        self.0.read(ranges)
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<FileBytes> {
        self.0.cached(range, padding)
    }
}

/// Whether something is there, but isn't a normal file or a folder. With `asmsql ... < x.csv`, `/dev/stdin` is a normal file, but its name doesn't say of which kind.
fn is_pipe(path: &str) -> bool {
    let is_open_already = path == "/dev/stdin" || path.starts_with("/dev/fd/") || path.starts_with("/proc/self/fd/");
    std::fs::metadata(path).is_ok_and(|file| !file.is_dir() && (!file.is_file() || is_open_already))
}

impl Engine {
    /// What comes out of a pipe. `None` if the path is something else.
    pub(crate) fn pipe(&self, path: &str) -> Result<Option<Pipe>> {
        let mut pipes = self.pipes.lock().unwrap();
        if let Some(known) = pipes.get(path) {
            return Ok(Some(known.clone()));
        }
        if !is_pipe(path) {
            return Ok(None);
        }
        let error = |source| Error::Io { name: path.into(), source };
        let (limit, mut bytes) = (self.options.query_memory, vec![]);
        let file = File::open(Path::new(path)).map_err(error)?;
        file.take(limit as u64 + 1).read_to_end(&mut bytes).map_err(error)?;
        if bytes.len() > limit {
            return Err(Error::QueryMemory(limit));
        }
        let pipe = Pipe { kind: kind_of(&bytes), storage: Arc::new(Contents(InMemory::new(path.into(), bytes, LINES_SLACK))) };
        pipes.insert(path.into(), pipe.clone());
        Ok(Some(pipe))
    }
}

/// What kind of file it is, going by its first bytes.
pub fn kind_of(bytes: &[u8]) -> FileKind {
    let mut decompressor = Decompressor::default();
    let start = if Kind::of(bytes) == Kind::None {
        bytes
    } else {
        decompressor.start();
        decompressor.add(bytes, true);
        catch(|| Ok(decompressor.next(START))).unwrap_or_default()
    };
    match start.trim_ascii_start() {
        [b'P', b'A', b'R', b'1', ..] => FileKind::Parquet,
        [b'{' | b'[', ..] => FileKind::Json,
        _ => FileKind::Csv,
    }
}
