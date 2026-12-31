//! Reading what the parts of a table need, ahead of the threads that go through them. A format only says which bytes these are.

use crate::{Error, FileBytes, Result, Start, Storage};
use std::{
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::sync::Semaphore;

/// What a part of a table needs, all from one file. Or how much data it [brings along](Fetch::brought).
pub struct Fetch {
    /// The number of the part. If the table has an order, the parts are numbered in it.
    pub number: usize,
    /// If there are any ranges.
    pub file: Option<Arc<dyn Storage>>,
    pub ranges: Vec<Range<u64>>,
    /// Readable bytes after each range.
    pub padding: usize,
    /// The first start that its rows can have by each [key](crate::BestRows). Without any, nothing is known about them.
    pub least: Vec<Start>,
    /// How many bytes it has without fetching any.
    pub brought: usize,
}

impl Fetch {
    pub fn new(number: usize, file: Arc<dyn Storage>, ranges: Vec<Range<u64>>, padding: usize) -> Fetch {
        Fetch { number, ranges, padding, least: vec![], file: Some(file), brought: 0 }
    }

    /// For a part that has its data already, such as from a server. So many bytes count like those that are fetched, until the part is dropped, and the engine only asks for the next part once
    /// there's room.
    pub fn brought(number: usize, bytes: usize) -> Fetch {
        Fetch { number, ranges: vec![], padding: 0, least: vec![], file: None, brought: bytes }
    }

    /// How much memory it takes.
    pub fn bytes(&self) -> usize {
        self.brought + self.ranges.iter().map(|r| (r.end - r.start) as usize + self.padding).sum::<usize>()
    }

    pub async fn run(self, pool: Arc<BufferPool>, reservation: Option<Reservation>) -> Result<Fetched> {
        let Fetch { file, ranges, padding, .. } = self;
        let Some(file) = file else { return Ok(Fetched::nothing(pool, reservation)) };
        let mut fetched: Vec<Option<FileBytes>> = ranges.iter().map(|range| file.cached(range.clone(), padding)).collect();
        let len = |range: &Range<u64>| (range.end - range.start) as usize;
        let missing = ranges.iter().zip(&fetched).filter(|(_, bytes)| bytes.is_none());
        let missing = missing.map(|(range, _)| (range.clone(), pool.take(len(range) + padding))).collect();
        let mut buffers = file.read(missing).await.map_err(|source| Error::Io { name: file.name(), source })?.into_iter();
        for (range, bytes) in ranges.iter().zip(&mut fetched).filter(|(_, bytes)| bytes.is_none()) {
            *bytes = buffers.next().map(|mut buffer| {
                // If a file is broken, some of the padding can end up in a result. That may not be what another file left there.
                buffer[len(range)..].fill(0);
                FileBytes::Buffer(buffer, len(range))
            });
        }
        let ranges = fetched.into_iter().map(|bytes| bytes.expect("all ranges were read")).collect();
        Ok(Fetched { ranges, pool, _reservation: reservation })
    }
}

/// What was read for a part. When it's dropped, its memory goes back to the budget.
pub struct Fetched {
    /// One for each range. The padding after them is readable, but not included.
    pub ranges: Vec<FileBytes>,
    pool: Arc<BufferPool>,
    _reservation: Option<Reservation>,
}

impl Fetched {
    /// Bytes that don't come right from a file.
    pub fn new(bytes: FileBytes, pool: Arc<BufferPool>, _reservation: Option<Reservation>) -> Fetched {
        Fetched { ranges: vec![bytes], pool, _reservation }
    }

    /// Only room in the budget, for something that others also have.
    pub fn nothing(pool: Arc<BufferPool>, _reservation: Option<Reservation>) -> Fetched {
        Fetched { ranges: vec![], pool, _reservation }
    }

    /// Its room in the budget, for what's made from it.
    pub fn take_reservation(&mut self) -> Option<Reservation> {
        self._reservation.take()
    }
}

impl Drop for Fetched {
    fn drop(&mut self) {
        let buffers = self.ranges.drain(..).filter_map(|r| if let FileBytes::Buffer(buffer, _) = r { Some(buffer) } else { None });
        self.pool.0.lock().unwrap().extend(buffers);
    }
}

/// How much memory fetched data may take, over all parts that are being read, waiting or being processed.
///
/// It starts small and grows with every part that's processed, up to a maximum. So a query that stops early doesn't read far ahead.
pub struct Budget {
    permits: Arc<Semaphore>,
    /// In units of `UNIT` bytes, like the permits.
    size: AtomicUsize,
    max: usize,
    /// See [`Self::reads`].
    reads: AtomicUsize,
}

const UNIT: usize = 1024;

impl Budget {
    pub fn new(start: usize, max: usize) -> Arc<Self> {
        let (start, max) = (start.min(max).div_ceil(UNIT), max.div_ceil(UNIT));
        Arc::new(Budget { permits: Arc::new(Semaphore::new(start)), size: AtomicUsize::new(start), max, reads: AtomicUsize::new(0) })
    }

    /// How many parts were read.
    pub fn reads(&self) -> usize {
        self.reads.load(Relaxed)
    }

    pub fn count_read(&self) {
        self.reads.fetch_add(1, Relaxed);
    }

    /// Waits until there's room. Something that's larger than the whole budget gets all of it.
    pub async fn reserve(self: &Arc<Self>, bytes: usize) -> Reservation {
        let units = bytes.div_ceil(UNIT).min(self.size.load(Relaxed));
        let permits = self.permits.acquire_many(units as u32).await.expect("the budget is never closed");
        permits.forget();
        Reservation { budget: self.clone(), units }
    }

    /// The same if there's room right now.
    pub fn try_reserve(self: &Arc<Self>, bytes: usize) -> Option<Reservation> {
        let units = bytes.div_ceil(UNIT);
        self.permits.try_acquire_many(units as u32).ok()?.forget();
        Some(Reservation { budget: self.clone(), units })
    }
}

/// A part of the budget, which is given back on drop.
pub struct Reservation {
    budget: Arc<Budget>,
    units: usize,
}

impl Reservation {
    /// Gives back what's more than this many bytes.
    pub fn shrunk_to(mut self, bytes: usize) -> Self {
        let less = self.units.saturating_sub(bytes.div_ceil(UNIT));
        self.units -= less;
        self.budget.permits.add_permits(less);
        self
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let Budget { permits, size, max, .. } = &*self.budget;
        let before = size.try_update(Relaxed, Relaxed, |size| Some((size + self.units).min(*max))).unwrap();
        permits.add_permits(self.units + (before + self.units).min(*max) - before);
    }
}

/// Buffers that aren't in use. New ones cost page faults, so it's worth keeping them.
#[derive(Default)]
pub struct BufferPool(Mutex<Vec<Vec<u8>>>);

impl BufferPool {
    /// A buffer of the given length, with any contents.
    pub fn take(&self, len: usize) -> Vec<u8> {
        let mut buffers = self.0.lock().unwrap();
        // The smallest one that's large enough, or else the largest.
        let fitting = buffers.iter().enumerate().filter(|(_, b)| b.capacity() >= len).min_by_key(|(_, b)| b.capacity());
        let best = fitting.or_else(|| buffers.iter().enumerate().max_by_key(|(_, b)| b.capacity())).map(|(i, _)| i);
        let mut buffer = best.map_or(vec![], |i| buffers.swap_remove(i));
        drop(buffers);
        if buffer.capacity() < len {
            // Growing it would copy what's in there.
            buffer = Vec::with_capacity(len);
        }
        buffer.resize(len, 0);
        buffer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoxFuture, End};
    use std::io;
    use tokio::runtime::{Builder, Runtime};

    fn runtime() -> Runtime {
        Builder::new_current_thread().build().unwrap()
    }

    #[test]
    fn budget_grows_up_to_its_maximum() {
        runtime().block_on(async {
            let budget = Budget::new(10 * UNIT, 25 * UNIT);
            let available = || budget.permits.available_permits();
            let a = budget.reserve(4 * UNIT).await;
            let b = budget.reserve(5 * UNIT + 1).await;
            assert_eq!(available(), 0);
            drop(a);
            assert_eq!(available(), 8);
            drop(b);
            assert_eq!(available(), 20);
            // More than there is.
            let all = budget.reserve(100 * UNIT).await;
            assert_eq!(available(), 0);
            drop(all);
            assert_eq!(available(), 25);
        });
    }

    /// Buffers are used again, so they can have something from another file.
    #[test]
    fn nothing_else_comes_after_a_range() {
        struct Ones;
        impl Storage for Ones {
            fn name(&self) -> String {
                "ones".into()
            }

            fn read_end(&self, _: usize) -> BoxFuture<io::Result<End>> {
                unreachable!("only ranges are read")
            }

            fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
                let fill = |(range, mut buffer): (Range<u64>, Vec<u8>)| {
                    buffer[..(range.end - range.start) as usize].fill(1);
                    buffer
                };
                Box::pin(async move { Ok(ranges.into_iter().map(fill).collect()) })
            }
        }
        runtime().block_on(async {
            let pool = Arc::new(BufferPool(Mutex::new(vec![vec![7; 200]])));
            let fetch = Fetch::new(0, Arc::new(Ones), vec![10..20], 64);
            let fetched = fetch.run(pool, Some(Budget::new(UNIT, UNIT).reserve(1).await)).await.unwrap();
            let FileBytes::Buffer(buffer, 10) = &fetched.ranges[0] else { panic!("it was read") };
            assert_eq!(buffer[..], [[1; 10].as_slice(), &[0; 64]].concat());
        });
    }
}
