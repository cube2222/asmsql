//! Writes the rows of a query to a file, for `COPY ... TO`.
//!
//! ```text
//! threads make rows → each one collects some of them → those that are next are written → the file gets its name
//! ```
//!
//! For CSV and JSON, the query returns [lines](compiler::CopyTo::rows), so these only have to be put together here. For Parquet, rows become columns. If nothing sorts them,
//! all of that happens while the query runs, and there are never more than some rows in memory.

mod compressed;
mod file;
mod in_order;
mod jobs;
mod lines;
mod parquet;
mod partitions;
mod texts;
mod uploads;

pub use file::remove_unfinished;
pub use uploads::Remote;

use crate::{Error, Result, Rows, limit::QueryMemory, schedule::{Cancel, Stop, in_order}, web::files::is_url};
use compiler::{Compression, ConstantText, CopyFormat, CopyTo, OutputColumn, PartitionBy, Type};
use file::NewFiles;
use lines::Lines;
use parquet::RowGroups;
use partitions::Partitions;
use std::{ops::Range, sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}}};
use uploads::Uploads;

#[derive(Clone)]
pub struct CopyOptions {
    /// How many bytes of lines a thread collects before it passes them on.
    pub block: usize,
    /// The same for the rows of a Parquet file.
    pub piece: usize,
    /// How many bytes of lines are compressed at once, on their own.
    pub compressed: usize,
    /// How many bytes may wait for being written, for each thread.
    pub waiting: usize,
    /// How many bytes the first parts of a file on S3 have. That's at least 5 MB there.
    pub part: usize,
}

impl Default for CopyOptions {
    fn default() -> Self {
        CopyOptions { block: 1 << 20, piece: 1 << 14, compressed: 1 << 20, waiting: 64 << 20, part: 8 << 20 }
    }
}

/// How many rows a thread takes at once, if they are in memory already.
const ROWS_AT_ONCE: usize = 1 << 13;

/// Where the rows of a query go. All threads share it.
pub trait Target: Sync {
    /// Takes back everything that was written, because the query runs again in another way.
    fn start_again(&self) -> Result<()>;

    /// Whether it can leave out some of the rows, going by their numbers in the table. Otherwise, they have to be collected first.
    fn can_leave_out(&self) -> bool;

    /// Leaves out all other rows. That's before the first ones come, and the writers have to know that they are `some`.
    fn only(&self, needed: Range<usize>);

    /// Whether the rows are from a [large plan](compiler::Part::large). That's before the first ones come, and again if it starts again.
    fn set_large(&self, _is_large: bool) {}

    /// A thread's end of it.
    fn writer(&self, stop: Stop, are_some: bool) -> Box<dyn RowWriter + Send + '_>;

    /// All strings that were said to stay, apart from [constants](Target::keep_constants). They are from so many groups. If nobody needs them anymore, nothing has to be done.
    fn keep_texts(&self, _groups: usize, _texts: Vec<Vec<u8>>) -> Result<()> {
        Ok(())
    }

    /// The strings that are a part of the code. Rows can have the addresses of these as well if theirs were said to stay, and the code is gone soon after that. It's called once the rows are there, and
    /// again if they're made in another way.
    fn keep_constants(&self, _constants: Vec<ConstantText>) {}

    /// Writes the rest. Returns how many rows there are.
    fn finish(self: Box<Self>, cancel: &Cancel) -> Result<usize>;
}

pub trait RowWriter {
    /// The next rows are from another part of the table, which has this number.
    fn start_part(&mut self, number: usize);

    /// Adds some rows. Each has `width` numbers. This waits if there are too many already, unless the query stops.
    ///
    /// # Safety
    /// Their strings must be there. They aren't needed anymore afterwards, unless they stay until [`Target::keep_texts`] and [`Target::keep_constants`] anyway.
    unsafe fn add(&mut self, rows: &[i64], width: usize, columns: &[OutputColumn], strings_stay: bool) -> Result<()>;

    fn end_part(&mut self) -> Result<()>;

    /// The rest of a part that has no end because nothing more is needed. This is only for after all threads are done.
    fn pass_on_rest(&mut self) -> Result<()>;
}

/// Passes on rows whose order is known, some parts of them at a time. Each time, threads go on with the writers from before, because what a writer collects can stay in memory until it's enough.
pub struct InTurns<'t> {
    to: &'t dyn Target,
    cancel: &'t Cancel,
    /// How many parts there were so far.
    parts: AtomicUsize,
    idle: Mutex<Vec<Box<dyn RowWriter + Send + 't>>>,
}

impl<'t> InTurns<'t> {
    pub fn new(to: &'t dyn Target, cancel: &'t Cancel) -> Self {
        InTurns { to, cancel, parts: AtomicUsize::new(0), idle: Mutex::default() }
    }

    /// Runs this for each of the next parts, which are started in their order. `start` makes what a thread needs for that.
    pub fn add<T: Send, S: Send>(&self, threads: usize, parts: Vec<T>, start: impl Fn() -> Result<S> + Sync, run: impl Fn(&mut S, &mut dyn RowWriter, T) -> Result<()> + Sync) -> Result<()> {
        let first = self.parts.fetch_add(parts.len(), Relaxed);
        let writer = || self.idle.lock().unwrap().pop().unwrap_or_else(|| self.to.writer(Stop::new(self.cancel), false));
        let done = in_order(threads.min(parts.len()).max(1), parts.into_iter().enumerate(), self.cancel, || Ok((start()?, writer())), |(state, writer), (number, part)| {
            writer.start_part(first + number);
            run(state, &mut **writer, part)?;
            writer.end_part()
        })?;
        self.idle.lock().unwrap().extend(done.into_iter().map(|(_, writer)| writer));
        Ok(())
    }
}

/// What a statement writes: a file, or a folder with a file for each partition. All of them have a number, and a single one has 0. They only appear once they're complete.
trait Files: Send {
    /// Adds something at the end of a file.
    fn write(&mut self, number: usize, bytes: &[u8], partitions: &Partitions) -> Result<()>;

    /// How much memory that has needed so far, at most.
    fn needed(&self) -> usize;

    /// Whether what was written can be taken back.
    fn can_start_again(&self) -> bool;

    /// Takes everything back.
    fn start_again(&mut self) -> Result<()>;

    /// Now everything is complete.
    fn finish(self: Box<Self>) -> Result<()>;
}

/// The file or the folder that a statement writes.
pub struct Copy<'a> {
    pub to: &'a CopyTo,
    files: Mutex<Box<dyn Files>>,
    /// How much of its memory these have.
    reserved: AtomicUsize,
    partitions: Partitions,
    /// What comes before the first row of each file.
    start: Mutex<Vec<u8>>,
    options: &'a CopyOptions,
    threads: usize,
    memory: &'a QueryMemory,
}

impl<'a> Copy<'a> {
    pub fn new(to: &'a CopyTo, options: &'a CopyOptions, threads: usize, memory: &'a QueryMemory, remote: Remote) -> Result<Self> {
        let folder = to.partitions.as_ref().map(|PartitionBy { overwrites, .. }| (to.ending(), *overwrites));
        let files: Box<dyn Files> = match folder {
            _ if is_url(&to.file) => return Err(Error::File(format!("`{}`: servers on the web can't be written to, only S3 and this machine", to.file))),
            _ if to.file.starts_with("s3://") => Box::new(Uploads::new(&to.file, folder, options, memory.left() / 4, remote)?),
            None => Box::new(NewFiles::file(&to.file)?),
            Some((ending, overwrites)) => Box::new(NewFiles::folder(&to.file, ending, overwrites)?),
        };
        Ok(Copy { to, files: Mutex::new(files), reserved: AtomicUsize::new(0), partitions: Partitions::default(), start: Mutex::default(), options, threads, memory })
    }

    /// See [`CopyTo::rows`]. That's known before any rows.
    pub fn set_start(&self, start: Vec<u8>) {
        *self.start.lock().unwrap() = start;
    }

    /// Whether what was written can be taken back.
    pub fn can_start_again(&self) -> bool {
        self.files.lock().unwrap().can_start_again()
    }

    /// Starts to write rows with these columns. If there are some from before in the file, they are gone.
    pub fn start(&self, columns: &[(String, Type)]) -> Result<Box<dyn Target + '_>> {
        Ok(match &self.to.format {
            CopyFormat::Csv(_) | CopyFormat::Json => Box::new(Lines::new(self)?),
            CopyFormat::Parquet(options) => Box::new(RowGroups::new(self, options, columns)?),
        })
    }

    /// How many bytes may wait for being written.
    fn most_waiting(&self) -> usize {
        (self.options.waiting * self.threads).min(self.memory.left() / 4)
    }

    /// Writes the rows of a result.
    pub fn add_rows(&self, to: &dyn Target, rows: &Rows, cancel: &Cancel) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let width = rows.width();
        let (mut tasks, mut room): (Vec<Vec<&[i64]>>, usize) = (vec![], 0);
        for piece in rows.pieces().flat_map(|piece| piece.chunks(ROWS_AT_ONCE * width)) {
            if piece.len() > room {
                tasks.push(vec![]);
                room = ROWS_AT_ONCE * width;
            }
            room -= piece.len();
            tasks.last_mut().expect("there's one").push(piece);
        }
        let threads = self.threads.min(tasks.len());
        let start = || Ok(to.writer(Stop::new(cancel), false));
        in_order(threads, tasks.into_iter().enumerate(), cancel, start, |writer, (number, pieces)| {
            writer.start_part(number);
            // Their strings are in memory for as long as the rows.
            pieces.into_iter().try_for_each(|piece| unsafe { writer.add(piece, width, rows.columns(), true) })?;
            writer.end_part()
        })?;
        Ok(())
    }

    /// All rows are there.
    pub fn finish(self) -> Result<()> {
        self.files.into_inner().unwrap().finish()
    }

    /// Adds something at the end of a file.
    fn write(&self, number: usize, bytes: &[u8]) -> Result<()> {
        let mut files = self.files.lock().unwrap();
        files.write(number, bytes, &self.partitions)?;
        // They keep it until the end.
        let (needed, reserved) = (files.needed(), self.reserved.load(Relaxed));
        if needed > reserved {
            self.memory.reserve(needed - reserved)?.keep();
            self.reserved.store(needed, Relaxed);
        }
        Ok(())
    }

    /// Whether lines have to be compressed before they are written.
    fn compresses(&self) -> bool {
        self.to.compression != Compression::None
    }

    fn has_partitions(&self) -> bool {
        self.to.partitions.is_some()
    }
}
