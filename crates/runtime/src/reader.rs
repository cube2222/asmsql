//! What the engine does for [readers](extension::Reader) while a scan runs.

use crate::{
    Error,
    limit::QueryMemory,
    record::Detail,
    schedule::{Helpers, Stop},
};
use extension::{BoxFuture, Bound, Helping, Part, Progress, Share, Start};
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering::Relaxed},
};

/// What a scan knows so far.
pub struct ScanProgress {
    stop: Stop,
    /// The first row of all that can't be read, by the number of its morsel. Other threads may find another one sooner.
    failure: Mutex<Option<(usize, Error)>>,
}

impl ScanProgress {
    pub fn new(stop: &Stop) -> Self {
        ScanProgress { stop: stop.clone(), failure: Mutex::default() }
    }

    pub fn take_failure(&self) -> Option<Error> {
        self.failure.lock().unwrap().take().map(|(_, error)| error)
    }
}

impl Progress for ScanProgress {
    fn is_stopped(&self) -> bool {
        self.stop.is_stopped()
    }

    fn stopped(&self) -> BoxFuture<()> {
        let stop = self.stop.clone();
        Box::pin(async move { stop.stopped().await })
    }

    fn needs(&self, number: usize) -> bool {
        self.stop.needs(number)
    }

    fn is_needed(&self, least: &[Start]) -> bool {
        self.stop.is_needed(least)
    }

    fn tighten(&self, key: usize, bound: Bound) {
        self.stop.tighten(key, Some(bound));
    }

    fn fail_at(&self, number: usize, error: extension::Error) {
        let mut first = self.failure.lock().unwrap();
        if first.as_ref().is_none_or(|(earlier, _)| number < *earlier) {
            *first = Some((number, error.into()));
        }
        // What's before that can still have another one.
        self.stop.end_before(number);
    }

    fn note(&self, detail: &dyn Fn() -> extension::Detail) {
        self.stop.note(detail);
    }
}

/// Gives some of a part to threads that have nothing to do.
pub struct Giving<'a> {
    pub helpers: &'a Helpers<'a>,
    /// Puts it into the queue.
    pub give: &'a dyn Fn(Part),
}

impl Helping for Giving<'_> {
    fn count(&self) -> usize {
        self.helpers.count()
    }

    fn give(&self, part: Part) {
        (self.give)(part);
        self.helpers.call();
    }
}

/// For the record of a statement: how often a thread gave something away.
pub fn note_given(given: &AtomicUsize, stop: &Stop) {
    let given = given.load(Relaxed);
    if given > 0 {
        stop.note(|| Detail::Helped(given));
    }
}

/// How many threads can read if each of them takes about this much memory. With many columns, all of them together can need more than a small limit allows. Half of it is for the rest of the query.
pub fn fitting(threads: usize, each: usize, memory: &QueryMemory, stop: &Stop) -> usize {
    let fitting = threads.min((memory.left() / 2 / each.max(1)).max(1));
    if fitting < threads {
        stop.note(|| Detail::FewerThreads { threads: Share::new(fitting, threads), memory: each });
    }
    fitting
}
