//! Work on things that are in order already, and whose results have to be in the same order, such as encoding row groups. Whichever thread is free does it.

use super::in_order::{Consumer, InOrder};
use crate::{Result, schedule::{Cancel, Stop, in_parallel}};
use std::{collections::VecDeque, mem::take, sync::Mutex};

/// `J` is what there is to do, and `C` takes the results.
pub struct Jobs<J, C: Consumer> {
    /// Those that nobody works on yet, with their numbers.
    ready: Mutex<(VecDeque<(usize, J)>, usize)>,
    done: InOrder<C>,
}

/// A result, and how many bytes it has.
pub type Done<C> = Result<(<C as Consumer>::Item, usize)>;

impl<J: Send, C: Consumer> Jobs<J, C> {
    /// So many bytes of results may wait.
    pub fn new(consumer: C, most: usize) -> Self {
        Jobs { ready: Mutex::new((VecDeque::new(), 0)), done: InOrder::new(consumer, most) }
    }

    /// Forgets everything. No thread may be left from before.
    pub fn start_again(&self, consumer: C) {
        *self.ready.lock().unwrap() = (VecDeque::new(), 0);
        self.done.start_again(consumer);
    }

    /// Whoever calls this decides about the order.
    pub fn add(&self, job: J) {
        let (ready, next) = &mut *self.ready.lock().unwrap();
        ready.push_back((*next, job));
        *next += 1;
    }

    pub fn is_empty(&self) -> bool {
        self.ready.lock().unwrap().0.is_empty()
    }

    /// Works for as long as there's something to do. Waits if too many results do.
    pub fn work(&self, stop: &Stop, run: impl Fn(J) -> Done<C>) -> Result<()> {
        loop {
            let Some((number, job)) = self.ready.lock().unwrap().0.pop_front() else { return Ok(()) };
            self.done.start(number);
            self.done.end(number, Some(run(job)?))?;
            self.done.wait(number, || stop.is_stopped());
        }
    }

    /// Does what's left with several threads, and returns whoever took the results.
    pub fn finish(self, threads: usize, cancel: &Cancel, run: impl Fn(J) -> Done<C> + Sync) -> Result<C> {
        let left: Vec<(usize, J)> = take(&mut self.ready.lock().unwrap().0).into();
        in_parallel(threads.min(left.len()).max(1), left.into_iter(), cancel, || Ok(()), |(), (number, job)| self.done.end(number, Some(run(job)?)))?;
        self.done.finish()
    }
}
