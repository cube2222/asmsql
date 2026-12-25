//! The Bloom filter in front of a large hash table. It's much smaller than the table, so for keys that aren't in there, it's faster to
//! ask the filter. It never decides about a result: keys that pass are still looked up.
//!
//! It only exists if it's likely to pay off, which is only known while a table is used. So threads first look up as many keys as there
//! are in the table. If at most a third of them were found, they fill the filter together, each one a part of it before its next batch.
//! This way, filling it never takes much longer than what was already lost without it.
//!
//! After that, each thread measures now and then whether its lookups are faster with the filter or without.

use crate::limit::{QueryMemory, Reservation};
use compiler::filter_bits;
use std::{
    sync::{
        OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}},
    },
    time::{Duration, Instant},
};

/// When to use filters. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum KeyFilters {
    /// When it's faster.
    Adaptive,
    Always,
    Never,
}

/// How many keys there have to be. With fewer, it could hardly make a difference.
const ENOUGH_KEYS: usize = 1 << 12;
/// A filter could only help if at most one in this many keys is found. With half of them, it was as fast as without one.
const FEW_FOUND: usize = 3;
/// About how many keys a thread adds to the filter at once.
const PART: usize = 1 << 14;
/// How many keys share a word, at most.
const KEYS_PER_WORD: usize = 8;
/// How many batches a thread goes on until it measures again, and how many it measures for each of the two ways.
const INTERVAL: usize = 128;
const TRIAL: usize = 4;

pub struct KeyFilter<'a> {
    /// For its words, which hardly take any compared with the table. Without enough memory, there's no filter.
    reservation: Option<Reservation<'a>>,
    keys: usize,
    when: KeyFilters,
    /// How many keys all threads have looked up, and how many of them were in the table.
    looked_up: AtomicUsize,
    found: AtomicUsize,
    words: OnceLock<Vec<AtomicU64>>,
    /// The part of the keys that the next thread adds, and how many parts are finished.
    next: AtomicUsize,
    finished: AtomicUsize,
}

/// What a thread knows.
#[derive(Default)]
pub struct Choice {
    uses_filter: bool,
    batches: usize,
    /// The number of keys and the time without and with the filter.
    measured: [(usize, Duration); 2],
}

impl<'a> KeyFilter<'a> {
    pub fn new(keys: usize, when: KeyFilters, memory: &'a QueryMemory) -> Self {
        let is_possible = when == KeyFilters::Always || when == KeyFilters::Adaptive && keys >= ENOUGH_KEYS;
        let reservation = if is_possible { memory.reserve(words_for(keys) * 8).ok() } else { None };
        let none = || AtomicUsize::new(0);
        KeyFilter { reservation, keys, when, looked_up: none(), found: none(), words: OnceLock::new(), next: none(), finished: none() }
    }

    /// The words of the filter, if it's there and should be used for the next batch. Before that, this may add a part of the keys to
    /// it. For that, `hash` gets the number of the part, how many there are, and the words, and passes on the hashes of these keys.
    pub fn get(&self, choice: &Choice, hash: impl Fn(usize, usize, &[AtomicU64], &mut dyn FnMut(&[u64]))) -> Option<&[AtomicU64]> {
        self.reservation.as_ref()?;
        if self.when == KeyFilters::Adaptive && self.words.get().is_none() {
            let looked_up = self.looked_up.load(Relaxed);
            if looked_up < self.keys || self.found.load(Relaxed) * FEW_FOUND > looked_up {
                return None;
            }
        }
        let words = self.words.get_or_init(|| (0..words_for(self.keys)).map(|_| AtomicU64::new(0)).collect());
        while !self.is_ready() {
            let part = self.next.fetch_add(1, Relaxed);
            if part < self.parts() {
                hash(part, self.parts(), words, &mut |hashes| {
                    for hash in hashes {
                        words[*hash as usize & (words.len() - 1)].fetch_or(filter_bits(*hash), Relaxed);
                    }
                });
                self.finished.fetch_add(1, Release);
            }
            if self.when == KeyFilters::Adaptive {
                return None;
            }
        }
        (self.when == KeyFilters::Always || choice.uses_filter()).then_some(words)
    }

    fn is_ready(&self) -> bool {
        self.finished.load(Acquire) == self.parts()
    }

    fn parts(&self) -> usize {
        self.keys.div_ceil(PART)
    }

    /// Tells how long a batch took, and how many of its keys were found.
    pub fn measure(&self, choice: &mut Choice, start: Instant, count: usize, found: usize) {
        if self.when != KeyFilters::Adaptive || self.reservation.is_none() {
            return;
        }
        if self.is_ready() {
            choice.measure(count, start.elapsed());
        } else {
            self.looked_up.fetch_add(count, Relaxed);
            self.found.fetch_add(found, Relaxed);
        }
    }
}

fn words_for(keys: usize) -> usize {
    (keys / KEYS_PER_WORD).next_power_of_two()
}

impl Choice {
    /// Each interval starts with the way that was slower the last time.
    fn uses_filter(&self) -> bool {
        self.uses_filter != (self.batches < TRIAL)
    }

    fn measure(&mut self, count: usize, time: Duration) {
        if self.batches < 2 * TRIAL {
            let (all, sum) = &mut self.measured[self.uses_filter() as usize];
            *all += count;
            *sum += time;
        }
        self.batches += 1;
        if self.batches == 2 * TRIAL {
            let [without, with] = std::mem::take(&mut self.measured).map(|(count, time)| time.as_secs_f64() / count.max(1) as f64);
            self.uses_filter = with < without;
        }
        self.batches %= INTERVAL;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_use_what_is_faster() {
        let mut choice = Choice::default();
        let mut run = |batches: usize, times: [u64; 2]| {
            let used = (0..batches).filter(|_| {
                let uses_filter = choice.uses_filter();
                choice.measure(2000, Duration::from_micros(times[uses_filter as usize]));
                uses_filter
            });
            used.count()
        };
        assert_eq!(run(10 * INTERVAL, [10, 5]), 10 * INTERVAL - 10 * TRIAL);
        assert_eq!(run(10 * INTERVAL, [10, 15]), 10 * TRIAL);
    }
}
