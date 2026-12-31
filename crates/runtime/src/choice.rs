//! Which of two ways a thread uses for its batches. Now and then, it measures both.

use std::time::Duration;

pub struct Choice {
    uses_second: bool,
    batches: usize,
    /// How many batches it goes on until it measures again, and how many it measures for each of the two ways.
    interval: usize,
    trial: usize,
    /// The number of rows and the time for both.
    measured: [(usize, Duration); 2],
    /// How long both took for each row the last time, in seconds.
    times: Option<[f64; 2]>,
}

impl Choice {
    pub const fn new(trial: usize, interval: usize) -> Self {
        Choice { uses_second: false, batches: 0, interval, trial, measured: [(0, Duration::ZERO); 2], times: None }
    }

    /// Which way to use for the next batch. Each interval starts with the one that was slower the last time.
    pub fn uses_second(&self) -> bool {
        self.uses_second != (self.batches < self.trial)
    }

    /// Whether it measures the next batch, and not only counts it.
    pub fn is_measuring(&self) -> bool {
        self.batches < 2 * self.trial
    }

    pub fn times(&self) -> Option<[f64; 2]> {
        self.times
    }

    /// Tells how long that batch took.
    pub fn measure(&mut self, count: usize, time: Duration) {
        if self.is_measuring() {
            let (all, sum) = &mut self.measured[self.uses_second() as usize];
            *all += count;
            *sum += time;
        }
        self.batches += 1;
        if self.batches == 2 * self.trial {
            let [first, second] = std::mem::take(&mut self.measured).map(|(count, time)| time.as_secs_f64() / count.max(1) as f64);
            self.uses_second = second < first;
            self.times = Some([first, second]);
        }
        self.batches %= self.interval;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_use_what_is_faster() {
        const TRIAL: usize = 4;
        const INTERVAL: usize = 128;
        let mut choice = Choice::new(TRIAL, INTERVAL);
        let mut run = |batches: usize, times: [u64; 2]| {
            let used = (0..batches).filter(|_| {
                let uses_second = choice.uses_second();
                choice.measure(2000, Duration::from_micros(times[uses_second as usize]));
                uses_second
            });
            used.count()
        };
        assert_eq!(run(10 * INTERVAL, [10, 5]), 10 * INTERVAL - 10 * TRIAL);
        assert_eq!(run(10 * INTERVAL, [10, 15]), 10 * TRIAL);
    }
}
