//! Gets data from storage to the threads that process it:
//!
//! ```text
//! IO tasks (Tokio) → ready queue → workers (our own threads)
//! ```
//!
//! IO tasks only start a read once there's room for it in the memory budget. Workers never wait for
//! anything but the queue.

use crate::{Error, Result, bound::{Bound, SharedBound, Start}, broken::catch, record::{Detail, Record, Recorder, Scanning}};
use crossbeam_channel::{Receiver, Sender, TryRecvError, select};
use extension::{Budget, BufferPool, Fetch, Fetched, Part};
use futures_util::{Stream, StreamExt};
use std::{
    panic::{AssertUnwindSafe, catch_unwind, resume_unwind},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering::{Relaxed, SeqCst}},
    },
    thread::Scope,
};
use tokio::{
    sync::Notify,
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
    /// Everything that runs for a query has this, so it can say here what it does and decides.
    recorder: Option<Recorder>,
}

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    /// One that's cancelled together with this one, but not the other way around. For something that can be tried again if it fails.
    pub(crate) fn inner(&self) -> Self {
        Cancel(Arc::new(Signal { outer: Some(self.clone()), recorder: self.0.recorder.clone(), ..Signal::default() }))
    }

    /// The same for steps that run next to others.
    pub(crate) fn beside(&self) -> Self {
        Cancel(Arc::new(Signal { outer: Some(self.clone()), recorder: self.0.recorder.as_ref().map(Recorder::beside), ..Signal::default() }))
    }

    /// The same, with a record of what's decided from then on.
    pub(crate) fn recording(&self, record: Arc<Record>) -> Self {
        Cancel(Arc::new(Signal { outer: Some(self.clone()), recorder: Some(Recorder::new(record)), ..Signal::default() }))
    }

    /// Adds something to the current step, if anyone wants to know.
    pub(crate) fn note<D: Into<Detail>>(&self, detail: impl FnOnce() -> D) {
        if let Some(recorder) = self.recorder() {
            recorder.note(detail().into());
        }
    }

    /// From here on, it reads another table.
    pub(crate) fn start(&self, step: impl FnOnce() -> Scanning) {
        if let Some(recorder) = self.recorder() {
            recorder.start(step());
        }
    }

    pub(crate) fn recorder(&self) -> Option<&Recorder> {
        self.0.recorder.as_ref()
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

    pub fn cancel(&self) -> &Cancel {
        &self.cancel
    }

    /// See [`Cancel::note`].
    pub(crate) fn note<D: Into<Detail>>(&self, detail: impl FnOnce() -> D) {
        self.cancel.note(detail);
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

/// Something that waits for what has to be fetched for it.
pub trait Waiting: Send + 'static {
    fn part(&self) -> &Part;
}

impl Waiting for Part {
    fn part(&self) -> &Part {
        self
    }
}

/// Reads one range after the other into the ready queue, several at once, as far as the budget
/// allows. `make` combines a morsel with its data. Stops when all are done or nothing more is needed. After that, it has nothing of any morsel anymore.
pub async fn fetch_all<M: Waiting, R: Send + 'static>(
    morsels: impl Stream<Item = extension::Result<(M, Fetch)>> + Send + 'static,
    make: fn(M, Fetched) -> R,
    ready: Sender<Result<R>>,
    budget: Arc<Budget>,
    pool: Arc<BufferPool>,
    stop: Stop,
) {
    let mut reads = JoinSet::new();
    let all = async {
        let mut morsels = pin!(morsels);
        while let Some(next) = morsels.next().await {
            let (morsel, fetch) = match next {
                Ok(next) => next,
                Err(error) => {
                    let _ = ready.send(Err(error.into()));
                    break;
                }
            };
            // The next one can still be good by another key.
            let least = &morsel.part().least;
            if least.len() > 1 && !stop.is_needed(least) {
                continue;
            }
            let reservation = budget.reserve(fetch.bytes()).await;
            if !stop.needs(morsel.part().number) || !stop.is_needed(least) {
                if least.len() > 1 {
                    continue;
                }
                // They come in the order of the table, or with the best ones first, so the others aren't needed either.
                break;
            }
            let (ready, pool) = (ready.clone(), pool.clone());
            budget.count_read();
            reads.spawn(async move {
                let fetched = fetch.run(pool, Some(reservation)).await.map(|fetched| make(morsel, fetched)).map_err(Error::from);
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
    // Aborts all reads that aren't done. One of them can be busy with its morsel at this moment.
    reads.shutdown().await;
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
    use std::time::{Duration, Instant};

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap()
    }

    /// Whoever has made the morsels can rely on all of them being gone, also if a read is just about to drop one when it's stopped.
    #[test]
    fn nothing_is_left_after_stopping() {
        struct Slow(Arc<AtomicUsize>);
        impl Drop for Slow {
            fn drop(&mut self) {
                std::thread::sleep(Duration::from_millis(20));
                self.0.fetch_sub(1, SeqCst);
            }
        }
        let left = Arc::new(AtomicUsize::new(0));
        let made = left.clone();
        let morsels = futures_util::stream::iter(0..3).map(move |number| {
            made.fetch_add(1, SeqCst);
            Ok((Part::new(number, 0, Slow(made.clone())), Fetch::brought(8)))
        });
        // Nobody takes them from the queue, so each read drops its own.
        let (ready, _) = crossbeam_channel::unbounded();
        let (stop, pool) = (Stop::new(&Cancel::new()), Arc::new(BufferPool::default()));
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(3).build().unwrap();
        let fetching = runtime.spawn(fetch_all(morsels, |morsel, _| morsel, ready, Budget::new(1 << 20, 1 << 20), pool, stop.clone()));
        wait_until(|| left.load(SeqCst) > 0);
        stop.enough();
        runtime.block_on(fetching).unwrap();
        assert_eq!(left.load(SeqCst), 0);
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
