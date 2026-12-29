//! Finds out which groups can still be among the first ones, if only these are needed. See [`FirstGroups`].
//!
//! Adding rows to a table is the same as always. But now and then, a thread looks at the groups that it has so far. If ten are needed, no group after the tenth of them can be in
//! the result, so the scan skips all rows that come after it. Threads also put together what they have, because each of them may only have a few groups if the table is
//! sorted by the key.

use super::{Table, parts};
use crate::{Result, bound::Bound, schedule::Stop, sink::{BATCH, GroupKernel, NO_STATE}};
use compiler::{FirstGroups, GroupState};
use std::sync::{Mutex, atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed}};

/// What all threads share.
pub struct SharedFirst<'a> {
    plan: &'a FirstGroups,
    words: GroupKernel<'a>,
    /// How many groups there were in all tables together. Some of them can be the same.
    groups: AtomicUsize,
    /// The first different words that any thread has seen, in order. Never more than needed.
    best: Mutex<Vec<u64>>,
    /// Whether new groups may well improve the bound. For example, texts that all start with the same bytes never do.
    is_hopeful: AtomicBool,
    /// See [`GroupOptions::look_at_slots`](super::GroupOptions::look_at_slots).
    look_at_slots: usize,
    stop: &'a Stop,
}

impl<'a> SharedFirst<'a> {
    pub fn new(plan: &'a FirstGroups, look_at_slots: usize, stop: &'a Stop) -> Self {
        SharedFirst { plan, words: GroupKernel::new(&plan.words), groups: AtomicUsize::new(0), best: Mutex::default(), is_hopeful: AtomicBool::new(true), look_at_slots, stop }
    }

    /// The word of the last group that can be needed. Those up to there have all of their rows, once nothing is read anymore.
    pub fn bound(&self) -> u64 {
        self.stop.bound()
    }

    pub fn is_hopeful(&self) -> bool {
        self.is_hopeful.load(Relaxed)
    }
}

/// What a thread knows about its table.
pub struct First<'a> {
    shared: &'a SharedFirst<'a>,
    /// Rows are only good enough if their word isn't larger. Generated code reads it.
    bound: u64,
    /// How many groups in the table all threads know about.
    counted: usize,
    /// How many there were when it looked at them, and how many rows have come since then.
    groups: usize,
    rows: usize,
    /// How many times in a row that hasn't improved the bound.
    misses: u32,
    words: Vec<u64>,
    /// Where the groups are in some of the slots, for generated code.
    offsets: Vec<u32>,
}

impl<'a> First<'a> {
    pub fn new(shared: &'a SharedFirst<'a>) -> Self {
        First { shared, bound: u64::MAX, counted: 0, groups: 0, rows: 0, misses: 0, words: vec![], offsets: vec![0; BATCH + 8] }
    }

    /// For the filters of the next batch.
    pub fn state(&mut self) -> GroupState {
        self.bound = self.shared.stop.bound();
        GroupState { bound: &raw const self.bound, ..NO_STATE }
    }

    /// To be called after this many rows went through the scan.
    pub fn added(&mut self, table: &Table, rows: usize) -> Result<()> {
        self.rows += rows;
        if table.used < self.counted {
            // It was full, and now it has other groups.
            (self.counted, self.groups) = (0, 0);
        }
        if table.used > self.counted {
            self.shared.groups.fetch_add(table.used - self.counted, Relaxed);
            self.counted = table.used;
        }
        let new = table.used - self.groups;
        if new == 0 || self.shared.groups.load(Relaxed) < self.shared.plan.needed {
            return Ok(());
        }
        // Looking at all slots takes some time, and sorting the words of the groups takes more. With twice as many groups, it's worth it, and also if that's hardly
        // anything compared with all of these rows.
        let SharedFirst { plan, look_at_slots, .. } = self.shared;
        let are_many = self.shared.is_hopeful() && new >= self.groups && new * FEW_OF_NEEDED >= plan.needed.min(table.slots);
        let enough = (look_at_slots * (table.slots + SORTED_SLOTS * table.used)) << self.misses.min(MOST_PATIENCE);
        if (are_many || self.rows >= enough) && self.look(table)? {
            (self.groups, self.rows) = (table.used, 0);
        }
        Ok(())
    }

    /// Returns whether it did. If another thread is looking right now, waiting for it takes more time than it saves.
    fn look(&mut self, table: &Table) -> Result<bool> {
        let First { shared: SharedFirst { plan, words: kernel, best, is_hopeful, stop, .. }, words, offsets, misses, .. } = self;
        let Ok(mut best) = best.try_lock() else { return Ok(false) };
        words.clear();
        words.reserve(table.slots);
        for (start, slots) in parts(table) {
            let mut state = GroupState { output: words.spare_capacity_mut().as_mut_ptr().cast(), rows: offsets.as_mut_ptr(), ..NO_STATE };
            unsafe {
                kernel.run(table.pointer(start), slots, &mut state)?;
                words.set_len(state.output.cast::<u64>().offset_from(words.as_ptr()) as usize);
            }
        }
        let bound = stop.bound();
        words.retain(|word| *word < bound);
        if plan.are_whole && words.len() >= plan.needed {
            let word = *words.select_nth_unstable(plan.needed - 1).1;
            stop.tighten(0, Some(Bound { word, text: None }));
            words.retain(|other| *other < word);
        }
        words.sort_unstable();
        words.dedup();
        words.truncate(plan.needed);
        best.extend(&*words);
        // That only has to merge two sorted parts.
        best.sort();
        best.dedup();
        best.truncate(plan.needed);
        if best.len() == plan.needed {
            stop.tighten(0, best.last().map(|word| Bound { word: *word, text: None }));
        }
        *misses = if stop.bound() < bound { 0 } else { *misses + 1 };
        is_hopeful.store(*misses < HOPELESS, Relaxed);
        Ok(true)
    }
}

/// Below this number of rows for each slot of a table, looking at all slots would take a noticeable part of the time.
pub const LOOK_AT_SLOTS: usize = 8;

/// If fewer than one in so many of the groups are there that are needed, looking at them rarely changes the bound. Not if the table can't have many more.
const FEW_OF_NEEDED: usize = 8;

/// After so many looks of a thread that didn't improve the bound, new groups are no reason for another one. Each of them also doubles the number of rows until the next one, up to a limit.
const HOPELESS: u32 = 3;
const MOST_PATIENCE: u32 = 8;

/// About how many slots it could look at in the time that it takes to sort a word.
const SORTED_SLOTS: usize = 8;
