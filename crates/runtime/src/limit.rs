//! The limit for the memory of a query.

use crate::{Error, Result, broken::fail};
use std::{
    cell::Cell,
    ops::{Deref, DerefMut},
    sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
};

/// How much memory a query takes for its groups, for rows that are sorted, for tables that are joined, for text that functions make, for reading
/// files, and for its result, over all threads.
pub struct QueryMemory {
    used: AtomicUsize,
    most: AtomicUsize,
    limit: usize,
    /// What somebody has left for as long as the query needs it.
    left: Mutex<Vec<Vec<u8>>>,
}

impl QueryMemory {
    pub fn new(limit: usize) -> Self {
        QueryMemory { used: AtomicUsize::new(0), most: AtomicUsize::new(0), limit, left: Mutex::default() }
    }

    /// How much nobody has taken yet.
    pub fn left(&self) -> usize {
        self.limit.saturating_sub(self.used.load(Relaxed))
    }

    /// The most that was in use at the same time.
    pub fn most(&self) -> usize {
        self.most.load(Relaxed)
    }

    /// Returns how much is in use after that.
    fn add(&self, bytes: usize) -> usize {
        let used = self.used.fetch_add(bytes, Relaxed) + bytes;
        self.most.fetch_max(used, Relaxed);
        used
    }

    /// Whether more than half of it is in use.
    pub fn is_scarce(&self) -> bool {
        self.used.load(Relaxed) > self.limit / 2
    }

    /// Everything that was left so far. It doesn't count anymore.
    pub fn take_left(&self) -> Vec<Vec<u8>> {
        let left = std::mem::take(&mut *self.left.lock().unwrap());
        self.used.fetch_sub(left.iter().map(Vec::capacity).sum::<usize>(), Relaxed);
        left
    }

    pub fn reserve(&self, bytes: usize) -> Result<Reservation<'_>> {
        let reservation = Reservation { memory: self, bytes };
        let used = self.add(bytes);
        if used > self.limit { Err(Error::QueryMemory(self.limit)) } else { Ok(reservation) }
    }

    /// For something that isn't there yet.
    pub fn nothing(&self) -> Reservation<'_> {
        Reservation { memory: self, bytes: 0 }
    }

    /// For memory that stays for as long as the query runs, because it's used again for every batch. If that's too much, the query fails, but this
    /// doesn't return an error, see [`fail`].
    pub fn keep(&self, bytes: usize) {
        if bytes > 0 && self.add(bytes) > self.limit {
            fail(Error::QueryMemory(self.limit));
        }
    }
}

impl<'a> Reservation<'a> {
    /// The same for this many bytes, if they are more than before.
    pub fn grow_to(&mut self, bytes: usize) -> Result<()> {
        if bytes > self.bytes {
            self.bytes += self.memory.reserve(bytes - self.bytes)?.keep();
        }
        Ok(())
    }

    /// Takes a part of it. Unlike [`QueryMemory::reserve`], no other thread notices, so that's faster.
    pub fn split(&mut self, bytes: usize) -> Reservation<'a> {
        self.bytes = self.bytes.checked_sub(bytes).expect("it has so much");
        Reservation { memory: self.memory, bytes }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Gives back a part of it, if it's more than this.
    pub fn shrink_to(&mut self, bytes: usize) {
        let less = self.bytes.saturating_sub(bytes);
        self.memory.used.fetch_sub(less, Relaxed);
        self.bytes -= less;
    }

    /// Doesn't give it back on drop.
    pub fn keep(self) -> usize {
        let bytes = self.bytes;
        std::mem::forget(self);
        bytes
    }

    /// Leaves memory that this is about until someone [takes](QueryMemory::take_left) it. It still counts.
    pub fn leave(self, memory: Vec<u8>) {
        self.memory.left.lock().unwrap().push(memory);
        std::mem::forget(self);
    }
}

/// A part of the memory, which is given back on drop.
pub struct Reservation<'a> {
    memory: &'a QueryMemory,
    bytes: usize,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.memory.used.fetch_sub(self.bytes, Relaxed);
    }
}

/// What a thread needs for reading a table, apart from what's in the file. It's given back once the thread is done. If it's too much, the query fails, see
/// [`QueryMemory::keep`].
pub struct ReadMemory<'a> {
    memory: &'a QueryMemory,
    bytes: Cell<usize>,
    /// How much of it is for decompressing zstd. A thread has a single decoder for all columns, which keeps its memory.
    decoder: Cell<usize>,
    /// No other one has the same.
    number: usize,
}

impl<'a> ReadMemory<'a> {
    pub fn new(memory: &'a QueryMemory) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        ReadMemory { memory, bytes: Cell::new(0), decoder: Cell::new(0), number: NEXT.fetch_add(1, Relaxed) }
    }

    pub fn add(&self, bytes: usize) {
        self.bytes.set(self.bytes.get() + bytes);
        self.memory.keep(bytes);
    }

    /// Before a page with this many bytes is decompressed from zstd.
    pub fn count_decoder(&self, bytes: usize) {
        self.add(bytes.saturating_sub(self.decoder.get()));
        self.decoder.set(bytes.max(self.decoder.get()));
    }
}

impl Drop for ReadMemory<'_> {
    fn drop(&mut self) {
        self.memory.used.fetch_sub(self.bytes.get(), Relaxed);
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

/// For tests that aren't about memory.
#[cfg(test)]
pub fn unlimited() -> &'static ReadMemory<'static> {
    Box::leak(Box::new(ReadMemory::new(Box::leak(Box::new(QueryMemory::new(usize::MAX))))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::broken::catch;

    #[test]
    fn buffers_count_for_one_query_after_the_other() {
        let mut buffer = Buffer::<u32>::default();
        let used = |memory: &QueryMemory| memory.used.load(Relaxed);
        let first = QueryMemory::new(1000);
        {
            let reading = ReadMemory::new(&first);
            buffer.make_room(100, &reading);
            buffer.make_room(50, &reading);
            assert_eq!(used(&first), 400);
            // At least twice as much as before.
            buffer.make_room(101, &reading);
            assert_eq!((used(&first), buffer.capacity()), (800, 200));
            assert!(matches!(catch(|| Ok(buffer.make_room(300, &reading))), Err(Error::QueryMemory(1000))));
            assert_eq!(buffer.capacity(), 200);
        }
        assert_eq!(used(&first), 0);
        // Another one only counts what it needs itself, also with less memory.
        let second = QueryMemory::new(500);
        let reading = ReadMemory::new(&second);
        buffer.make_room(20, &reading);
        assert_eq!(used(&second), 80);
        buffer.make_room(30, &reading);
        assert_eq!(used(&second), 120);
        for (bytes, expected) in [(200, 320), (100, 320), (250, 370)] {
            reading.count_decoder(bytes);
            assert_eq!(used(&second), expected);
        }
    }
}
