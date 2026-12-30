//! Writes rows that don't fit into memory to disk, and reads them again.
//!
//! ```text
//! a thread fills a chunk → its long texts are copied next to it → an IO thread writes both as a block
//! ```
//!
//! Rows are on disk as they are in memory. Only the addresses of their texts are wrong after reading them again, because everything is somewhere else then. But all texts of a
//! block are next to each other, so they have moved by the same number of bytes, which is added to each address. After that, generated code can use the rows as if they had never
//! been away.
//!
//! What waits for being written still counts as the query's memory. If that's too much, threads wait until some of it is done.

mod disk;
#[cfg(test)]
mod tests;

pub use disk::{Disk, Folder, Place};

use crate::{
    Error, Result,
    compress::deflate::Checksum,
    limit::{LOOK, QueryMemory, Reservation},
    schedule::Cancel,
};
use compiler::{TEXT_SLACK, Text};
use std::{
    collections::HashSet,
    io,
    ops::RangeInclusive,
    panic::{AssertUnwindSafe, catch_unwind},
    slice::{from_raw_parts, from_raw_parts_mut},
    sync::{Arc, Condvar, Mutex, MutexGuard, atomic::{AtomicU64, Ordering::Relaxed}},
    time::Duration,
};
use tokio::runtime::Handle;

/// What queries do that need more memory than they may take.
#[derive(Clone)]
pub struct SpillOptions {
    /// Where they put what doesn't fit. Without that, they fail.
    pub to: Option<Arc<dyn Place>>,
    /// They start with that once this much of their memory is in use, in percent. With 0, everything is written that can be.
    pub from: usize,
    /// How much memory a thread may at least take for what it reads again, in bytes. Below that, nothing is split any further, so that it never ends in tiny blocks. Then the query
    /// may fail for lack of memory.
    pub least: usize,
    /// The fewest and the most bytes that a thread collects for a block. Smaller ones would be slow to read, and larger ones take more memory for nothing.
    pub block: RangeInclusive<usize>,
}

impl Default for SpillOptions {
    fn default() -> Self {
        SpillOptions { to: None, from: 75, least: 4 << 20, block: 64 << 10..=512 << 10 }
    }
}

/// Blocks start at a multiple of this, so that the space of each one can be given back on its own.
const ALIGNMENT: u64 = 4096;

/// One in this many bytes of the memory limit may wait for being written.
const WAITING_SHARE: usize = 8;

/// This part of the memory limit is only for copies of texts that are about to be written.
const COPIES_SHARE: usize = 16;

/// Partitions take at least several times as long.
const MOMENT: Duration = Duration::from_micros(100);

/// What a part of a query has on disk. All of its threads share it, and once it's gone, so is everything that was written.
pub struct Spill<'a> {
    place: &'a dyn Place,
    /// Opened for the first block, because most queries never write any.
    disk: Mutex<Option<Arc<dyn Disk>>>,
    io: &'a Handle,
    memory: &'a QueryMemory,
    cancel: &'a Cancel,
    /// Where the next block goes, and how many bytes all of them have.
    end: AtomicU64,
    written: AtomicU64,
    waiting: Arc<Waiting>,
}

/// What IO threads still have to do.
#[derive(Default)]
struct Waiting {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Where the blocks start that aren't written yet, and how many bytes IO threads have of these.
    blocks: HashSet<u64>,
    bytes: usize,
    /// The first error. Nothing else is written after that.
    error: Option<(io::ErrorKind, String)>,
    /// Nobody needs any of it anymore.
    is_over: bool,
}

/// Some rows on disk.
#[derive(Debug)]
pub struct Block {
    start: u64,
    /// How many bytes the rows have, and their texts.
    rows: usize,
    texts: usize,
    /// The address of the first text when it was written.
    address: u64,
}

impl Block {
    /// How many bytes it takes, with everything that comes after the rows.
    pub fn len(&self) -> usize {
        self.rows + self.texts + CHECKSUM
    }
}

/// How many bytes the checksum has at the end of a block.
const CHECKSUM: usize = 8;

/// Some rows in memory. If they were on disk, their texts come after them.
pub struct Rows<'a> {
    pub memory: Vec<u64>,
    /// How many bytes they have. The rest of the memory can be anything.
    pub bytes: usize,
    pub reservation: Reservation<'a>,
}

/// How many 64-bit words a row has, and where the texts are among them. Without any, the size makes no difference.
#[derive(Clone, Copy)]
pub struct TextsAt<'b> {
    pub words: usize,
    pub at: &'b [usize],
}

impl TextsAt<'_> {
    /// Calls this with each text that isn't in the row itself.
    fn each(self, rows: &mut [u64], mut run: impl FnMut(&mut Text)) {
        if self.at.is_empty() {
            return;
        }
        for row in rows.chunks_exact_mut(self.words) {
            for at in self.at {
                let [first, rest] = [row[*at], row[at + 1]];
                let mut text = Text { first, rest };
                if text.has_address() {
                    run(&mut text);
                    row[at + 1] = text.rest;
                }
            }
        }
    }
}

impl<'a> Spill<'a> {
    pub fn new(place: &'a dyn Place, io: &'a Handle, memory: &'a QueryMemory, cancel: &'a Cancel) -> Self {
        memory.cancel_waiting(Some(cancel));
        memory.keep_for_writing(memory.limit() / COPIES_SHARE);
        Spill { place, disk: Mutex::new(None), io, memory, cancel, end: AtomicU64::new(0), written: AtomicU64::new(0), waiting: Arc::default() }
    }

    /// How many bytes were written so far.
    pub fn written(&self) -> u64 {
        self.written.load(Relaxed)
    }

    /// If at least so many percent of the memory are in use, waits until it's less, or until nothing is on its way to the disk anymore. Otherwise, a thread that has nothing to write
    /// could take what's left while others wait for a slow disk.
    pub fn wait_for_memory(&self, percent: usize) -> Result<()> {
        self.memory.wait_below(percent)?;
        // If the disk has a problem, that's the reason for everything that comes after it.
        self.wait_until(|_| true).map(drop)
    }

    /// For a thread that waits for others to free some memory.
    pub fn wait_a_moment(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        std::thread::sleep(MOMENT);
        Ok(())
    }

    /// Writes some rows as one block. All of their long texts are copied for that, so nobody has to keep them.
    ///
    /// # Safety
    /// The rows and their texts have to be there.
    pub unsafe fn write(&self, mut pieces: Vec<Rows<'a>>, texts: TextsAt) -> Result<Block> {
        let words = |rows: &mut Rows| {
            assert!(rows.bytes <= rows.memory.capacity() * 8);
            unsafe { from_raw_parts_mut(rows.memory.as_mut_ptr(), rows.bytes / 8) }
        };
        let disk = self.disk()?;
        let mut size = 0;
        pieces.iter_mut().for_each(|rows| texts.each(words(rows), |text| size += text.len()));
        let mut reservation = self.memory.reserve_for_writing(size)?;
        let mut copies: Vec<u8> = Vec::with_capacity(size);
        for rows in &mut pieces {
            texts.each(words(rows), |text| {
                let address = copies.as_ptr() as u64 + copies.len() as u64;
                copies.extend_from_slice(unsafe { text.bytes() });
                text.rest = address;
            });
        }

        let block = Block { rows: pieces.iter().map(|rows| rows.bytes).sum(), texts: copies.len(), address: copies.as_ptr() as u64, start: 0 };
        let without_reservation = |Rows { memory, bytes, reservation: own }| {
            reservation.join(own);
            (memory, bytes)
        };
        let pieces: Vec<(Vec<u64>, usize)> = pieces.into_iter().map(without_reservation).collect();
        let start = self.end.fetch_add((block.len() as u64).next_multiple_of(ALIGNMENT), Relaxed);
        self.written.fetch_add(block.len() as u64, Relaxed);
        let (bytes, waiting) = (block.len(), self.waiting.clone());
        // Even while it's waiting here, others can wait for its memory.
        let reservation = reservation.for_later();
        let mut state = self.wait_until(|state| state.bytes == 0 || state.bytes + bytes <= self.memory.limit() / WAITING_SHARE)?;
        state.bytes += bytes;
        state.blocks.insert(start);
        drop(state);
        self.io.spawn_blocking(move || {
            let is_needed = {
                let state = waiting.state.lock().unwrap();
                state.error.is_none() && !state.is_over
            };
            let mut parts: Vec<&[u8]> = pieces.iter().map(|(memory, bytes)| unsafe { from_raw_parts(memory.as_ptr().cast::<u8>(), *bytes) }).collect();
            parts.push(&copies);
            let checksum = checksum(start, &parts);
            parts.push(&checksum);
            // Whatever happens, others have to know that it's done.
            let write = || catch_unwind(AssertUnwindSafe(|| disk.write(start, &parts))).unwrap_or_else(|_| Err(io::Error::other("writing panicked")));
            if is_needed && let Err(error) = write() {
                waiting.state.lock().unwrap().error.get_or_insert((error.kind(), error.to_string()));
            }
            drop((pieces, copies));
            drop(reservation);
            let mut state = waiting.state.lock().unwrap();
            state.blocks.remove(&start);
            state.bytes -= bytes;
            drop(state);
            waiting.changed.notify_all();
        });
        Ok(Block { start, ..block })
    }

    /// Reads a block, and gives back its space on the disk. `texts` has to be the same as before.
    pub fn read(&self, block: Block, texts: TextsAt) -> Result<Rows<'a>> {
        drop(self.wait_until(|state| !state.blocks.contains(&block.start))?);
        let words = block.len().div_ceil(8) + TEXT_SLACK / 8;
        let reservation = self.memory.reserve(words * 8)?;
        let mut memory: Vec<u64> = vec![0; words];
        let all = unsafe { from_raw_parts_mut(memory.as_mut_ptr().cast::<u8>(), block.len()) };
        let disk = self.disk()?;
        disk.read(block.start, all).map_err(|error| self.error(error))?;
        let (rows, rest) = all.split_at(block.rows);
        let (own_texts, sum) = rest.split_at(block.texts);
        if checksum(block.start, &[rows, own_texts]) != sum {
            return Err(self.error(io::Error::new(io::ErrorKind::InvalidData, "the disk returned something else than what was written")));
        }
        disk.free(block.start..block.start + (block.len() as u64).next_multiple_of(ALIGNMENT));
        let moved = (own_texts.as_ptr() as u64).wrapping_sub(block.address);
        texts.each(&mut memory[..block.rows / 8], |text| text.rest = text.rest.wrapping_add(moved));
        Ok(Rows { memory, bytes: block.rows, reservation })
    }

    fn disk(&self) -> Result<Arc<dyn Disk>> {
        let mut disk = self.disk.lock().unwrap();
        if let Some(disk) = &*disk {
            return Ok(disk.clone());
        }
        let new = self.place.open().map_err(|error| self.error(error))?;
        Ok(disk.insert(new).clone())
    }

    fn error(&self, source: io::Error) -> Error {
        Error::Io { name: format!("spilling to {}", self.place.name()), source }
    }

    /// Waits for the IO threads until this is true.
    fn wait_until(&self, is_enough: impl Fn(&State) -> bool) -> Result<MutexGuard<'_, State>> {
        let mut state = self.waiting.state.lock().unwrap();
        loop {
            if let Some((kind, message)) = &state.error {
                return Err(self.error(io::Error::new(*kind, message.clone())));
            }
            if self.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            if is_enough(&state) {
                return Ok(state);
            }
            state = self.waiting.changed.wait_timeout(state, LOOK).unwrap().0;
        }
    }
}

impl Drop for Spill<'_> {
    fn drop(&mut self) {
        self.waiting.state.lock().unwrap().is_over = true;
        self.memory.cancel_waiting(None);
        self.memory.keep_for_writing(0);
    }
}

/// Of where a block starts as well, so that no other one is taken for it.
fn checksum(start: u64, parts: &[&[u8]]) -> [u8; CHECKSUM] {
    let mut checksum = Checksum::of(&start.to_le_bytes());
    parts.iter().for_each(|part| checksum.add(part));
    (checksum.value as u64).to_le_bytes()
}
