//! Passes things on in the order of a table, although several threads make them, each from another part of it.
//!
//! There's no thread of its own for that. Whoever adds something that's next also passes on everything after it that's there already, and the others only leave
//! theirs. If too much is waiting, those that are ahead wait as well. The one that works on the next part never does, so it always goes on.

use crate::Result;
use std::{
    collections::VecDeque,
    mem::take,
    sync::{Condvar, Mutex, MutexGuard},
    time::Duration,
};

/// Takes the things in order.
pub trait Consumer: Send {
    type Item: Send;

    fn take(&mut self, items: Vec<Self::Item>) -> Result<()>;
}

pub struct InOrder<C: Consumer> {
    state: Mutex<State<C>>,
    changed: Condvar,
    /// How many bytes may wait.
    most: usize,
}

struct State<C: Consumer> {
    /// `None` while a thread passes something on.
    consumer: Option<C>,
    /// The parts of the table from the first one that isn't done, which has the number `next`.
    parts: VecDeque<Part<C::Item>>,
    next: usize,
    /// How many bytes are in there, or are being passed on.
    waiting: usize,
    has_failed: bool,
}

struct Part<T> {
    items: Vec<(T, usize)>,
    is_started: bool,
    is_done: bool,
}

/// Something may have ended without telling those that wait, such as a query that was cancelled.
const LOOK_AGAIN: Duration = Duration::from_millis(20);

impl<C: Consumer> State<C> {
    fn new(consumer: C) -> Self {
        State { consumer: Some(consumer), parts: VecDeque::new(), next: 0, waiting: 0, has_failed: false }
    }

    fn part(&mut self, number: usize) -> &mut Part<C::Item> {
        let place = number.checked_sub(self.next).expect("a part that's done can't get anything else");
        while self.parts.len() <= place {
            self.parts.push_back(Part { items: vec![], is_started: false, is_done: false });
        }
        &mut self.parts[place]
    }

    /// Everything that nothing else can come before, and how many bytes that is.
    fn take_next(&mut self) -> (Vec<C::Item>, usize) {
        let (mut items, mut bytes) = (vec![], 0);
        while let Some(part) = self.parts.front_mut() {
            for (item, size) in take(&mut part.items) {
                items.push(item);
                bytes += size;
            }
            if !part.is_done {
                break;
            }
            self.parts.pop_front();
            self.next += 1;
        }
        (items, bytes)
    }

    /// Whether a thread that works on this part has to wait before it makes more.
    fn has_to_wait(&self, number: usize, most: usize) -> bool {
        let is_busy = self.consumer.is_none();
        // If nobody has started the next part, this thread may be the one that has to.
        let is_ahead = self.next != number && self.parts.front().is_some_and(|part| part.is_started);
        self.waiting > most && !self.has_failed && (is_busy || is_ahead)
    }
}

impl<C: Consumer> InOrder<C> {
    pub fn new(consumer: C, most: usize) -> Self {
        InOrder { state: Mutex::new(State::new(consumer)), changed: Condvar::new(), most }
    }

    /// Forgets everything, and starts with the first part again. No thread may be left from before.
    pub fn start_again(&self, consumer: C) {
        *self.lock() = State::new(consumer);
    }

    /// Only before the first part starts.
    pub fn change(&self, change: impl FnOnce(&mut C)) {
        change(self.lock().consumer.as_mut().expect("nothing has started"));
    }

    fn lock(&self) -> MutexGuard<'_, State<C>> {
        self.state.lock().unwrap()
    }

    /// Has to be called for each part, with its number in the table.
    pub fn start(&self, number: usize) {
        self.lock().part(number).is_started = true;
    }

    /// Adds something at the end of a part. It takes so many bytes.
    pub fn add(&self, number: usize, item: C::Item, bytes: usize) -> Result<()> {
        let mut state = self.lock();
        state.part(number).items.push((item, bytes));
        state.waiting += bytes;
        self.pass_on(state).map(drop)
    }

    /// Whoever works on this part has to call this before making more of it. It waits if there's too much already, unless `is_over`.
    pub fn wait(&self, number: usize, is_over: impl Fn() -> bool) {
        let mut state = self.lock();
        while state.has_to_wait(number, self.most) && !is_over() {
            state = self.changed.wait_timeout(state, LOOK_AGAIN).unwrap().0;
        }
    }

    /// Nothing else comes from this part after the last item.
    pub fn end(&self, number: usize, last: Option<(C::Item, usize)>) -> Result<()> {
        let mut state = self.lock();
        state.waiting += last.as_ref().map_or(0, |(_, bytes)| *bytes);
        let part = state.part(number);
        part.items.extend(last);
        part.is_done = true;
        self.pass_on(state).map(drop)
    }

    /// Unless another thread does that already.
    fn pass_on<'a>(&'a self, mut state: MutexGuard<'a, State<C>>) -> Result<MutexGuard<'a, State<C>>> {
        while let Some(mut consumer) = state.consumer.take() {
            let next = state.next;
            let (items, bytes) = state.take_next();
            if state.next != next {
                self.changed.notify_all();
            }
            if items.is_empty() {
                state.consumer = Some(consumer);
                break;
            }
            drop(state);
            let taken = consumer.take(items);
            state = self.lock();
            state.consumer = Some(consumer);
            state.waiting -= bytes;
            state.has_failed |= taken.is_err();
            self.changed.notify_all();
            taken?;
        }
        Ok(state)
    }

    /// Passes on what's left, also of parts that have no end because nothing more was needed.
    pub fn finish(self) -> Result<C> {
        let State { consumer, parts, .. } = self.state.into_inner().unwrap();
        let mut consumer = consumer.expect("no thread is left");
        let items: Vec<C::Item> = parts.into_iter().flat_map(|part| part.items).map(|(item, _)| item).collect();
        consumer.take(items)?;
        Ok(consumer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Error;
    use std::sync::{Barrier, atomic::{AtomicUsize, Ordering::Relaxed}};

    struct Collected {
        all: Vec<(usize, usize)>,
        fails_after: usize,
        is_slow: bool,
    }

    impl Consumer for Collected {
        type Item = (usize, usize);

        fn take(&mut self, items: Vec<(usize, usize)>) -> Result<()> {
            if self.is_slow {
                std::thread::sleep(Duration::from_micros(50));
            }
            self.all.extend(items);
            if self.all.len() > self.fails_after { Err(Error::Cancelled) } else { Ok(()) }
        }
    }

    /// Runs so many threads over parts of random sizes, and returns what came out.
    fn run(threads: usize, parts: usize, most: usize, fails_after: usize, is_slow: bool) -> Result<Vec<(usize, usize)>> {
        let order = InOrder::new(Collected { all: vec![], fails_after, is_slow }, most);
        let next = AtomicUsize::new(0);
        let work = || -> Result<()> {
            loop {
                let number = next.fetch_add(1, Relaxed);
                if number >= parts {
                    return Ok(());
                }
                order.start(number);
                for item in 0..number * 7 % 5 {
                    order.add(number, (number, item), 10)?;
                    order.wait(number, || false);
                }
                order.end(number, None)?;
            }
        };
        let results: Vec<Result<()>> = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
            threads.into_iter().map(|thread| thread.join().unwrap()).collect()
        });
        results.into_iter().collect::<Result<Vec<()>>>()?;
        order.finish().map(|consumer| consumer.all)
    }

    #[test]
    fn everything_comes_in_order() {
        for round in 0..200 {
            let (threads, parts) = (1 + round % 7, round * 3 % 50);
            let most = [0, 25, 1 << 20][round % 3];
            let expected: Vec<(usize, usize)> = (0..parts).flat_map(|number| (0..number * 7 % 5).map(move |item| (number, item))).collect();
            assert_eq!(run(threads, parts, most, usize::MAX, round % 2 == 0).unwrap(), expected);
        }
    }

    #[test]
    fn those_ahead_wait() {
        let order = InOrder::new(Collected { all: vec![], fails_after: usize::MAX, is_slow: false }, 50);
        let (has_started, added) = (Barrier::new(2), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                order.start(1);
                has_started.wait();
                for item in 0..100 {
                    order.add(1, (1, item), 10).unwrap();
                    order.wait(1, || false);
                    added.fetch_add(1, Relaxed);
                }
                order.end(1, None).unwrap();
            });
            order.start(0);
            has_started.wait();
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(added.load(Relaxed), 5);
            // This one never waits, although there's too much already.
            for item in 0..100 {
                order.add(0, (0, item), 10).unwrap();
                order.wait(0, || false);
            }
            assert_eq!(added.load(Relaxed), 5);
            order.end(0, None).unwrap();
        });
        assert_eq!(order.finish().unwrap().all.len(), 200);
    }

    #[test]
    fn a_failure_ends_the_waiting() {
        for round in 0..50 {
            assert!(run(1 + round % 7, 50, 0, round, false).is_err());
        }
    }

    #[test]
    fn what_has_no_end_is_passed_on_at_last() {
        let order = InOrder::new(Collected { all: vec![], fails_after: usize::MAX, is_slow: false }, 0);
        for number in [2, 0, 1] {
            order.start(number);
            order.add(number, (number, 0), 10).unwrap();
        }
        assert_eq!(order.finish().unwrap().all, [(0, 0), (1, 0), (2, 0)]);
    }
}
