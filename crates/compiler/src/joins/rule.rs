//! Decides in which order tables are read, and which ones look up rows in others.
//!
//! The next table to store is always the one with the fewest rows left, after its own filter and after looking them up in the tables
//! that are finished. So the largest one comes last, which is never stored. It has to be one whose rows can be looked up from a
//! single other table.
//!
//! Every table is read once in any order. So what a wrong choice costs is mostly to store rows that something else could have
//! removed before, or that don't have to be stored at all. That's at most as much as storing the whole table, and if this takes less
//! time than finding out more, the rule doesn't ask.

use super::{Finished, Joins, Stage};
use std::{cmp::Reverse, collections::BTreeSet};

/// What the rule can ask about tables that aren't finished. `checked` are always finished tables, in which the rows of the table are
/// looked up.
pub trait Estimates {
    /// How many rows are left at most, as far as that's known without reading anything.
    fn most_rows(&self, table: usize, checked: &[usize]) -> usize;

    /// About how many rows are left, for several tables at once. Something has to be read for that, unless it was before.
    fn rows_left(&self, asked: &[(usize, Vec<usize>)]) -> Vec<f64>;

    /// About how many rows of a table that pass its filter have the same key. This may have to read something as well.
    fn rows_per_key(&self, table: usize, keys: &BTreeSet<usize>) -> f64;

    /// How many rows could be stored in the time that it takes to read what's needed for estimates about these tables. That's 0 if
    /// everything is there already.
    fn price(&self, tables: &[usize]) -> usize;
}

/// If a key has more rows than this, combining tables by it can make far more rows than there are in the end.
const FEW_PER_KEY: f64 = 2.0;

/// Looking up rows in one more table is worth it if it removes at least this share of them.
const ENOUGH_REMOVED: f64 = 0.15;

/// A table that could be stored next.
struct Candidate {
    table: usize,
    /// What its rows are looked up by.
    keys: BTreeSet<usize>,
    /// Finished tables that nothing has looked up yet.
    lookups: Vec<usize>,
    /// Others that could also remove some rows.
    filters: Vec<usize>,
}

impl Candidate {
    fn checked(&self) -> Vec<usize> {
        [&self.lookups[..], &self.filters].concat()
    }
}

/// The stages so far, and the tables that are left.
struct Progress {
    stages: Vec<Stage>,
    left: Vec<usize>,
}

impl Progress {
    fn stage(&self, table: usize) -> &Stage {
        self.stages.iter().find(|stage| stage.table == table).expect("it's stored")
    }

    /// Whether all rows that have a match in a stored table certainly have one in an earlier one as well.
    fn covers(&self, table: usize, earlier: &Stage) -> bool {
        let Stage { lookups, filters, keys, .. } = self.stage(table);
        earlier.keys.is_subset(keys) && lookups.iter().chain(filters).any(|other| *other == earlier.table || self.covers(*other, earlier))
    }
}

impl Joins {
    /// All stages that are left. `last` is a table that has to be the last one, whatever its size is.
    ///
    /// Only the first stage uses estimates that cost something. Nobody knows yet how many rows the tables before the others are going
    /// to have.
    pub fn smallest_first(&self, finished: &[Finished], last: Option<usize>, estimates: &dyn Estimates) -> Vec<Stage> {
        let left = (0..self.tables.len()).filter(|table| finished.iter().all(|finished| finished.stage.table != *table)).collect();
        let mut progress = Progress { stages: finished.iter().map(|finished| finished.stage.clone()).collect(), left };
        while !progress.left.is_empty() {
            let is_next = progress.stages.len() == finished.len();
            let Candidate { table, keys, lookups, filters } = if is_next { self.next(&progress, last, finished, estimates) } else { self.guess(&progress, last, estimates) };
            progress.left.retain(|other| *other != table);
            progress.stages.push(Stage { table, lookups, filters, keys });
        }
        progress.stages.split_off(finished.len())
    }

    /// The candidate with the fewest rows left.
    fn next(&self, progress: &Progress, last: Option<usize>, finished: &[Finished], estimates: &dyn Estimates) -> Candidate {
        let (ready, others) = self.candidates(progress, last);
        let mut candidates = ready;
        if !others.is_empty() {
            // Many rows with the same key are only acceptable if there's no other way.
            let others: Vec<(f64, Candidate)> = others.into_iter().map(|other| (estimates.rows_per_key(other.table, &other.keys), other)).collect();
            let fewest = others.iter().map(|(rows, _)| *rows).fold(f64::INFINITY, f64::min);
            let most = if candidates.is_empty() { fewest.max(FEW_PER_KEY) } else { FEW_PER_KEY };
            candidates.extend(others.into_iter().filter(|(rows, _)| *rows <= most).map(|(_, other)| other));
        }
        candidates.sort_by_cached_key(|candidate| (estimates.most_rows(candidate.table, &candidate.checked()), Reverse(candidate.keys.len())));
        let tables: Vec<usize> = candidates.iter().map(|candidate| candidate.table).collect();
        let most = estimates.most_rows(tables[0], &candidates[0].checked());
        let mut best = 0;
        if tables.len() > 1 && most > estimates.price(&tables) {
            let asked: Vec<_> = candidates.iter().map(|candidate| (candidate.table, candidate.checked())).collect();
            let rows = estimates.rows_left(&asked);
            best = (0..rows.len()).min_by(|a, b| rows[*a].total_cmp(&rows[*b])).expect("there are some");
        }
        let mut next = candidates.swap_remove(best);
        next.filters = self.worth_it(&next, finished, estimates);
        next
    }

    /// The same without asking for anything that costs something.
    fn guess(&self, progress: &Progress, last: Option<usize>, estimates: &dyn Estimates) -> Candidate {
        let (ready, others) = self.candidates(progress, last);
        let candidates = if ready.is_empty() { others } else { ready };
        let best = candidates.into_iter().min_by_key(|candidate| (estimates.most_rows(candidate.table, &[]), Reverse(candidate.keys.len())));
        Candidate { filters: vec![], ..best.expect("there are always some") }
    }

    /// The tables that can come next. First those whose keys are all in a single other table, so that its rows can be looked up from
    /// there. For the others, some keys have to be left out, because the joins form a cycle. These are compared later. There can be
    /// several ways to do that.
    fn candidates(&self, progress: &Progress, last: Option<usize>) -> (Vec<Candidate>, Vec<Candidate>) {
        let left = &progress.left;
        if let [table] = left[..] {
            return (vec![self.candidate(table, BTreeSet::new(), progress)], vec![]);
        }
        let (mut ready, mut with_less) = (vec![], vec![]);
        for table in left.iter().copied().filter(|table| Some(*table) != last) {
            let others: Vec<usize> = left.iter().copied().filter(|other| *other != table).collect();
            let shared = self.shared(table, others.iter().copied());
            if others.iter().any(|other| shared.is_subset(&self.keys_of(*other))) {
                ready.push(self.candidate(table, shared, progress));
            } else if self.are_connected(&others) {
                let ways: BTreeSet<BTreeSet<usize>> = others.iter().map(|other| self.shared(table, [*other])).filter(|keys| !keys.is_empty()).collect();
                with_less.extend(ways.into_iter().map(|keys| self.candidate(table, keys, progress)));
            }
        }
        (ready, with_less)
    }

    fn candidate(&self, table: usize, keys: BTreeSet<usize>, progress: &Progress) -> Candidate {
        let own = self.keys_of(table);
        let is_looked_up = |stage: &Stage| progress.stages.iter().any(|other| other.lookups.contains(&stage.table));
        let (others, lookups): (Vec<&Stage>, Vec<&Stage>) = progress.stages.iter().filter(|stage| stage.keys.is_subset(&own)).partition(|stage| is_looked_up(stage));
        let lookups: Vec<usize> = lookups.into_iter().map(|stage| stage.table).collect();
        let mut filters = vec![];
        // Later ones have often been filtered by earlier ones.
        for stage in others.into_iter().rev() {
            if !lookups.iter().chain(&filters).any(|table| progress.covers(*table, stage)) {
                filters.push(stage.table);
            }
        }
        Candidate { table, keys, lookups, filters }
    }

    /// The filters that remove enough rows.
    fn worth_it(&self, Candidate { table, lookups, filters, .. }: &Candidate, finished: &[Finished], estimates: &dyn Estimates) -> Vec<usize> {
        let mut checked = lookups.clone();
        for filter in filters {
            let share = if estimates.price(&[*table]) == 0 {
                let with_filter = [&checked[..], &[*filter]].concat();
                let rows = estimates.rows_left(&[(*table, checked.clone()), (*table, with_filter)]);
                rows[1] / rows[0]
            } else {
                // If only some of its rows are left, that's probably also about how many of the keys are.
                let rows = finished.iter().find(|finished| finished.stage.table == *filter).expect("it's stored").rows;
                rows as f64 / self.tables[*filter].schema.estimated_rows.max(1) as f64
            };
            if share <= 1.0 - ENOUGH_REMOVED {
                checked.push(*filter);
            }
        }
        checked.split_off(lookups.len())
    }
}
