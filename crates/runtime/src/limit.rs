//! The limit for the memory of a query.

use crate::{Error, Result, broken::fail, schedule::Cancel};
use std::{
    cell::Cell,
    ops::{Deref, DerefMut},
    sync::{Arc, Condvar, Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::Duration,
};

/// How much memory a query takes for its groups, for rows that are sorted, for tables that are joined, for text that functions make, for reading
/// files, and for its result, over all threads.
pub struct QueryMemory {
    counter: Arc<Counter>,
    most: AtomicUsize,
    limit: usize,
    /// How much of the limit is only for writing something to disk. Otherwise, there could be nothing left for that, although it gives back much more.
    for_writing: AtomicUsize,
    /// What somebody has left for as long as the query needs it.
    left: Mutex<Vec<Vec<u8>>>,
}

/// How often a thread that waits looks if the query was cancelled.
pub const LOOK: Duration = Duration::from_millis(20);

/// What's in use. [IO threads](Later) can have it for longer than the query.
#[derive(Default)]
struct Counter {
    used: AtomicUsize,
    later: Mutex<AllLater>,
    changed: Condvar,
}

/// Everything that comes back without anybody doing something for it.
#[derive(Default)]
struct AllLater {
    count: usize,
    bytes: usize,
    /// See [`QueryMemory::cancel_waiting`].
    cancel: Option<Cancel>,
}

impl QueryMemory {
    pub fn new(limit: usize) -> Self {
        QueryMemory { counter: Arc::default(), most: AtomicUsize::new(0), limit, for_writing: AtomicUsize::new(0), left: Mutex::default() }
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// How much is in use.
    pub fn used(&self) -> usize {
        self.counter.used.load(Relaxed)
    }

    /// How much of that comes back [later](Later).
    pub fn later(&self) -> usize {
        self.counter.later.lock().unwrap().bytes
    }

    /// How much nobody has taken yet.
    pub fn left(&self) -> usize {
        self.limit_without_writing().saturating_sub(self.used())
    }

    /// The most that was in use at the same time.
    pub fn most(&self) -> usize {
        self.most.load(Relaxed)
    }

    /// Returns how much is in use after that.
    fn add(&self, bytes: usize) -> usize {
        let used = self.counter.used.fetch_add(bytes, Relaxed) + bytes;
        self.most.fetch_max(used, Relaxed);
        used
    }

    /// Whether at least so many percent of it are in use, without what's only for writing.
    pub fn is_over(&self, percent: usize) -> bool {
        self.used() >= self.limit_without_writing() / 100 * percent
    }

    /// Whether more than half of it is in use.
    pub fn is_scarce(&self) -> bool {
        self.used() > self.limit / 2
    }

    /// Everything that was left so far. It doesn't count anymore.
    pub fn take_left(&self) -> Vec<Vec<u8>> {
        let left = std::mem::take(&mut *self.left.lock().unwrap());
        self.counter.used.fetch_sub(left.iter().map(Vec::capacity).sum::<usize>(), Relaxed);
        left
    }

    /// Threads that wait for memory give up once this is cancelled. Without it, they always wait for everything that comes back [later](Later).
    pub fn cancel_waiting(&self, cancel: Option<&Cancel>) {
        self.counter.later.lock().unwrap().cancel = cancel.cloned();
    }

    /// From now on, this many bytes are only for [`Self::reserve_for_writing`].
    pub fn keep_for_writing(&self, bytes: usize) {
        self.for_writing.store(bytes, Relaxed);
    }

    fn limit_without_writing(&self) -> usize {
        self.limit - self.for_writing.load(Relaxed)
    }

    pub fn reserve(&self, bytes: usize) -> Result<Reservation<'_>> {
        self.take(bytes, self.limit_without_writing())?;
        Ok(Reservation { memory: self, bytes })
    }

    /// Only for what's gone as soon as it's written.
    pub fn reserve_for_writing(&self, bytes: usize) -> Result<Reservation<'_>> {
        self.take(bytes, self.limit)?;
        Ok(Reservation { memory: self, bytes })
    }

    fn take(&self, bytes: usize, limit: usize) -> Result<()> {
        if self.add(bytes) <= limit {
            return Ok(());
        }
        self.counter.used.fetch_sub(bytes, Relaxed);
        self.take_later(bytes, limit)
    }

    /// If there's too little memory, but some comes back later, that's worth waiting for. It never takes forever, because whoever has that memory only waits for the disk.
    #[cold]
    fn take_later(&self, bytes: usize, limit: usize) -> Result<()> {
        let mut is_there = false;
        self.wait_until(|| {
            is_there = self.add(bytes) <= limit;
            if !is_there {
                self.counter.used.fetch_sub(bytes, Relaxed);
            }
            is_there
        })?;
        if is_there { Ok(()) } else { Err(Error::QueryMemory(self.limit)) }
    }

    /// Waits until this is true, but only for as long as any memory comes back later.
    fn wait_until(&self, mut is_enough: impl FnMut() -> bool) -> Result<()> {
        let mut later = self.counter.later.lock().unwrap();
        // The lock is there meanwhile, so nothing can come back between looking and waiting.
        while !is_enough() && later.count > 0 {
            if later.cancel.as_ref().is_some_and(Cancel::is_cancelled) {
                return Err(Error::Cancelled);
            }
            later = self.counter.changed.wait_timeout(later, LOOK).unwrap().0;
        }
        Ok(())
    }

    /// The same until less than so many percent of it are in use.
    pub fn wait_below(&self, percent: usize) -> Result<()> {
        if self.is_over(percent) { self.wait_until(|| !self.is_over(percent)) } else { Ok(()) }
    }

    /// For something that isn't there yet.
    pub fn nothing(&self) -> Reservation<'_> {
        Reservation { memory: self, bytes: 0 }
    }

    /// For memory that stays for as long as the query runs, because it's used again for every batch. If that's too much, the query fails, but this
    /// doesn't return an error, see [`fail`].
    pub fn keep(&self, bytes: usize) {
        if bytes > 0 {
            self.take(bytes, self.limit_without_writing()).unwrap_or_else(|error| fail(error));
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
        self.memory.counter.used.fetch_sub(less, Relaxed);
        self.bytes -= less;
    }

    /// Puts both together.
    pub fn join(&mut self, other: Reservation<'a>) {
        self.bytes += other.keep();
    }

    /// For somebody who gives it back without waiting for anything but a disk, because others can wait for this memory then. That may be after the end of the query.
    pub fn for_later(self) -> Later {
        let counter = self.memory.counter.clone();
        let bytes = self.keep();
        {
            let mut later = counter.later.lock().unwrap();
            later.count += 1;
            later.bytes += bytes;
        }
        Later { counter, bytes }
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
        self.memory.counter.used.fetch_sub(self.bytes, Relaxed);
    }
}

/// A part of the memory that comes back without anybody doing something for it, such as rows on their way to the disk. It's given back on drop.
pub struct Later {
    counter: Arc<Counter>,
    bytes: usize,
}

impl Drop for Later {
    fn drop(&mut self) {
        let mut later = self.counter.later.lock().unwrap();
        later.count -= 1;
        later.bytes -= self.bytes;
        self.counter.used.fetch_sub(self.bytes, Relaxed);
        drop(later);
        self.counter.changed.notify_all();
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
        self.memory.keep(bytes);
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
        self.memory.counter.used.fetch_sub(self.bytes.get(), Relaxed);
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
        let used = |memory: &QueryMemory| memory.used();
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

    /// Whoever needs too much waits for what comes back, and fails once nothing does anymore.
    #[test]
    fn some_comes_back_later() {
        let (memory, cancel) = (QueryMemory::new(1000), Cancel::new());
        let mut first = memory.reserve(500).unwrap();
        first.join(memory.reserve(200).unwrap());
        let (first, second) = (first.for_later(), memory.reserve(200).unwrap().for_later());
        memory.cancel_waiting(Some(&cancel));
        assert_eq!((memory.used(), memory.later()), (900, 900));
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| memory.reserve(400).map(Reservation::keep));
            let too_much = scope.spawn(|| memory.reserve(1001).map(Reservation::keep));
            let below = scope.spawn(|| memory.wait_below(50));
            std::thread::sleep(Duration::from_millis(30));
            // That isn't enough for the first one.
            drop(second);
            std::thread::sleep(Duration::from_millis(30));
            assert!(!waiting.is_finished() && !too_much.is_finished());
            drop(first);
            assert!(matches!(waiting.join().unwrap(), Ok(400)));
            assert!(matches!(too_much.join().unwrap(), Err(Error::QueryMemory(1000))));
            below.join().unwrap().unwrap();
        });
        assert_eq!((memory.used(), memory.later()), (400, 0));
        // A part of it can be only for writing.
        memory.keep_for_writing(100);
        assert!(memory.left() == 500 && memory.reserve(501).is_err() && memory.reserve_for_writing(600).is_ok() && memory.reserve_for_writing(601).is_err());
        memory.keep_for_writing(0);
        // Without anything that comes back, nobody waits.
        assert!(matches!(memory.reserve(601), Err(Error::QueryMemory(1000))) && memory.wait_below(10).is_ok());
        // And not if the query is cancelled.
        let _never = memory.reserve(600).unwrap().for_later();
        cancel.cancel();
        assert!(matches!(memory.reserve(1), Err(Error::Cancelled)) && matches!(memory.wait_below(10), Err(Error::Cancelled)));
    }
}
