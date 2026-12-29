//! Writes the rows of a query to a file, for `COPY ... TO`.
//!
//! ```text
//! threads make rows → each one collects lines in blocks → those that are next are written → the file gets its name
//! ```
//!
//! For CSV and JSON, the query returns [lines](compiler::CopyTo::lines), so its rows only have to be put together here. If nothing sorts or groups them, that
//! happens while the query runs, and there are never more than some of them in memory.

mod file;
mod in_order;
mod lines;

pub use file::remove_unfinished;
pub use lines::{LineWriter, Lines, TakesLines};

use crate::{Result, limit::QueryMemory};
use file::NewFile;
use std::sync::Mutex;

#[derive(Clone)]
pub struct CopyOptions {
    /// How many bytes a thread collects before it passes them on.
    pub block: usize,
    /// How many bytes may wait for being written, for each thread.
    pub waiting: usize,
}

impl Default for CopyOptions {
    fn default() -> Self {
        CopyOptions { block: 1 << 20, waiting: 64 << 20 }
    }
}

/// A file that a statement writes.
pub struct Copy<'a> {
    file: Mutex<NewFile>,
    /// What comes before the first row.
    start: Mutex<Vec<u8>>,
    options: &'a CopyOptions,
    threads: usize,
    memory: &'a QueryMemory,
}

impl<'a> Copy<'a> {
    pub fn new(name: &str, options: &'a CopyOptions, threads: usize, memory: &'a QueryMemory) -> Result<Self> {
        Ok(Copy { file: Mutex::new(NewFile::create(name)?), start: Mutex::default(), options, threads, memory })
    }

    /// See [`CopyTo::lines`](compiler::CopyTo::lines). That's known before any rows.
    pub fn set_start(&self, start: Vec<u8>) {
        *self.start.lock().unwrap() = start;
    }

    /// Whether what was written can be taken back.
    pub fn can_start_again(&self) -> bool {
        self.file.lock().unwrap().can_start_again()
    }

    /// All rows are there.
    pub fn finish(self) -> Result<()> {
        self.file.into_inner().unwrap().finish()
    }
}
