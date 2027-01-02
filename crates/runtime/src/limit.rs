//! The limit for the memory of a query.

use crate::{Error, Result, broken::fail, schedule::Cancel, spill::DiskUse};
pub use extension::{Buffer, Memory, ReadMemory};
use extension::grouped;
use std::{
    fmt,
    sync::{Arc, Condvar, Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
    time::Duration,
};

/// How much memory a query takes for its groups, for rows that are sorted, for tables that are joined, for text that functions make, for reading
/// files, and for its result, over all threads.
pub struct QueryMemory {
    counter: Arc<Counter>,
    most: AtomicUsize,
    /// How much of what's in use was [kept](Self::keep).
    kept: AtomicUsize,
    limit: usize,
    /// How much of the limit is only for writing something to disk. Otherwise, there could be nothing left for that, although it gives back much more.
    for_writing: AtomicUsize,
    must_fit: Mutex<Option<MustFit>>,
    disk_use: Arc<DiskUse>,
    /// The first problem of the disk that rows went to.
    disk_error: Mutex<Option<Error>>,
}

/// What has to fit into memory, although there's a disk for everything else.
#[derive(Clone, Debug, PartialEq)]
pub enum MustFit {
    /// A joined table with this name.
    Table(String),
    /// Window functions without `PARTITION BY` that can need any other row.
    Windows,
    /// Values of aggregates like `median` if there are no groups.
    Values,
    Recursion,
    /// So many rows that belong together.
    Rows(usize, &'static str),
}

impl fmt::Display for MustFit {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            MustFit::Table(name) => write!(f, "The joined table `{name}` has to fit there, because this kind of join can't use the disk"),
            MustFit::Windows => write!(f, "All rows have to fit there, because these window functions have no `PARTITION BY`. Only row numbers, ranks, running totals, and values of rows nearby can use the disk then, and only if all of them have the same order"),
            MustFit::Values => write!(f, "All values have to fit there, because there's no `GROUP BY` for this aggregate"),
            MustFit::Recursion => write!(f, "All rows of a `WITH RECURSIVE` have to fit there"),
            MustFit::Rows(count, of) => write!(f, "All {} rows {of} have to fit there", grouped(*count)),
        }
    }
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
    /// How many threads are [about to write](QueryMemory::writing) something.
    writing: usize,
    /// See [`QueryMemory::cancel_waiting`].
    cancel: Option<Cancel>,
}

impl QueryMemory {
    pub fn new(limit: usize) -> Self {
        QueryMemory { counter: Arc::default(), most: AtomicUsize::new(0), kept: AtomicUsize::new(0), limit, for_writing: AtomicUsize::new(0), must_fit: Mutex::default(), disk_use: DiskUse::new(0, None).into(), disk_error: Mutex::default() }
    }

    /// The same with a limit for what's on the disk, where others have some of it already.
    pub fn with_disk(self, used: u64, limit: Option<u64>) -> Self {
        QueryMemory { disk_use: DiskUse::new(used, limit).into(), ..self }
    }

    pub fn disk_use(&self) -> &Arc<DiskUse> {
        &self.disk_use
    }

    pub fn limit(&self) -> usize {
        self.limit
    }

    /// What can't go to disk of what runs right now.
    pub fn must_fit(&self) -> Option<MustFit> {
        self.must_fit.lock().unwrap().clone()
    }

    pub fn set_must_fit(&self, what: Option<MustFit>) {
        *self.must_fit.lock().unwrap() = what;
    }

    /// Does something that needs this. If it fails for lack of memory, the error says so.
    pub fn needs<T>(&self, what: impl Into<Option<MustFit>>, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let Some(what) = what.into() else { return run() };
        let before = self.must_fit.lock().unwrap().replace(what);
        let result = run();
        if !matches!(result, Err(Error::QueryMemory(_))) {
            self.set_must_fit(before);
        }
        result
    }

    /// If the disk has a problem, memory isn't given back anymore, or not in time. So if there's too little of it then, this is the reason.
    pub fn take_disk_error(&self) -> Option<Error> {
        self.disk_error.lock().unwrap().take()
    }

    pub fn set_disk_error(&self, error: Error) {
        self.disk_error.lock().unwrap().get_or_insert(error);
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

    /// Returns whether there was so much left.
    fn add(&self, bytes: usize, limit: usize) -> bool {
        let before = self.counter.used.try_update(Relaxed, Relaxed, |used| Some(used + bytes).filter(|used| *used <= limit));
        before.inspect(|before| _ = self.most.fetch_max(before + bytes, Relaxed)).is_ok()
    }

    /// Whether at least so many percent of it are in use, without what's only for writing.
    pub fn is_over(&self, percent: usize) -> bool {
        self.used() >= self.limit_without_writing() / 100 * percent
    }

    /// Whether more than half of it is in use.
    pub fn is_scarce(&self) -> bool {
        self.used() > self.limit / 2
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
        self.take(bytes)?;
        Ok(Reservation { memory: self, bytes })
    }

    /// Only for what's gone as soon as it's written. It never waits for other threads that write something, because these may need memory for that as well.
    pub fn reserve_for_writing(&self, bytes: usize) -> Result<Reservation<'_>> {
        self.take_or(bytes, self.limit, false)?;
        Ok(Reservation { memory: self, bytes })
    }

    /// As long as this is there, others that need memory wait for this thread, because it's about to give back a lot by writing something. Until then, it may only take what's
    /// [for writing](Self::reserve_for_writing).
    pub fn writing(&self) -> Writing<'_> {
        self.counter.later.lock().unwrap().writing += 1;
        Writing(&self.counter)
    }

    fn take(&self, bytes: usize) -> Result<()> {
        self.take_or(bytes, self.limit_without_writing(), true)
    }

    fn take_or(&self, bytes: usize, limit: usize, waits_for_writing: bool) -> Result<()> {
        if self.add(bytes, limit) { Ok(()) } else { self.take_later(bytes, limit, waits_for_writing) }
    }

    /// If there's too little memory, but some comes back later, that's worth waiting for. It never takes forever, because whoever has that memory only waits for the disk.
    #[cold]
    fn take_later(&self, bytes: usize, limit: usize, waits_for_writing: bool) -> Result<()> {
        let mut is_there = false;
        self.wait_until(waits_for_writing, || {
            is_there = self.add(bytes, limit);
            is_there
        })?;
        if is_there { Ok(()) } else { Err(Error::QueryMemory(self.limit)) }
    }

    /// Waits until this is true, but only for as long as any memory comes back later. That can include what other threads are about to write.
    fn wait_until(&self, waits_for_writing: bool, mut is_enough: impl FnMut() -> bool) -> Result<()> {
        let mut later = self.counter.later.lock().unwrap();
        // The lock is there meanwhile, so nothing can come back between looking and waiting.
        while !is_enough() && (later.count > 0 || waits_for_writing && later.writing > 0) {
            if later.cancel.as_ref().is_some_and(Cancel::is_cancelled) {
                return Err(Error::Cancelled);
            }
            later = self.counter.changed.wait_timeout(later, LOOK).unwrap().0;
        }
        Ok(())
    }

    /// The same until less than so many percent of it are in use.
    pub fn wait_below(&self, percent: usize) -> Result<()> {
        if self.is_over(percent) { self.wait_until(false, || !self.is_over(percent)) } else { Ok(()) }
    }

    /// For something that isn't there yet.
    pub fn nothing(&self) -> Reservation<'_> {
        Reservation { memory: self, bytes: 0 }
    }

    /// For memory that stays for as long as the query runs, because it's used again for every batch. If that's too much, the query fails, but this
    /// doesn't return an error, see [`fail`].
    pub fn keep(&self, bytes: usize) {
        if bytes > 0 {
            self.take(bytes).unwrap_or_else(|error| fail(error));
            self.kept.fetch_add(bytes, Relaxed);
        }
    }

    /// How much of that counts until the end of the query.
    pub fn kept(&self) -> usize {
        self.kept.load(Relaxed)
    }

    /// For a [reservation](Reservation::keep) that's gone without that.
    pub fn give_back_reserved(&self, bytes: usize) {
        self.counter.used.fetch_sub(bytes, Relaxed);
    }

    /// For whoever knows that some of it is gone earlier.
    pub fn give_back_kept(&self, bytes: usize) {
        self.kept.fetch_sub(bytes, Relaxed);
        self.counter.used.fetch_sub(bytes, Relaxed);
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

    /// Doesn't give it back on drop, but with [`QueryMemory::give_back_reserved`].
    pub fn keep(self) -> usize {
        let bytes = self.bytes;
        std::mem::forget(self);
        bytes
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

/// See [`QueryMemory::writing`].
pub struct Writing<'a>(&'a Counter);

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        self.0.later.lock().unwrap().writing -= 1;
        self.0.changed.notify_all();
    }
}

impl Memory for QueryMemory {
    fn take(&self, bytes: usize) -> extension::Result<()> {
        QueryMemory::take(self, bytes)?;
        self.kept.fetch_add(bytes, Relaxed);
        Ok(())
    }

    fn give_back(&self, bytes: usize) {
        self.give_back_kept(bytes);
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
        // A thread that's about to write something gives back memory soon. But others that do so as well don't wait for it, because it could wait for them, too.
        let writing = memory.writing();
        assert!(memory.reserve_for_writing(601).is_err() && memory.wait_below(10).is_ok());
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| memory.reserve(601).map(Reservation::keep));
            std::thread::sleep(Duration::from_millis(30));
            assert!(!waiting.is_finished());
            memory.give_back_reserved(400);
            drop(writing);
            assert!(matches!(waiting.join().unwrap(), Ok(601)));
        });
        // And not if the query is cancelled.
        let _never = memory.reserve(399).unwrap().for_later();
        cancel.cancel();
        assert!(matches!(memory.reserve(1), Err(Error::Cancelled)) && matches!(memory.wait_below(10), Err(Error::Cancelled)));
    }
}
