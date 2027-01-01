//! Counting memory, so that a query doesn't need more than it may.
//!
//! Files say how large everything in them is, and nobody has to trust that. So whatever depends on it has to be counted before there's memory for it, best with a [`Buffer`]. What's always small
//! doesn't matter.

use crate::{Result, fail};
use std::{
    cell::Cell,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

/// The memory that a query may have.
pub trait Memory: Sync {
    /// It's an error if that's more than the query may have.
    fn take(&self, bytes: usize) -> Result<()>;

    fn give_back(&self, bytes: usize);
}

/// Without a limit, for tests and programs that don't count it.
pub struct Unlimited;

impl Memory for Unlimited {
    fn take(&self, _: usize) -> Result<()> {
        Ok(())
    }

    fn give_back(&self, _: usize) {}
}

/// Some of it, which is given back on drop.
pub struct Taken<'a> {
    memory: &'a dyn Memory,
    bytes: usize,
}

impl<'a> Taken<'a> {
    pub fn new(bytes: usize, memory: &'a dyn Memory) -> Result<Self> {
        memory.take(bytes)?;
        Ok(Taken { memory, bytes })
    }

    /// For something that isn't there yet.
    pub fn nothing(memory: &'a dyn Memory) -> Self {
        Taken { memory, bytes: 0 }
    }

    /// For something that was [kept](Self::keep), but goes away before the end of the statement.
    pub fn kept(bytes: usize, memory: &'a dyn Memory) -> Self {
        Taken { memory, bytes }
    }

    /// Takes more, if this is more than before.
    pub fn grow_to(&mut self, bytes: usize) -> Result<()> {
        if bytes > self.bytes {
            self.memory.take(bytes - self.bytes)?;
            self.bytes = bytes;
        }
        Ok(())
    }

    /// It counts until the end of the statement, because something stays there that long.
    pub fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Taken<'_> {
    fn drop(&mut self) {
        self.memory.give_back(self.bytes);
    }
}

/// What a thread needs for reading a table, apart from what's in the file. It's given back once the thread is done. If it's too much, the query fails, see
/// [`fail`].
pub struct ReadMemory<'a> {
    memory: &'a dyn Memory,
    bytes: Cell<usize>,
    /// How much of it is for decompressing zstd. A thread has a single decoder for all columns, which keeps its memory.
    decoder: Cell<usize>,
    /// No other one has the same.
    number: usize,
}

impl<'a> ReadMemory<'a> {
    pub fn new(memory: &'a dyn Memory) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        ReadMemory { memory, bytes: Cell::new(0), decoder: Cell::new(0), number: NEXT.fetch_add(1, Relaxed) }
    }

    pub fn add(&self, bytes: usize) {
        if bytes > 0 {
            self.memory.take(bytes).unwrap_or_else(|error| fail(error));
        }
        self.bytes.set(self.bytes.get() + bytes);
    }

    /// Before a page with this many bytes is decompressed from zstd.
    pub fn count_decoder(&self, bytes: usize) {
        self.add(bytes.saturating_sub(self.decoder.get()));
        self.decoder.set(bytes.max(self.decoder.get()));
    }
}

impl Drop for ReadMemory<'_> {
    fn drop(&mut self) {
        self.memory.give_back(self.bytes.get());
    }
}

/// How many bytes of a buffer count for whoever uses it at the moment. The engine keeps buffers for the next query, and one that needs less than the query
/// before shouldn't fail because of what's still there.
#[derive(Default)]
pub struct Counted {
    bytes: usize,
    by: usize,
}

impl Counted {
    /// Has to be called before there's more in the buffer.
    #[inline(always)]
    pub fn grow_to(&mut self, bytes: usize, memory: &ReadMemory) {
        if bytes > self.bytes || self.by != memory.number {
            self.grow(bytes, memory);
        }
    }

    #[cold]
    fn grow(&mut self, bytes: usize, memory: &ReadMemory) {
        let before = if self.by == memory.number { self.bytes } else { 0 };
        *self = Counted { bytes, by: memory.number };
        memory.add(bytes - before);
    }
}

/// Values that are used again for the next page or batch, where a file decides how many there are.
pub struct Buffer<T> {
    values: Vec<T>,
    pub counted: Counted,
}

impl<T> Default for Buffer<T> {
    fn default() -> Self {
        Buffer { values: vec![], counted: Counted::default() }
    }
}

impl<T> Buffer<T> {
    /// Makes room for this many values. Has to be called before they are added.
    pub fn make_room(&mut self, len: usize, memory: &ReadMemory) {
        let before = self.values.capacity();
        // It should rarely have to grow.
        let room = if len > before { len.max(2 * before) } else { len };
        self.counted.grow_to(room * size_of::<T>(), memory);
        if len > before {
            self.values.reserve_exact(room - self.values.len());
        }
    }
}

impl<T> Deref for Buffer<T> {
    type Target = Vec<T>;

    fn deref(&self) -> &Vec<T> {
        &self.values
    }
}

impl<T> DerefMut for Buffer<T> {
    fn deref_mut(&mut self) -> &mut Vec<T> {
        &mut self.values
    }
}
