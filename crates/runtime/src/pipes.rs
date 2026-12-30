//! Files that can only be read once, and that don't say how large they are: named pipes, and what another program writes to us.
//!
//! ```text
//! cat x.csv | sqlasm "SELECT count(*) FROM '/dev/stdin'"
//! ```
//!
//! All of it is read into memory, once for each path. After that, it's like any other file.

use crate::{
    Engine, Error, Result,
    decompress::{Decompressor, Kind},
    broken::catch,
    storage::{InMemory, Storage},
};
use compiler::{FileKind, LINES_SLACK};
use std::{
    fs::File,
    io::Read,
    path::Path,
    sync::Arc,
};

/// How much to decompress for finding out what kind of file it is.
const START: usize = 4096;

/// What came out of one.
#[derive(Clone)]
pub(crate) struct Pipe {
    pub storage: Arc<dyn Storage>,
    /// What kind of file it is, going by its first bytes.
    pub kind: FileKind,
    size: usize,
}

/// Whether something is there, but isn't a normal file or a folder. With `sqlasm ... < x.csv`, `/dev/stdin` is a normal file, but its name doesn't say of which kind.
fn is_pipe(path: &str) -> bool {
    std::fs::metadata(path).is_ok_and(|file| !file.is_dir() && (!file.is_file() || path.starts_with("/dev/")))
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
        let pipe = Pipe { kind: kind_of(&bytes), size: bytes.len(), storage: Arc::new(InMemory::new(path.into(), bytes, LINES_SLACK)) };
        pipes.insert(path.into(), pipe.clone());
        Ok(Some(pipe))
    }

    /// How much memory those among these files take.
    pub(crate) fn bytes_in_pipes(&self, files: impl IntoIterator<Item = String>) -> usize {
        let pipes = self.pipes.lock().unwrap();
        files.into_iter().filter_map(|file| pipes.get(&file)).map(|pipe| pipe.size).sum()
    }
}

fn kind_of(bytes: &[u8]) -> FileKind {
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
