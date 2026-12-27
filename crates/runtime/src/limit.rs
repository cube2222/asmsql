//! The limit for the memory of a query.

use crate::{Error, Result, broken::fail};
use std::sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}};

/// How much memory a query takes for its groups, for rows that are sorted, for tables that are joined, for text that functions make, and for its
/// result, over all threads.
pub struct QueryMemory {
    used: AtomicUsize,
    limit: usize,
    /// What somebody has left for as long as the query needs it.
    left: Mutex<Vec<Vec<u8>>>,
}

impl QueryMemory {
    pub fn new(limit: usize) -> Self {
        QueryMemory { used: AtomicUsize::new(0), limit, left: Mutex::default() }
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
        let used = self.used.fetch_add(bytes, Relaxed) + bytes;
        if used > self.limit { Err(Error::QueryMemory(self.limit)) } else { Ok(reservation) }
    }

    /// For memory that stays for as long as the query runs, because it's used again for every batch. If that's too much, the query fails, but this
    /// doesn't return an error, see [`fail`].
    pub fn keep(&self, bytes: usize) {
        if bytes > 0 && self.used.fetch_add(bytes, Relaxed) + bytes > self.limit {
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

    /// Doesn't give it back on drop.
    fn keep(self) -> usize {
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
