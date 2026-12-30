//! Which parts of something go to disk, such as partitions of groups or ranges of sorted rows. All threads agree on that, so that the others stay in memory as a whole.

use crate::limit::QueryMemory;
use std::sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}};

/// When parts are chosen, so many percent of the limit are given back. Otherwise, more of them would be needed right after that.
const ENOUGH: usize = 12;

pub struct Chosen {
    /// See [`SpillOptions::from`](super::SpillOptions::from).
    from: usize,
    /// The most bytes that may stay in memory, even if there's enough of it.
    most: usize,
    /// This part and all after it are on disk.
    first: AtomicUsize,
    /// How many bytes each part has in memory, over all threads, without texts.
    pub in_memory: Vec<AtomicUsize>,
    choosing: Mutex<()>,
}

impl Chosen {
    pub fn new(from: usize, most: usize, parts: usize) -> Self {
        Chosen { from, most, first: AtomicUsize::new(parts), in_memory: (0..parts).map(|_| AtomicUsize::new(0)).collect(), choosing: Mutex::default() }
    }

    /// The first part that's on disk, after choosing some more of them if that's necessary. `weight` says how many bytes there are in memory for each one of the rows, because of texts.
    pub fn choose(&self, memory: &QueryMemory, weight: impl Fn() -> f64) -> usize {
        let first = self.first();
        let is_over = memory.is_over(self.from);
        if first == 0 || !is_over && self.most == usize::MAX {
            return first;
        }
        // If another thread is about to, this one gets to know it next time.
        let Ok(_only_one) = self.choosing.try_lock() else { return first };
        let weight = weight();
        let bytes = |part: usize| (self.in_memory[part].load(Relaxed) as f64 * weight) as usize;
        let first = self.first();
        if self.most < usize::MAX {
            let mut left = self.most as f64;
            let fits = |part: &usize| {
                left -= bytes(*part) as f64;
                left >= 0.0
            };
            self.choose_from((0..first).take_while(fits).count());
        }
        if !is_over {
            return self.first();
        }
        let first = self.first();
        let goal = memory.limit() / 100 * self.from.saturating_sub(ENOUGH);
        // Others may not have written theirs yet.
        let mut left = memory.used().saturating_sub((first..self.in_memory.len()).map(bytes).sum::<usize>() + memory.later());
        let chosen = (0..first).rev().take_while(|part| {
            let is_needed = left > goal || self.from == 0;
            left = left.saturating_sub(bytes(*part));
            is_needed
        });
        let first = first - chosen.count();
        self.first.store(first, Relaxed);
        first
    }

    /// From now on, this part and all after it are on disk.
    pub fn choose_from(&self, first: usize) {
        self.first.fetch_min(first, Relaxed);
    }

    pub fn first(&self) -> usize {
        self.first.load(Relaxed)
    }

    pub fn parts(&self) -> usize {
        self.in_memory.len()
    }

    /// Whether any part is on disk. Then there's little memory for those that aren't, too.
    pub fn is_in_use(&self) -> bool {
        self.first() < self.parts()
    }
}
