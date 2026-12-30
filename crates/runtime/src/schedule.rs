//! Gets data from storage to the threads that process it:
//!
//! ```text
//! IO tasks (Tokio) → ready queue → workers (our own threads)
//! ```
//!
//! IO tasks only start a read once there's room for it in the memory budget. Workers never wait for
//! anything but the queue.

use crate::{Error, Result, bound::{Bound, SharedBound, Start}, broken::catch, record::Record, storage::{Bytes, Storage}};
use crossbeam_channel::{Receiver, Sender};
use futures_util::{Stream, StreamExt};
use std::{
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    },
    thread::Scope,
};
use tokio::{
    sync::{Notify, Semaphore},
    task::JoinSet,
};

/// Stops a query. Clones belong to the same query.
#[derive(Clone, Default)]
pub struct Cancel(Arc<Signal>);

#[derive(Default)]
struct Signal {
    is_set: AtomicBool,
    notify: Notify,
    /// Another one that counts as well.
    outer: Option<Cancel>,
    /// Everything that runs for a query has this, so what it decides can be written down here.
    record: Option<Arc<Record>>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// One that's cancelled together with this one, but not the other way around. For something that can be tried again if it fails.
    pub(crate) fn inner(&self) -> Self {
        Cancel(Arc::new(Signal { outer: Some(self.clone()), record: self.0.record.clone(), ..Signal::default() }))
    }

    /// The same, with a record of what's decided from then on.
    pub(crate) fn recording(&self, record: Arc<Record>) -> Self {
        Cancel(Arc::new(Signal { outer: Some(self.clone()), record: Some(record), ..Signal::default() }))
    }

    /// Writes something down, if anyone wants to know.
    pub(crate) fn note(&self, text: impl FnOnce() -> String) {
        if let Some(record) = &self.0.record {
            record.note(text());
        }
    }

    pub fn cancel(&self) {
        self.0.is_set.store(true, Relaxed);
        self.0.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.is_set.load(Relaxed) || self.0.outer.as_ref().is_some_and(|outer| outer.is_cancelled())
    }

    pub async fn cancelled(&self) {
        let outer = async {
            match &self.0.outer {
                Some(outer) => Box::pin(outer.cancelled()).await,
                None => std::future::pending().await,
            }
        };
        let own = async {
            loop {
                // Created before looking at the flag, so that it can't miss a call in between.
                let notified = self.0.notify.notified();
                if self.0.is_set.load(Relaxed) {
                    return;
                }
                notified.await;
            }
        };
        tokio::select! {
            () = own => {}
            () = outer => {}
        }
    }
}

/// Ends one part of a query early. Either the whole query is cancelled, or this part has done enough, which
/// isn't an error. If it only needs the best rows, it can also skip some of the work before that. Clones belong
/// to the same part.
#[derive(Clone)]
pub struct Stop {
    cancel: Cancel,
    enough: Cancel,
    /// One for each key that decides which rows are the best ones.
    bounds: Arc<[SharedBound]>,
    end: Arc<AtomicUsize>,
    /// If a query reads several tables, the number that the first morsel of the current one has among those of all, and how many there were so
    /// far.
    first: Arc<AtomicUsize>,
    started: Arc<AtomicUsize>,
    /// If the first rows are enough: how many of them, and how many were found so far, also after others that aren't there yet.
    wanted: Arc<[AtomicUsize; 2]>,
}

impl Stop {
    pub fn new(cancel: &Cancel) -> Self {
        Stop::with_keys(cancel, 1)
    }

    /// For rows that can be among the best ones by any of several keys, see [`BestFirst`](compiler::BestFirst).
    pub fn with_keys(cancel: &Cancel, keys: usize) -> Self {
        let (end, bounds) = (Arc::new(AtomicUsize::new(usize::MAX)), (0..keys).map(|_| SharedBound::new()).collect());
        Stop { cancel: cancel.clone(), enough: Cancel::new(), bounds, end, first: Arc::default(), started: Arc::default(), wanted: Arc::default() }
    }

    /// See [`Cancel::note`].
    pub(crate) fn note(&self, text: impl FnOnce() -> String) {
        self.cancel.note(text);
    }

    /// Rows after this aren't good enough anymore, going by the key with this number. `None` rules out all of them.
    pub fn tighten(&self, key: usize, bound: Option<Bound>) {
        match bound {
            Some(bound) => self.bounds[key].tighten(bound),
            None => self.bounds[key].end(),
        }
    }

    /// The first word of the best bound that a thread has, if there's a single key.
    pub fn bound(&self) -> u64 {
        self.bounds[0].word()
    }

    /// Whether some rows may still be good enough, given the smallest start that they can have by each key. Without any, nothing is known about them.
    pub fn is_needed(&self, least: &[Start]) -> bool {
        least.is_empty() || least.iter().zip(&*self.bounds).any(|(least, bound)| bound.admits(least))
    }

    /// So many rows are enough.
    pub fn want(&self, rows: usize) {
        self.wanted[0].store(rows, Relaxed);
    }

    /// Some of these were found.
    pub fn found(&self, rows: usize) {
        self.wanted[1].fetch_add(rows, Relaxed);
    }

    /// How many rows are wanted, and how many of them were found so far. `None` if nobody knows that.
    pub fn progress(&self) -> Option<[usize; 2]> {
        let [wanted, found] = [0, 1].map(|number| self.wanted[number].load(Relaxed));
        (wanted > 0).then_some([wanted, found])
    }

    /// The morsels from here on are from the next table, and are numbered from 0 again. All of those before are done.
    pub fn start_table(&self) {
        self.first.store(self.started.load(Relaxed), Relaxed);
    }

    /// Returns the number that a morsel of the current table has among those of all tables.
    pub fn start_morsel(&self, morsel: usize) -> usize {
        let number = self.first.load(Relaxed) + morsel;
        self.started.fetch_max(number + 1, Relaxed);
        number
    }

    /// From the morsel with this number on, among those of all tables, no more rows are needed.
    pub fn end_at(&self, morsel: usize) {
        self.end.fetch_min(morsel, Relaxed);
    }

    /// The same with the number of a morsel in the current table.
    pub fn end_before(&self, morsel: usize) {
        self.end_at(self.first.load(Relaxed) + morsel);
    }

    /// Whether more rows of a morsel may be needed, going by its number in the current table.
    pub fn needs(&self, morsel: usize) -> bool {
        self.first.load(Relaxed) + morsel < self.end.load(Relaxed)
    }

    pub fn enough(&self) {
        self.enough.cancel();
    }

    /// Whether nothing more is needed. Not if the query was cancelled, which is an error.
    pub fn has_enough(&self) -> bool {
        self.enough.is_cancelled()
    }

    pub fn is_stopped(&self) -> bool {
        self.cancel.is_cancelled() || self.enough.is_cancelled()
    }

    pub(crate) async fn stopped(&self) {
        tokio::select! {
            () = self.cancel.cancelled() => {}
            () = self.enough.cancelled() => {}
        }
    }
}

/// How much memory fetched data may take, over all morsels that are being read, waiting or being
/// processed.
///
/// It starts small and grows with every morsel that's processed, up to a maximum. So a query that
/// stops early doesn't read far ahead.
pub struct Budget {
    permits: Arc<Semaphore>,
    /// In units of `UNIT` bytes, like the permits.
    size: AtomicUsize,
    max: usize,
    /// How many morsels were read.
    reads: AtomicUsize,
}

const UNIT: usize = 1024;

impl Budget {
    pub fn new(start: usize, max: usize) -> Arc<Self> {
        let (start, max) = (start.min(max).div_ceil(UNIT), max.div_ceil(UNIT));
        Arc::new(Budget { permits: Arc::new(Semaphore::new(start)), size: AtomicUsize::new(start), max, reads: AtomicUsize::new(0) })
    }

    pub fn reads(&self) -> usize {
        self.reads.load(Relaxed)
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

/// The byte ranges that a morsel needs, all from one file.
pub struct Fetch {
    /// The number of the morsel, in the order of the table.
    pub number: usize,
    pub file: Arc<dyn Storage>,
    pub ranges: Vec<Range<u64>>,
    /// Readable bytes after each range.
    pub padding: usize,
    /// The smallest start that its rows can have if they are sorted by each key. See [`Stop::is_needed`].
    pub least: Vec<Start>,
}

/// The bytes of a morsel. When it's dropped, its memory goes back to the budget.
pub struct Fetched {
    /// One for each range. The padding after them is readable, but not included.
    pub ranges: Vec<Bytes>,
    pool: Arc<BufferPool>,
    _reservation: Option<Reservation>,
}

impl Fetched {
    /// Bytes that don't come right from a file.
    pub fn new(bytes: Bytes, pool: Arc<BufferPool>, _reservation: Option<Reservation>) -> Fetched {
        Fetched { ranges: vec![bytes], pool, _reservation }
    }

    /// Its room in the budget, for what's made from it.
    pub fn take_reservation(&mut self) -> Option<Reservation> {
        self._reservation.take()
    }
}

impl Drop for Fetched {
    fn drop(&mut self) {
        let buffers = self.ranges.drain(..).filter_map(|r| if let Bytes::Buffer(buffer, _) = r { Some(buffer) } else { None });
        self.pool.0.lock().unwrap().extend(buffers);
    }
}

/// Reads one range after the other into the ready queue, several at once, as far as the budget
/// allows. `make` combines a morsel with its data. Stops when all are done or nothing more is needed.
pub async fn fetch_all<M: Send + 'static, R: Send + 'static>(
    morsels: impl Stream<Item = (M, Fetch)> + Send + 'static,
    make: fn(M, Fetched, Sender<Result<R>>) -> R,
    ready: Sender<Result<R>>,
    budget: Arc<Budget>,
    pool: Arc<BufferPool>,
    stop: Stop,
) {
    // Dropping this aborts all reads that aren't done.
    let mut reads = JoinSet::new();
    let all = async {
        let mut morsels = pin!(morsels);
        while let Some((morsel, fetch)) = morsels.next().await {
            // The next one can still be good by another key.
            if fetch.least.len() > 1 && !stop.is_needed(&fetch.least) {
                continue;
            }
            let reservation = budget.reserve(fetch.bytes()).await;
            if !stop.needs(fetch.number) || !stop.is_needed(&fetch.least) {
                if fetch.least.len() > 1 {
                    continue;
                }
                // They come in the order of the table, or with the best ones first, so the others aren't needed either.
                break;
            }
            let (ready, pool) = (ready.clone(), pool.clone());
            budget.reads.fetch_add(1, Relaxed);
            reads.spawn(async move {
                let fetched = fetch.run(pool, Some(reservation)).await.map(|fetched| make(morsel, fetched, ready.clone()));
                // Nobody is left to receive it if the workers have stopped.
                let _ = ready.send(fetched);
            });
            while let Some(read) = reads.try_join_next() {
                read.expect("reading doesn't panic");
            }
        }
        while let Some(read) = reads.join_next().await {
            read.expect("reading doesn't panic");
        }
    };
    tokio::select! {
        // Looks at this first, because a morsel that's done also makes room for the next read.
        biased;
        () = stop.stopped() => {}
        () = all => {}
    }
}

impl Fetch {
    /// How much memory it takes.
    pub fn bytes(&self) -> usize {
        self.ranges.iter().map(|r| (r.end - r.start) as usize + self.padding).sum()
    }

    pub async fn run(self, pool: Arc<BufferPool>, reservation: Option<Reservation>) -> Result<Fetched> {
        let Fetch { file, ranges, padding, .. } = self;
        let mut fetched: Vec<Option<Bytes>> = ranges.iter().map(|range| file.cached(range.clone(), padding)).collect();
        let len = |range: &Range<u64>| (range.end - range.start) as usize;
        let missing = ranges.iter().zip(&fetched).filter(|(_, bytes)| bytes.is_none());
        let missing = missing.map(|(range, _)| (range.clone(), pool.take(len(range) + padding))).collect();
        let mut buffers = file.read(missing).await.map_err(|source| Error::Io { name: file.name(), source })?.into_iter();
        for (range, bytes) in ranges.iter().zip(&mut fetched).filter(|(_, bytes)| bytes.is_none()) {
            *bytes = buffers.next().map(|mut buffer| {
                // If a file is broken, some of the padding can end up in a result. That may not be what another file left there.
                buffer[len(range)..].fill(0);
                Bytes::Buffer(buffer, len(range))
            });
        }
        let ranges = fetched.into_iter().map(|bytes| bytes.expect("all ranges were read")).collect();
        Ok(Fetched { ranges, pool, _reservation: reservation })
    }
}

/// Runs a function on several threads, which all take morsels from the queue, and returns their
/// results. The first error cancels the query.
pub fn run_workers<M: Send, S: Send>(
    threads: usize,
    ready: Receiver<Result<M>>,
    stop: &Stop,
    start: impl Fn() -> Result<S> + Sync,
    process: impl Fn(&mut S, M) -> Result<()> + Sync,
) -> Result<Vec<S>> {
    run_sharing(threads, threads, ready, stop, start, |state, morsel, _| process(state, morsel))
}

/// The same for morsels that can be split while they are processed. Only `first` threads start right away. The others, up to `most` of them, do if one that has a lot to do
/// [calls](Helpers::call) them.
pub fn run_sharing<M: Send, S: Send>(
    first: usize,
    most: usize,
    ready: Receiver<Result<M>>,
    stop: &Stop,
    start: impl Fn() -> Result<S> + Sync,
    process: impl Fn(&mut S, M, &Helpers) -> Result<()> + Sync,
) -> Result<Vec<S>> {
    let crew = Crew { ready, stop, start, process, waiting: AtomicUsize::new(0), left: AtomicUsize::new(most.saturating_sub(first)), states: Mutex::new(vec![]) };
    std::thread::scope(|scope| {
        if first <= 1 {
            // The thread that asks for the result has nothing else to do.
            crew.run_thread(scope);
        } else {
            (0..first).for_each(|_| crew.start_thread(scope));
        }
    });
    let (mut states, mut first) = (vec![], None);
    for (state, done) in crew.states.into_inner().unwrap() {
        match done.unwrap_or_else(|panic| resume_unwind(panic)) {
            Ok(()) => states.extend(state),
            // Threads that wait for something say that they were cancelled, but another one knows why.
            Err(error) => first = first.filter(|first| !matches!(first, Error::Cancelled)).or(Some(error)),
        }
    }
    match first {
        Some(error) => Err(error),
        None if stop.cancel.is_cancelled() => Err(Error::Cancelled),
        None => Ok(states),
    }
}

/// The threads of [`run_sharing`].
struct Crew<'a, M, S, A, P> {
    ready: Receiver<Result<M>>,
    stop: &'a Stop,
    start: A,
    process: P,
    /// How many of them wait for the queue, and how many haven't started.
    waiting: AtomicUsize,
    left: AtomicUsize,
    /// What each thread has at the end, and whether it has failed. Others can still use what's in there, such as texts of groups that they got from it. So it stays until all of them are
    /// done, also after an error.
    states: Mutex<Vec<(Option<S>, std::thread::Result<Result<()>>)>>,
}

impl<'a, M: Send, S: Send, A: Fn() -> Result<S> + Sync, P: Fn(&mut S, M, &Helpers) -> Result<()> + Sync> Crew<'a, M, S, A, P> {
    fn start_thread<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>) {
        scope.spawn(move || self.run_thread(scope));
    }

    fn run_thread<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>) {
        let mut state = None;
        let done = catch_unwind(AssertUnwindSafe(|| self.work(scope, &mut state)));
        if done.is_err() {
            self.stop.cancel.cancel();
        }
        self.states.lock().unwrap().push((state, done));
    }

    fn work<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, state: &mut Option<S>) -> Result<()> {
        let state = state.insert(catch(&self.start).inspect_err(|_| self.stop.cancel.cancel())?);
        let queued = || self.ready.len();
        let start_thread = || self.start_thread(scope);
        let helpers = Helpers { waiting: &self.waiting, left: &self.left, queued: &queued, start_thread: &start_thread };
        // The queue ends when the last sender is dropped, which also happens after stopping.
        while let Some(morsel) = self.next() {
            if self.stop.is_stopped() {
                break;
            }
            morsel.and_then(|morsel| catch(|| (self.process)(state, morsel, &helpers))).inspect_err(|_| self.stop.cancel.cancel())?;
        }
        Ok(())
    }

    fn next(&self) -> Option<Result<M>> {
        self.ready.try_recv().ok().or_else(|| {
            self.waiting.fetch_add(1, Relaxed);
            let next = self.ready.recv().ok();
            self.waiting.fetch_sub(1, Relaxed);
            next
        })
    }
}

/// Other threads that have nothing to do, or haven't even started.
pub struct Helpers<'a> {
    waiting: &'a AtomicUsize,
    left: &'a AtomicUsize,
    queued: &'a dyn Fn() -> usize,
    start_thread: &'a dyn Fn(),
}

impl Helpers<'_> {
    /// How many there are. Those that get something from the queue in a moment don't count.
    pub fn count(&self) -> usize {
        let (waiting, left) = (self.waiting.load(Relaxed), self.left.load(Relaxed));
        if waiting + left == 0 { 0 } else { (waiting + left).saturating_sub((self.queued)()) }
    }

    /// To be called after adding something to the queue. If there's more in it than threads that wait for something, others start.
    pub fn call(&self) {
        let missing = (self.queued)().saturating_sub(self.waiting.load(Relaxed));
        for _ in 0..missing {
            if self.left.try_update(Relaxed, Relaxed, |left| left.checked_sub(1)).is_ok() {
                (self.start_thread)();
            }
        }
    }
}

/// Runs a function for each task on several threads, and returns what each thread has at the end.
///
/// Debug builds start with the last task. Many tasks write to neighboring parts of the same memory. So if one of them writes a bit more than its own part, that
/// replaces something that's there already, and the tests notice it.
pub fn in_parallel<T: Send, S: Send>(
    threads: usize,
    tasks: impl Iterator<Item = T>,
    cancel: &Cancel,
    start: impl Fn() -> Result<S> + Sync,
    run: impl Fn(&mut S, T) -> Result<()> + Sync,
) -> Result<Vec<S>> {
    let (sender, ready) = crossbeam_channel::unbounded();
    let send = |task| sender.send(Ok(task)).expect("the queue is open");
    if cfg!(debug_assertions) { tasks.collect::<Vec<T>>().into_iter().rev().for_each(send) } else { tasks.for_each(send) }
    drop(sender);
    run_workers(threads, ready, &Stop::new(cancel), start, run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{BoxFuture, End};
    use std::{io, time::Duration};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
    }

    /// Others may still use what a thread has when it fails or panics.
    #[test]
    fn states_stay_until_all_threads_are_done() {
        struct State<'a>(&'a AtomicUsize);
        impl Drop for State<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Relaxed);
            }
        }
        for panics in [false, true] {
            let (cancel, dropped, seen) = (Cancel::new(), AtomicUsize::new(0), Mutex::new(vec![]));
            let (sender, ready) = crossbeam_channel::unbounded();
            // The first one waits for the second one, so they're in different threads.
            [false, true].into_iter().for_each(|fails| sender.send(Ok(fails)).unwrap());
            drop(sender);
            let process = |_: &mut State, fails: bool| {
                if fails {
                    if panics { resume_unwind(Box::new(())) } else { return Err(Error::QueryMemory(1)) }
                }
                while !cancel.is_cancelled() {
                    std::thread::yield_now();
                }
                std::thread::sleep(Duration::from_millis(50));
                seen.lock().unwrap().push(dropped.load(Relaxed));
                Ok(())
            };
            let result = catch_unwind(AssertUnwindSafe(|| run_workers(2, ready, &Stop::new(&cancel), || Ok(State(&dropped)), process).map(|states| states.len())));
            assert!(if panics { result.is_err() } else { matches!(result, Ok(Err(Error::QueryMemory(1)))) });
            assert_eq!((seen.into_inner().unwrap(), dropped.load(Relaxed)), (vec![0], 2));
        }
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
            let fetch = Fetch { number: 0, file: Arc::new(Ones), ranges: vec![10..20], padding: 64, least: vec![] };
            let fetched = fetch.run(pool, Some(Budget::new(UNIT, UNIT).reserve(1).await)).await.unwrap();
            let Bytes::Buffer(buffer, 10) = &fetched.ranges[0] else { panic!("it was read") };
            assert_eq!(buffer[..], [[1; 10].as_slice(), &[0; 64]].concat());
        });
    }

    #[test]
    fn enough_ends_the_work_without_an_error() {
        let (sender, ready) = crossbeam_channel::unbounded();
        (0..1000).for_each(|morsel| sender.send(Ok(morsel)).unwrap());
        drop(sender);
        let cancel = Cancel::new();
        let stop = Stop::new(&cancel);
        let process = |done: &mut usize, morsel| {
            *done += 1;
            if morsel == 10 {
                stop.enough();
            }
            Ok(())
        };
        let done: usize = run_workers(1, ready, &stop, || Ok(0), process).unwrap().iter().sum();
        assert_eq!(done, 11);
        assert!(!cancel.is_cancelled());
    }

    #[test]
    fn cancelling_wakes_up_everything_that_waits() {
        runtime().block_on(async {
            let cancel = Cancel::new();
            let waiting: Vec<_> = (0..3).map(|_| tokio::spawn({ let c = cancel.clone(); async move { c.cancelled().await } })).collect();
            tokio::task::yield_now().await;
            cancel.cancel();
            for task in waiting {
                task.await.unwrap();
            }
            // Also afterwards.
            cancel.cancelled().await;
        });
    }
}
