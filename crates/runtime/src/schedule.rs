//! Gets data from storage to the threads that process it:
//!
//! ```text
//! IO tasks (Tokio) → ready queue → workers (our own threads)
//! ```
//!
//! IO tasks only start a read once there's room for it in the memory budget. Workers never wait for
//! anything but the queue.

use crate::{Error, Result, bound::{Bound, SharedBound, Start}, broken::catch, record::Record, storage::{FileBytes, Storage}};
use crossbeam_channel::{Receiver, Sender, TryRecvError, select};
use futures_util::{Stream, StreamExt};
use std::{
    ops::Range,
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::{Relaxed, SeqCst}},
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

/// Reads one range after the other into the ready queue, several at once, as far as the budget
/// allows. `make` combines a morsel with its data. Stops when all are done or nothing more is needed.
pub async fn fetch_all<M: Send + 'static, R: Send + 'static>(
    morsels: impl Stream<Item = (M, Fetch)> + Send + 'static,
    make: fn(M, Fetched) -> R,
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
                let fetched = fetch.run(pool, Some(reservation)).await.map(|fetched| make(morsel, fetched));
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

/// Runs a function on several threads, which all take morsels from the queue, and returns their
/// results. The first error cancels the query.
pub fn run_workers<M: Send, S: Send>(
    threads: usize,
    ready: Receiver<Result<M>>,
    stop: &Stop,
    start: impl Fn() -> Result<S> + Sync,
    process: impl Fn(&mut S, M) -> Result<()> + Sync,
) -> Result<Vec<S>> {
    run_sharing(threads, threads, ready, stop, start, |state, morsel, _, _| process(state, morsel))
}

/// The same for morsels that can be split while they are processed. A thread that has a lot to do gives some of it away with the last argument of `process`, and then
/// [calls](Helpers::call) others.
///
/// Only `first` threads start right away. The others, up to `most` of them, do once they're called. When the queue has ended, threads that have nothing to do end as well, and can be
/// started again. If they waited until the last one is done, all of them would have to be woken up and ended at once, which took 1.3% of the time of short queries with 8 cores.
pub fn run_sharing<M: Send, S: Send>(
    first: usize,
    most: usize,
    ready: Receiver<Result<M>>,
    stop: &Stop,
    start: impl Fn() -> Result<S> + Sync,
    process: impl Fn(&mut S, M, &Helpers, &dyn Fn(M)) -> Result<()> + Sync,
) -> Result<Vec<S>> {
    let left = AtomicUsize::new(most.saturating_sub(first));
    let crew = Crew { ready, given: crossbeam_channel::unbounded(), stop, start, process, waiting: AtomicUsize::new(0), left, states: Mutex::new(vec![]) };
    std::thread::scope(|scope| {
        if first <= 1 {
            // The thread that asks for the result has nothing else to do.
            crew.run_thread(scope, None);
        } else {
            (0..first).for_each(|_| _ = scope.spawn(|| crew.run_thread(scope, None)));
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
    /// What threads gave away. Whoever does that also takes from here before it ends, so nothing is left.
    given: (Sender<M>, Receiver<M>),
    stop: &'a Stop,
    start: A,
    process: P,
    /// How many of them wait for one of the queues, and how many haven't started or have ended.
    waiting: AtomicUsize,
    left: AtomicUsize,
    /// What each thread has at the end, and whether it has failed. Others can still use what's in there, such as texts of groups that they got from it. So it stays until all of them are
    /// done, also after an error. A thread that starts later goes on with one of these.
    states: Mutex<Vec<(Option<S>, std::thread::Result<Result<()>>)>>,
}

impl<'a, M: Send, S: Send, A: Fn() -> Result<S> + Sync, P: Fn(&mut S, M, &Helpers, &dyn Fn(M)) -> Result<()> + Sync> Crew<'a, M, S, A, P> {
    /// Goes on with the state of a thread that has ended. If there's none, it starts with a new one, which the first threads always do: some of them have to take over something.
    fn run_thread<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, mut state: Option<S>) {
        loop {
            let done = catch_unwind(AssertUnwindSafe(|| self.work(scope, &mut state)));
            if done.is_err() {
                self.stop.cancel.cancel();
            }
            let has_failed = !matches!(done, Ok(Ok(())));
            self.states.lock().unwrap().push((state, done));
            if has_failed || self.stop.is_stopped() {
                return;
            }
            // From here on, others can start this one again. One of them may have given something away just before that, when there was nobody to call.
            self.left.fetch_add(1, SeqCst);
            if self.given.1.is_empty() || !take_one(&self.left) {
                return;
            }
            state = self.state_of_another();
        }
    }

    /// What a thread has left behind that ended because it had nothing to do.
    fn state_of_another(&self) -> Option<S> {
        let mut states = self.states.lock().unwrap();
        let found = states.iter().position(|(state, done)| state.is_some() && matches!(done, Ok(Ok(()))))?;
        states.swap_remove(found).0
    }

    /// Works until there's nothing left to do.
    fn work<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>, state: &mut Option<S>) -> Result<()> {
        let state = match state {
            Some(state) => state,
            None => state.insert(catch(&self.start).inspect_err(|_| self.stop.cancel.cancel())?),
        };
        let queued = || self.ready.len() + self.given.1.len();
        let start_thread = || _ = scope.spawn(|| self.run_thread(scope, self.state_of_another()));
        let helpers = Helpers { waiting: &self.waiting, left: &self.left, queued: &queued, start_thread: &start_thread };
        let give = |morsel| self.given.0.send(morsel).expect("the queue is open");
        while let Some(morsel) = self.next() {
            if self.stop.is_stopped() {
                break;
            }
            morsel.and_then(|morsel| catch(|| (self.process)(state, morsel, &helpers, &give))).inspect_err(|_| self.stop.cancel.cancel())?;
        }
        Ok(())
    }

    /// The next morsel, if there is one or can still be one.
    fn next(&self) -> Option<Result<M>> {
        loop {
            // The queue ends when the last sender is dropped, which also happens after stopping.
            let has_ended = match self.ready.try_recv() {
                Ok(morsel) => return Some(morsel),
                Err(error) => error == TryRecvError::Disconnected,
            };
            if let Ok(given) = self.given.1.try_recv() {
                return Some(Ok(given));
            }
            if has_ended {
                return None;
            }
            self.waiting.fetch_add(1, SeqCst);
            let next = select! {
                recv(self.ready) -> next => next.ok(),
                recv(self.given.1) -> next => next.ok().map(Ok),
            };
            self.waiting.fetch_sub(1, SeqCst);
            if next.is_some() {
                return next;
            }
        }
    }
}

/// Other threads that have nothing to do, whether they wait for something, have ended, or haven't even started.
pub struct Helpers<'a> {
    waiting: &'a AtomicUsize,
    left: &'a AtomicUsize,
    queued: &'a dyn Fn() -> usize,
    start_thread: &'a dyn Fn(),
}

impl Helpers<'_> {
    /// How many there are. Those that get something from a queue in a moment don't count.
    pub fn count(&self) -> usize {
        let (waiting, left) = (self.waiting.load(Relaxed), self.left.load(Relaxed));
        if waiting + left == 0 { 0 } else { (waiting + left).saturating_sub((self.queued)()) }
    }

    /// To be called after giving something away. If there's more to do than threads that wait for something, others start.
    pub fn call(&self) {
        // A thread that stops waiting looks into the queue after that. So it either still counts here, or it has seen what's in there.
        let missing = (self.queued)().saturating_sub(self.waiting.load(SeqCst));
        for _ in 0..missing {
            if take_one(self.left) {
                (self.start_thread)();
            }
        }
    }
}

/// Whether there was one left.
fn take_one(left: &AtomicUsize) -> bool {
    left.try_update(SeqCst, SeqCst, |left| left.checked_sub(1)).is_ok()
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
    if cfg!(debug_assertions) {
        in_order(threads, tasks.collect::<Vec<T>>().into_iter().rev(), cancel, start, run)
    } else {
        in_order(threads, tasks, cancel, start, run)
    }
}

/// The same for tasks that have to start in this order. If they are parts of a file, everything after the first one waits in memory.
pub fn in_order<T: Send, S: Send>(
    threads: usize,
    tasks: impl Iterator<Item = T>,
    cancel: &Cancel,
    start: impl Fn() -> Result<S> + Sync,
    run: impl Fn(&mut S, T) -> Result<()> + Sync,
) -> Result<Vec<S>> {
    let (sender, ready) = crossbeam_channel::unbounded();
    tasks.for_each(|task| sender.send(Ok(task)).expect("the queue is open"));
    drop(sender);
    run_workers(threads, ready, &Stop::new(cancel), start, run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{BoxFuture, End};
    use std::{io, time::{Duration, Instant}};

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

    /// Waits for something that another thread does.
    fn wait_until(is_done: impl Fn() -> bool) {
        let started = Instant::now();
        while !is_done() {
            assert!(started.elapsed() < Duration::from_secs(20), "nobody does it");
            std::thread::yield_now();
        }
    }

    /// Once a thread has ended, another one can still get help: right after that, and also if both happens at the same moment.
    #[test]
    fn threads_that_have_ended_are_started_again() {
        const LONG: usize = 0;
        const GIVEN: usize = 1;
        const SHORT: usize = 2;
        for round in 0..2000 {
            // The other one waits until the queue ends. That happens before it's called, at the same time, or after.
            let (cancel, starts, by_others) = (Cancel::new(), AtomicUsize::new(0), AtomicUsize::new(0));
            let (sender, ready) = crossbeam_channel::unbounded();
            [LONG, SHORT].into_iter().for_each(|morsel| sender.send(Ok(morsel)).unwrap());
            let sender = Mutex::new(Some(sender));
            let end = || drop(sender.lock().unwrap().take());
            let process = |_: &mut (), morsel: usize, helpers: &Helpers, give: &dyn Fn(usize)| {
                match morsel {
                    LONG => {
                        wait_until(|| helpers.count() == 1);
                        std::thread::scope(|scope| {
                            match round % 4 {
                                0 => {
                                    end();
                                    wait_until(|| helpers.left.load(SeqCst) == 1);
                                }
                                1 => end(),
                                2 => _ = scope.spawn(end),
                                _ => {}
                            }
                            give(GIVEN);
                            helpers.call();
                            wait_until(|| by_others.load(Relaxed) == 1);
                        });
                        end();
                    }
                    GIVEN => _ = by_others.fetch_add(1, Relaxed),
                    _ => {}
                }
                Ok(())
            };
            let start = || Ok(_ = starts.fetch_add(1, Relaxed));
            let states = run_sharing(2, 2, ready, &Stop::new(&cancel), start, process).unwrap().len();
            assert!(states <= 2 && starts.into_inner() == states && by_others.into_inner() == 1);
        }
    }

    /// Every part of every morsel is done once, whoever does it and whenever threads end. If something fails or is enough, all of them still come to an end.
    #[test]
    fn threads_share_and_end_at_any_time() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Ends {
            AtTheEnd,
            Enough,
            Fails,
            Panics,
            Cancelled,
        }
        let mut seed = 77;
        let mut below = |count: usize| random::next(&mut seed) as usize % count;
        for _ in 0..4000 {
            let (most, morsels) = (1 + below(6), below(8));
            let first = 1 + below(most);
            let parts: Vec<Vec<usize>> = (0..morsels).map(|_| (0..1 + below(12)).map(|_| below(2000)).collect()).collect();
            let all = parts.iter().map(Vec::len).sum::<usize>();
            let ends = [Ends::AtTheEnd, Ends::AtTheEnd, Ends::AtTheEnd, Ends::Enough, Ends::Fails, Ends::Panics, Ends::Cancelled][below(7)];
            // One of the parts does that.
            let last = below(all.max(1));
            let (cancel, starts, done) = (Cancel::new(), AtomicUsize::new(0), AtomicUsize::new(0));
            let stop = Stop::new(&cancel);
            let (sender, ready) = crossbeam_channel::unbounded();
            let is_slow = below(2) == 0;
            let process = |own: &mut usize, mut parts: Vec<usize>, helpers: &Helpers, give: &dyn Fn(Vec<usize>)| {
                while let Some(spins) = parts.pop() {
                    (0..spins).for_each(|_| std::hint::spin_loop());
                    *own += 1;
                    if done.fetch_add(1, Relaxed) == last {
                        match ends {
                            Ends::AtTheEnd => {}
                            Ends::Enough => stop.enough(),
                            Ends::Fails => return Err(Error::QueryMemory(1)),
                            Ends::Panics => resume_unwind(Box::new(())),
                            Ends::Cancelled => cancel.cancel(),
                        }
                    }
                    let others = helpers.count().min(parts.len());
                    for _ in 0..others {
                        give(vec![parts.pop().expect("there are as many")]);
                    }
                    if others > 0 {
                        helpers.call();
                    }
                }
                Ok(())
            };
            let result = catch_unwind(AssertUnwindSafe(|| {
                std::thread::scope(|scope| {
                    let morsels = parts.clone();
                    // Like reading, this ends when nothing more is needed.
                    let stop = &stop;
                    scope.spawn(move || {
                        for morsel in morsels {
                            if is_slow {
                                (0..3000).for_each(|_| std::hint::spin_loop());
                            }
                            if stop.is_stopped() || sender.send(Ok(morsel)).is_err() {
                                break;
                            }
                        }
                    });
                    run_sharing(first, most, ready, stop, || Ok(starts.fetch_add(1, Relaxed) * 0), process)
                })
            }));
            // The first ones always start with a state of their own, and the others only if nobody has left one.
            assert!((first..=most).contains(&starts.load(Relaxed)), "{} of {first} to {most}", starts.load(Relaxed));
            match (result, if all == 0 { Ends::AtTheEnd } else { ends }) {
                (Ok(Ok(states)), Ends::AtTheEnd) => assert_eq!((states.len(), states.iter().sum::<usize>()), (starts.into_inner(), all)),
                (Ok(Ok(_)), Ends::Enough) | (Ok(Err(Error::QueryMemory(1))), Ends::Fails) | (Err(_), Ends::Panics) | (Ok(Err(Error::Cancelled)), Ends::Cancelled) => {}
                (result, ends) => panic!("{ends:?}: {result:?}"),
            }
        }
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
            let FileBytes::Buffer(buffer, 10) = &fetched.ranges[0] else { panic!("it was read") };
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
