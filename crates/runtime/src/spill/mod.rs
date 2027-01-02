//! Writes rows that don't fit into memory to disk, and reads them again.
//!
//! ```text
//! a thread fills a chunk → its long texts are copied next to each other → rows are split into bytes → zstd, if there's time → an IO thread writes the block
//! ```
//!
//! After reading a block, its rows are the same as before. Only the addresses of their texts are wrong, because everything is somewhere else then. But all texts of a block are next to
//! each other, so they have moved by the same number of bytes, which is added to each address. After that, generated code can use the rows as if they had never been away.
//!
//! How blocks get smaller is in [`packed`].
//!
//! What waits for being written still counts as the query's memory. If that's too much, threads wait until some of it is done.

mod chosen;
mod disk;
mod packed;
pub mod parts;
mod space;
#[cfg(test)]
mod tests;

pub use chosen::Chosen;
pub use disk::{Disk, Folder, Place};

use crate::{
    Error, Result,
    compress::deflate::Checksum,
    limit::{LOOK, QueryMemory, Reservation},
    schedule::Cancel,
    text::Texts,
};
use compiler::{Bytes, TEXT_SLACK};
pub use space::DiskUse;
use space::Space;
use std::{
    collections::HashSet,
    io,
    ops::{Deref, RangeInclusive},
    panic::{AssertUnwindSafe, catch_unwind},
    slice::{from_raw_parts, from_raw_parts_mut},
    sync::{Arc, Condvar, Mutex, MutexGuard, atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed}},
    time::{Duration, Instant},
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
    pub zstd: UseZstd,
    /// How many bytes a query may have there at the same time. That's about what it still needs. Once a block was read, its space is used again, or goes back to the system soon after.
    pub limit: Option<u64>,
}

/// When blocks are compressed with zstd.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum UseZstd {
    /// If the disk is busy with other blocks for at least as long as that takes. Then it costs nothing.
    IfBusy,
    Always,
    Never,
}

impl Default for SpillOptions {
    fn default() -> Self {
        SpillOptions { to: None, from: 75, least: 4 << 20, block: 64 << 10..=512 << 10, zstd: UseZstd::IfBusy, limit: None }
    }
}

/// Blocks start at a multiple of this, so that none of them shares a page with another one.
const ALIGNMENT: u64 = 4096;

/// One in this many bytes of the memory limit may wait for being written.
const WAITING_SHARE: usize = 8;

/// This part of the memory limit is only for copies of texts that are about to be written.
const COPIES_SHARE: usize = 16;

/// Partitions take at least several times as long.
const MOMENT: Duration = Duration::from_micros(100);

/// What a part of a query has on disk. All of its threads share it.
pub struct Spill<'a> {
    store: Arc<Store>,
    memory: &'a QueryMemory,
    cancel: Cancel,
    /// Whether the query keeps some memory for writing because of this one.
    is_first: bool,
}

/// Everything that was written, for a part of a query or for its stored results. Once it's gone, so is the file.
pub struct Store {
    place: Arc<dyn Place>,
    /// Opened for the first block, because most queries never write any.
    disk: Mutex<Option<Arc<dyn Disk>>>,
    io: Handle,
    zstd: UseZstd,
    space: Arc<Mutex<Space>>,
    /// Of the whole query.
    disk_use: Arc<DiskUse>,
    /// How many bytes all blocks had in memory, and how many were written.
    before: AtomicU64,
    written: AtomicU64,
    waiting: Arc<Waiting>,
    /// How much was compressed with zstd, and how many nanoseconds that took.
    compressed: [AtomicU64; 2],
    /// How many of the next blocks don't try zstd, because it hardly helped before.
    without: AtomicUsize,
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
    /// How many of them are being written, and since when that hasn't been counted in `disk`.
    writing: usize,
    since: Option<Instant>,
    disk: Speed,
    /// The first error. Nothing else is written or read after that.
    error: Option<(io::ErrorKind, String)>,
    /// Nobody needs any of it anymore.
    is_over: bool,
}

/// How many bytes something can do in some time.
#[derive(Clone, Copy, Default)]
struct Speed {
    bytes: f64,
    seconds: f64,
}

impl Speed {
    fn add(&mut self, bytes: usize, time: Duration) {
        self.bytes += bytes as f64;
        self.seconds += time.as_secs_f64();
        // What happened some time ago counts less and less.
        if self.seconds > 1.0 {
            (self.bytes, self.seconds) = (self.bytes / 2.0, self.seconds / 2.0);
        }
    }

    /// Whether so many bytes take it longer than it takes the other one to do its own. Without having done anything so far, it isn't slow.
    fn is_busy_for(self, waiting: usize, other: Speed, bytes: usize) -> bool {
        self.bytes > 0.0 && waiting as f64 / self.bytes * self.seconds > bytes as f64 / other.bytes * other.seconds
    }
}

/// Our zstd makes about so much of a block in a second. That's what's expected before the first one was measured.
const ZSTD_SPEED: u64 = 200 << 20;

/// After a block that zstd hardly made smaller, this many don't try it.
const SKIPPED_BLOCKS: usize = 30;

/// How a block is on disk.
#[derive(Clone, Copy, Debug)]
struct Form {
    /// How many bytes it has there, and before zstd, if that was used.
    stored: usize,
    before_zstd: Option<usize>,
    /// Whether the rows are split, and come after the texts.
    is_split: bool,
}

impl Form {
    /// How much space it takes.
    fn size(self) -> u64 {
        (self.stored as u64).next_multiple_of(ALIGNMENT)
    }
}

/// Some rows on disk.
#[derive(Clone, Debug)]
pub struct Block {
    start: u64,
    form: Form,
    /// How many bytes the rows have, and their texts.
    rows: usize,
    texts: usize,
    /// The address of the first text when it was written.
    address: u64,
}

impl Block {
    /// How many bytes its rows have, without their texts.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// How many bytes it takes in memory, with everything that comes after the rows.
    pub fn len(&self) -> usize {
        self.rows + self.texts + CHECKSUM
    }
}

/// How many bytes the checksum has at the end of a block.
const CHECKSUM: usize = 8;

/// Some rows in memory, with their texts. If they were on disk, these come after them.
pub struct Rows<'a> {
    pub memory: Vec<u64>,
    /// How many bytes they have. The rest of the memory can be anything.
    pub bytes: usize,
    pub reservation: Reservation<'a>,
    /// What else has to be there for as long as they are, because their texts are in it.
    pub texts: Option<Arc<Texts<'a>>>,
}

impl Rows<'_> {
    /// The rows as they are, without the texts.
    pub fn words(&self) -> &[u64] {
        assert!(self.bytes <= self.memory.capacity() * 8);
        unsafe { from_raw_parts(self.memory.as_ptr(), self.bytes / 8) }
    }
}

/// How many bytes a row has, and where the texts are, in 64-bit words.
#[derive(Clone, Copy)]
pub struct TextsAt<'b> {
    pub size: usize,
    pub at: &'b [usize],
}

impl TextsAt<'_> {
    /// Calls this with each text that isn't in the row itself.
    fn each(self, rows: &mut [u64], mut run: impl FnMut(&mut Bytes)) {
        if self.at.is_empty() {
            return;
        }
        for row in rows.chunks_exact_mut(self.size / 8) {
            for at in self.at {
                let [first, rest] = [row[*at], row[at + 1]];
                let mut text = Bytes { first, rest };
                if text.has_address() {
                    run(&mut text);
                    row[at + 1] = text.rest;
                }
            }
        }
    }
}

impl Store {
    pub fn new(place: Arc<dyn Place>, zstd: UseZstd, io: &Handle, memory: &QueryMemory) -> Arc<Self> {
        Arc::new(Store {
            place,
            disk: Mutex::new(None),
            io: io.clone(),
            zstd,
            space: Arc::default(),
            disk_use: memory.disk_use().clone(),
            before: AtomicU64::new(0),
            written: AtomicU64::new(0),
            waiting: Arc::default(),
            compressed: [ZSTD_SPEED / 100, 10_000_000].map(AtomicU64::new),
            without: AtomicUsize::new(0),
        })
    }

    /// How many bytes were written so far, and how many these had in memory.
    pub fn written(&self) -> [u64; 2] {
        [&self.written, &self.before].map(|bytes| bytes.load(Relaxed))
    }

    /// How many bytes are on the disk now.
    pub fn on_disk(&self) -> u64 {
        self.space.lock().unwrap().used()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        self.waiting.state.lock().unwrap().is_over = true;
        self.disk_use.give_back(self.on_disk());
    }
}

impl Deref for Spill<'_> {
    type Target = Store;

    fn deref(&self) -> &Store {
        &self.store
    }
}

impl<'a> Spill<'a> {
    pub fn new(place: Arc<dyn Place>, zstd: UseZstd, io: &Handle, memory: &'a QueryMemory, cancel: &Cancel) -> Self {
        memory.cancel_waiting(Some(cancel));
        memory.keep_for_writing(memory.limit() / COPIES_SHARE);
        Spill { store: Store::new(place, zstd, io, memory), memory, cancel: cancel.clone(), is_first: true }
    }

    /// For what's there for longer than a part of the query.
    pub fn of(store: &Arc<Store>, memory: &'a QueryMemory, cancel: &Cancel) -> Self {
        Spill { store: store.clone(), memory, cancel: cancel.clone(), is_first: false }
    }

    pub fn store(&self) -> &Arc<Store> {
        &self.store
    }

    pub fn memory(&self) -> &'a QueryMemory {
        self.memory
    }

    /// Whether a block with this many bytes can be compressed before the disk is done with what it has to do already. If the disk is that slow, reading fewer bytes later helps as well.
    /// Only a few blocks try it if it hardly makes them smaller.
    fn has_time(&self, bytes: usize) -> bool {
        match self.zstd {
            UseZstd::Always => true,
            UseZstd::Never => false,
            UseZstd::IfBusy if self.without.try_update(Relaxed, Relaxed, |blocks| blocks.checked_sub(1)).is_ok() => false,
            UseZstd::IfBusy => {
                let [done, nanoseconds] = self.compressed.each_ref().map(|number| number.load(Relaxed) as f64);
                let state = self.waiting.state.lock().unwrap();
                state.disk.is_busy_for(state.bytes, Speed { bytes: done, seconds: nanoseconds / 1e9 }, bytes)
            }
        }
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
        let _writing = self.memory.writing();
        let words = |rows: &mut Rows| {
            assert!(rows.bytes <= rows.memory.capacity() * 8);
            unsafe { from_raw_parts_mut(rows.memory.as_mut_ptr(), rows.bytes / 8) }
        };
        let disk = self.disk()?;
        let (mut of_texts, mut of_rows) = (0, 0);
        for rows in &mut pieces {
            of_rows += rows.bytes;
            texts.each(words(rows), |text| of_texts += text.len());
        }
        // There's room for everything, so nothing in there moves.
        let most = of_texts + packed::most_bytes(of_rows, texts.size);
        let mut reservation = self.memory.reserve_for_writing(most)?;
        let mut packed: Vec<u8> = Vec::with_capacity(most);
        let address = packed.as_ptr() as u64;
        // Texts come first, because rows are only split once they have the new addresses.
        for rows in &mut pieces {
            texts.each(words(rows), |text| {
                let next = address + packed.len() as u64;
                packed.extend_from_slice(unsafe { text.bytes() });
                text.rest = next;
            });
        }
        let parts: Vec<(*const u8, usize)> = pieces.iter().filter(|rows| rows.bytes > 0).map(|rows| (rows.memory.as_ptr().cast(), rows.bytes)).collect();
        let is_split = !parts.is_empty() && unsafe { packed::split(&parts, texts.size, &mut packed) };
        let mut form = Form { stored: 0, before_zstd: None, is_split };
        if self.has_time(packed.len() + if is_split { 0 } else { of_rows }) {
            if !is_split {
                parts.iter().for_each(|(rows, bytes)| packed.extend_from_slice(unsafe { from_raw_parts(*rows, *bytes) }));
            }
            // That's only worth it if there's memory for both at the same time.
            if let Ok(_for_both) = self.memory.reserve_for_writing(packed.len() / 2) {
                let start = Instant::now();
                let smaller = packed::compress(&packed);
                self.compressed[0].fetch_add(packed.len() as u64, Relaxed);
                self.compressed[1].fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
                match smaller {
                    Some(smaller) => {
                        form.before_zstd = Some(packed.len());
                        packed = smaller;
                    }
                    None => self.without.store(SKIPPED_BLOCKS, Relaxed),
                }
            }
            if !is_split && form.before_zstd.is_none() {
                packed.truncate(of_texts);
            }
        }
        // If the rows are still needed, they come first, so that they can be read right to where they belong.
        let mut rows = vec![];
        if is_split || form.before_zstd.is_some() {
            drop(pieces);
        } else {
            for Rows { memory, bytes, reservation: own, .. } in pieces {
                reservation.join(own);
                rows.push((memory, bytes));
            }
        }
        packed.shrink_to_fit();
        reservation.shrink_to(packed.capacity() + rows.iter().map(|(memory, _)| memory.capacity() * 8).sum::<usize>());

        form.stored = packed.len() + rows.iter().map(|(_, bytes)| bytes).sum::<usize>() + CHECKSUM;
        if let Err(limit) = self.disk_use.take(form.size()) {
            // Others can fail for lack of memory before they notice.
            self.memory.set_disk_error(Error::DiskLimit(limit));
            return Err(Error::DiskLimit(limit));
        }
        let block = Block { rows: of_rows, texts: of_texts, address, start: self.space.lock().unwrap().take(form.size()), form };
        self.before.fetch_add(block.len() as u64, Relaxed);
        self.written.fetch_add(form.stored as u64, Relaxed);
        let (start, bytes, waiting) = (block.start, form.stored, self.waiting.clone());
        // Even while it's waiting here, others can wait for its memory.
        let reservation = reservation.for_later();
        let mut state = self.wait_until(|state| state.bytes == 0 || state.bytes + bytes <= self.memory.limit() / WAITING_SHARE)?;
        state.bytes += bytes;
        state.blocks.insert(start);
        drop(state);
        self.io.spawn_blocking(move || {
            let is_needed = {
                let mut state = waiting.state.lock().unwrap();
                state.writing += 1;
                state.since.get_or_insert_with(Instant::now);
                state.error.is_none() && !state.is_over
            };
            let mut parts: Vec<&[u8]> = rows.iter().map(|(memory, bytes)| unsafe { from_raw_parts(memory.as_ptr().cast::<u8>(), *bytes) }).collect();
            parts.push(&packed);
            let checksum = checksum(start, &parts);
            parts.push(&checksum);
            // Whatever happens, others have to know that it's done.
            let write = || catch_unwind(AssertUnwindSafe(|| disk.write(start, &parts))).unwrap_or_else(|_| Err(io::Error::other("writing panicked")));
            if is_needed && let Err(error) = write() {
                waiting.state.lock().unwrap().error.get_or_insert((error.kind(), error.to_string()));
            }
            drop((rows, packed));
            drop(reservation);
            let mut state = waiting.state.lock().unwrap();
            state.blocks.remove(&start);
            state.bytes -= bytes;
            // Several can be written at the same time, so this is how long the disk was busy since the last one was done.
            let now = Instant::now();
            state.writing -= 1;
            let next = (state.writing > 0).then_some(now);
            if let Some(since) = std::mem::replace(&mut state.since, next) {
                state.disk.add(bytes, now - since);
            }
            drop(state);
            waiting.changed.notify_all();
        });
        Ok(block)
    }

    /// Reads a block, and gives back its space on the disk. `texts` has to be the same as before.
    pub fn read(&self, block: Block, texts: TextsAt) -> Result<Rows<'a>> {
        let rows = self.read_again(&block, texts)?;
        let gaps = self.space.lock().unwrap().give_back(block.start, block.form.size());
        self.disk_use.give_back(block.form.size());
        if !gaps.is_empty() {
            let (disk, space, waiting) = (self.disk()?, self.space.clone(), self.waiting.clone());
            self.io.spawn_blocking(move || {
                // Once the query is done, the whole file is about to be gone.
                gaps.iter().take_while(|_| !waiting.state.lock().unwrap().is_over).for_each(|(start, size)| disk.free(*start..start + size));
                let mut space = space.lock().unwrap();
                gaps.into_iter().for_each(|(start, size)| space.add(start, size));
            });
        }
        Ok(rows)
    }

    /// The same for a block that somebody needs another time.
    pub fn read_again(&self, block: &Block, texts: TextsAt) -> Result<Rows<'a>> {
        drop(self.wait_until(|state| !state.blocks.contains(&block.start))?);
        let Block { start, form, rows: of_rows, texts: of_texts, address } = *block;
        let len = of_rows + of_texts;
        // What generated code reads after a text, and what zstd writes after its end.
        let words = len.div_ceil(8) + TEXT_SLACK.max(packed::SLACK) / 8;
        let reservation = self.memory.reserve(words * 8)?;
        let mut memory: Vec<u64> = vec![0; words];
        let all = memory.as_mut_ptr().cast::<u8>();
        let disk = self.disk()?;
        let read = |bytes: &mut [u8]| {
            let is_same = |bytes: &[u8]| {
                let (content, sum) = bytes.split_at(form.stored - CHECKSUM);
                checksum(start, &[content]) == sum
            };
            let result = disk.read(start, bytes).and_then(|()| is_same(bytes).then_some(()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the disk returned something else than what was written")));
            result.map_err(|error| {
                // Others can stop as well.
                self.waiting.state.lock().unwrap().error.get_or_insert((error.kind(), error.to_string()));
                self.error(error)
            })
        };
        if form.is_split || form.before_zstd.is_some() {
            let _for_both = self.memory.reserve(form.stored + form.before_zstd.unwrap_or(0) + 2 * packed::SLACK)?;
            let mut packed = vec![0; form.stored + packed::SLACK];
            read(&mut packed[..form.stored])?;
            if let Some(len) = form.before_zstd {
                let mut larger = Vec::with_capacity(len + packed::SLACK);
                unsafe {
                    packed::decompress(&packed[..form.stored - CHECKSUM], larger.as_mut_ptr(), len);
                    larger.set_len(len);
                }
                packed = larger;
            }
            unsafe {
                let of_rest = packed.as_ptr().add(of_texts);
                if form.is_split {
                    packed::join(of_rest, texts.size, of_rows / texts.size, all);
                } else {
                    of_rest.copy_to_nonoverlapping(all, of_rows);
                }
                packed.as_ptr().copy_to_nonoverlapping(all.add(of_rows), of_texts);
            }
        } else {
            read(unsafe { from_raw_parts_mut(all, form.stored) })?;
        }
        let moved = (all as u64 + of_rows as u64).wrapping_sub(address);
        texts.each(&mut memory[..of_rows / 8], |text| text.rest = text.rest.wrapping_add(moved));
        Ok(Rows { memory, bytes: of_rows, reservation, texts: None })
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

    /// Waits until everything was written that is on its way.
    pub fn wait_until_written(&self) -> Result<()> {
        self.wait_until(|state| state.blocks.is_empty()).map(drop)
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
        if let Some((kind, message)) = &self.waiting.state.lock().unwrap().error {
            self.memory.set_disk_error(self.error(io::Error::new(*kind, message.clone())));
        }
        if self.is_first {
            self.memory.cancel_waiting(None);
            self.memory.keep_for_writing(0);
        }
    }
}

/// Of where a block starts as well, so that no other one is taken for it.
fn checksum(start: u64, parts: &[&[u8]]) -> [u8; CHECKSUM] {
    let mut checksum = Checksum::of(&start.to_le_bytes());
    parts.iter().for_each(|part| checksum.add(part));
    (checksum.value as u64).to_le_bytes()
}
