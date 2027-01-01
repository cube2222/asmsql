//! Chooses the order of filters while a query runs.
//!
//! The best one to start with takes the least time for each row that it removes. That's only known for a filter that gets
//! all rows, so now and then, a thread tries another one first for a moment. What it learns is shared with all threads.
//! The order only changes how long a query takes, and never which rows are left.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// How many batches a thread filters before it looks at what others have measured.
const INTERVAL: usize = 8;

/// How many batches a trial has.
const TRIAL: usize = 2;

/// Trials may take one part in this many of the time. More at first, until each filter was measured once.
const TIME_FOR_TRIALS: u32 = 32;
const TIME_FOR_FIRST_TRIALS: u32 = 8;

/// How many rows count, so that the order can change if the data does.
const MEMORY: f64 = 200_000.0;

/// What happened when a filter was the first one.
#[derive(Clone, Copy, Default)]
struct Measured {
    rows: f64,
    removed: f64,
    seconds: f64,
}

impl Measured {
    fn add(&mut self, new: Measured) {
        let keep = ((MEMORY - new.rows).max(0.0) / self.rows.max(1.0)).min(1.0);
        self.rows = self.rows * keep + new.rows;
        self.removed = self.removed * keep + new.removed;
        self.seconds = self.seconds * keep + new.seconds;
    }

    /// The time for each row that it removes. Even if it's none, faster ones are better.
    fn cost(&self) -> f64 {
        self.seconds / (self.removed + self.rows * 1e-6)
    }
}

/// What all threads know.
pub struct Shared {
    state: Mutex<State>,
}

struct State {
    filters: Vec<Measured>,
    /// How long all threads took, and how much of that was for trials.
    time: Duration,
    trials: Duration,
    is_trying: bool,
}

/// How much a guess counts, in rows.
const GUESS: f64 = 1.0;

impl Shared {
    /// Starts with a guess of how long each filter takes per row, in nanoseconds.
    pub fn new(guesses: impl IntoIterator<Item = f64>) -> Self {
        let guess = |time: f64| Measured { rows: GUESS, removed: GUESS / 2.0, seconds: time * 1e-9 };
        let filters = guesses.into_iter().map(guess).collect();
        Shared { state: Mutex::new(State { filters, time: Duration::ZERO, trials: Duration::ZERO, is_trying: false }) }
    }
}

/// What a single thread does.
pub struct Order<'a> {
    shared: &'a Shared,
    /// The numbers of the filters, in this order.
    pub filters: Vec<usize>,
    /// What it measured since the last exchange.
    measured: Vec<Measured>,
    is_trial: bool,
    /// Whether the next batch isn't measured, because it often has to open pages that many others use as well. That's the first one of a trial, and the first one of all.
    is_opening: bool,
    /// How much of the time for the current batch doesn't count, see [`Self::leave_out`].
    left_out: Duration,
    /// How many batches are left until the next exchange, and when the last one was.
    left: usize,
    since: Instant,
}

impl<'a> Order<'a> {
    pub fn new(shared: &'a Shared) -> Self {
        let count = shared.state.lock().unwrap().filters.len();
        let mut order = Order { shared, filters: vec![], measured: vec![Measured::default(); count], is_trial: false, is_opening: true, left_out: Duration::ZERO, left: INTERVAL, since: Instant::now() };
        order.sort(&shared.state.lock().unwrap());
        order
    }

    fn sort(&mut self, state: &State) {
        self.filters = (0..state.filters.len()).collect();
        self.filters.sort_by(|a, b| state.filters[*a].cost().total_cmp(&state.filters[*b].cost()));
    }

    /// Tells that the first filter took this long for something that it only does once for very many rows, such as looking up all entries of a dictionary, and generating the kernel for that. So it
    /// doesn't count for these few. The error is small, because entries are only looked up if doing that for each row would take as long.
    pub fn leave_out(&mut self, time: Duration) {
        self.left_out += time;
    }

    /// Tells how long the first filter took for a batch. Returns whether the order is another one from now on.
    pub fn measure(&mut self, rows: usize, passed: usize, time: Duration) -> bool {
        let time = time.saturating_sub(std::mem::take(&mut self.left_out));
        if !std::mem::take(&mut self.is_opening) {
            let new = Measured { rows: rows as f64, removed: (rows - passed) as f64, seconds: time.as_secs_f64() };
            self.measured[self.filters[0]].add(new);
        }
        self.left -= 1;
        if self.left > 0 {
            return false;
        }

        let now = Instant::now();
        let time = now - std::mem::replace(&mut self.since, now);
        let mut state = self.shared.state.lock().unwrap();
        for (all, new) in state.filters.iter_mut().zip(&mut self.measured) {
            all.add(std::mem::take(new));
        }
        state.time += time;
        if std::mem::take(&mut self.is_trial) {
            state.trials += time;
            state.is_trying = false;
        }
        let before = std::mem::take(&mut self.filters);
        self.sort(&state);

        // Tries the one that is known the least.
        let rows = |filter: &usize| state.filters[*filter].rows;
        let least = (1..self.filters.len()).min_by(|a, b| rows(&self.filters[*a]).total_cmp(&rows(&self.filters[*b])));
        let least = least.expect("there are several filters");
        let share = if rows(&self.filters[least]) <= GUESS { TIME_FOR_FIRST_TRIALS } else { TIME_FOR_TRIALS };
        self.is_trial = !state.is_trying && state.trials * share < state.time;
        self.left = INTERVAL;
        if self.is_trial {
            state.is_trying = true;
            self.is_opening = true;
            self.filters[..=least].rotate_right(1);
            self.left = TRIAL;
        }
        self.filters != before
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs batches with made-up times and shares of rows that are removed, and returns how often each filter was first.
    fn run(shared: &Shared, batches: usize, filters: &[(u64, f64)]) -> Vec<usize> {
        let mut order = Order::new(shared);
        let mut first = vec![0; filters.len()];
        for _ in 0..batches {
            let filter = order.filters[0];
            first[filter] += 1;
            let (time, removed) = filters[filter];
            // Pretends that this much time has passed.
            order.since -= Duration::from_micros(time);
            order.measure(2000, (2000.0 * (1.0 - removed)) as usize, Duration::from_micros(time));
        }
        first
    }

    #[test]
    fn finds_the_best_order() {
        // Guessed wrong, as the last one is the best.
        let shared = Shared::new([1.0, 2.0, 3.0]);
        let first = run(&shared, 2000, &[(10_000, 0.1), (20_000, 0.5), (30_000, 0.99)]);
        assert!(first[2] > 1800 && first[0] > 0 && first[1] > 0, "{first:?}");
        assert_eq!(Order::new(&shared).filters, [2, 1, 0]);
        // Then the data changes.
        let first = run(&shared, 2000, &[(10_000, 0.9), (20_000, 0.5), (30_000, 0.0)]);
        assert!(first[0] > 1500, "{first:?}");
        assert_eq!(Order::new(&shared).filters, [0, 1, 2]);
    }

    /// Each thread and each part of a table starts with pages that have to be opened, which takes far longer than filtering them. That's no reason to start with another filter.
    #[test]
    fn opening_pages_does_not_count() {
        let shared = Shared::new([1.0, 10.0]);
        for _ in 0..50 {
            let mut order = Order::new(&shared);
            for batch in 0..32 {
                assert!(batch > 0 || order.filters[0] == 0, "the first filter is still the better one");
                let time = [2, 8][order.filters[0]] + if batch == 0 { 500 } else { 0 };
                order.since -= Duration::from_micros(time);
                order.measure(2000, 20, Duration::from_micros(time));
            }
        }
    }

    /// The better filter looks up the entries of a dictionary in its second batch, which takes as long as 50 batches do after that. That's no reason to never start with it.
    #[test]
    fn looking_up_entries_does_not_count() {
        let shared = Shared::new([1.0, 2.0]);
        let (mut order, mut first) = (Order::new(&shared), [0; 2]);
        for _ in 0..350 {
            let filter = order.filters[0];
            first[filter] += 1;
            let once = if filter == 1 && first[1] == 2 { 100 } else { 0 };
            let (time, passed) = [(once + 4, 400), (once + 2, 20)][filter];
            order.since -= Duration::from_micros(time);
            order.leave_out(Duration::from_micros(once));
            order.measure(2000, passed, Duration::from_micros(time));
        }
        assert!(first[1] > 300, "{first:?}");
    }

    #[test]
    fn trials_are_rare() {
        let shared = Shared::new([1.0, 10.0]);
        let first = run(&shared, 10_000, &[(1000, 0.9), (50_000, 0.9)]);
        assert!((2..=20).contains(&first[1]), "{first:?}");
    }
}
