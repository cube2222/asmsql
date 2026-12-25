//! Decides in which order tables are read, and which ones look up rows in others.
//!
//! The next table to store is always the one with the fewest rows left, after its own filter and after looking them up in the tables
//! that are finished. So the largest one comes last, which is never stored. It has to be one whose rows can be looked up from a
//! single other table.
//!
//! There's one exception: strings that are only needed for the rows that are left. A few thousand of these can be in all pages of a
//! table, which then have to be decompressed. If other tables remove most of the rows first, that's not necessary.
//!
//! Every table is read once in any order. So what a wrong choice costs is mostly to store rows that something else could have
//! removed before, or that don't have to be stored at all. That's at most as much as storing the whole table, and if this takes less
//! time than finding out more, the rule doesn't ask.

use super::{Finished, Joins, Stage};
use std::{cmp::Reverse, collections::BTreeSet};

/// The rows of a table that pass its filter, and have a match in some finished tables.
#[derive(Clone, Debug, PartialEq)]
pub struct Left {
    pub table: usize,
    pub checked: Vec<usize>,
}

/// What the rule can ask about tables that aren't finished.
pub trait Estimates {
    /// How many rows these are at most, as far as that's known without reading anything.
    fn most(&self, left: &Left) -> usize;

    /// About how many rows these are, for several tables at once. Something has to be read for that, unless it was before.
    fn about(&self, left: &[Left]) -> Vec<f64>;

    /// How many rows could be stored in the time that this takes. That's 0 if nothing has to be read anymore.
    fn price(&self, left: &[Left]) -> usize;

    /// How many rows could be stored in the time that it takes to read the strings that are only needed for these rows, if there are
    /// about this many.
    fn reading_texts(&self, left: &Left, rows: f64) -> f64;

    /// About how many rows of a table that pass its filter have the same key. This may have to read something as well.
    fn rows_per_key(&self, table: usize, keys: &BTreeSet<usize>) -> f64;
}

/// If a key has more rows than this, combining tables by it can make far more rows than there are in the end.
const FEW_PER_KEY: f64 = 2.0;

/// Looking up rows in one more table is worth it if it removes at least this share of them.
const ENOUGH_REMOVED: f64 = 0.15;

/// If a table can't remove more rows than another one does, it still helps to look them up there first, if that makes both together
/// take at most this share of the time.
const ENOUGH_FASTER: f64 = 0.8;

/// Roughly how many nanoseconds it takes to read a value.
const READ: f64 = 1.0;

/// A table that could be stored next.
struct Candidate {
    table: usize,
    /// What its rows are looked up by.
    keys: BTreeSet<usize>,
    /// Finished tables that nothing has looked up yet.
    lookups: Vec<usize>,
    /// Others that could also remove some rows.
    filters: Vec<usize>,
    /// The same, but one of those before removes all of these rows as well. Each with that one.
    covered: Vec<(usize, usize)>,
}

impl Candidate {
    fn left(&self) -> Left {
        Left { table: self.table, checked: [&self.lookups[..], &self.filters].concat() }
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
    /// Only the first stage uses estimates, and the others go by the sizes of whole tables. Nobody knows yet how many rows the tables
    /// before them are going to have, and the rule is asked again then.
    pub fn smallest_first(&self, finished: &[Finished], last: Option<usize>, estimates: &dyn Estimates) -> Vec<Stage> {
        let left = (0..self.tables.len()).filter(|table| finished.iter().all(|finished| finished.stage.table != *table)).collect();
        let mut progress = Progress { stages: finished.iter().map(|finished| finished.stage.clone()).collect(), left };
        while !progress.left.is_empty() {
            let is_next = progress.stages.len() == finished.len();
            let Candidate { table, keys, lookups, filters, .. } = if is_next { self.next(&progress, last, finished, estimates) } else { self.guess(&progress, last) };
            progress.left.retain(|other| *other != table);
            progress.stages.push(Stage { table, lookups, filters, keys });
        }
        progress.stages.split_off(finished.len())
    }

    /// The candidate with the fewest rows left.
    fn next(&self, progress: &Progress, last: Option<usize>, finished: &[Finished], estimates: &dyn Estimates) -> Candidate {
        let (mut candidates, others) = self.candidates(progress, last);
        let mut best = self.without_reading(&candidates, estimates);
        if best.is_none() {
            candidates.extend(few_per_key(others, candidates.is_empty(), estimates));
            best = self.without_reading(&candidates, estimates);
        }
        let best = best.unwrap_or_else(|| {
            let left: Vec<Left> = candidates.iter().map(Candidate::left).collect();
            let costs: Vec<f64> = left.iter().zip(estimates.about(&left)).map(|(left, rows)| rows + estimates.reading_texts(left, rows)).collect();
            (0..costs.len()).min_by(|a, b| costs[*a].total_cmp(&costs[*b])).expect("there are some")
        });
        let mut next = candidates.swap_remove(best);
        next.filters = self.worth_it(&next, finished, estimates);
        next
    }

    /// The position of the best candidate if there's only one, or if a wrong choice can't cost more than finding out which one is the
    /// best.
    fn without_reading(&self, candidates: &[Candidate], estimates: &dyn Estimates) -> Option<usize> {
        let left: Vec<Left> = candidates.iter().map(Candidate::left).collect();
        let most: Vec<usize> = left.iter().map(|left| estimates.most(left)).collect();
        // If there could be as many, one with a filter probably has fewer.
        let is_whole = |i: usize| self.tables[candidates[i].table].filter.is_empty();
        let smallest = (0..left.len()).min_by_key(|i| (most[*i], is_whole(*i), Reverse(candidates[*i].keys.len())))?;
        (left.len() == 1 || most[smallest] <= estimates.price(&left)).then_some(smallest)
    }

    /// The same without any estimates.
    fn guess(&self, progress: &Progress, last: Option<usize>) -> Candidate {
        let (ready, others) = self.candidates(progress, last);
        let candidates = if ready.is_empty() { others } else { ready };
        let best = candidates.into_iter().min_by_key(|candidate| (self.tables[candidate.table].schema.estimated_rows, Reverse(candidate.keys.len())));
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
        let (mut filters, mut covered) = (vec![], vec![]);
        // Later ones have often been filtered by earlier ones.
        for stage in others.into_iter().rev() {
            match lookups.iter().chain(&filters).find(|table| progress.covers(**table, stage)) {
                Some(by) => covered.push((stage.table, *by)),
                None => filters.push(stage.table),
            }
        }
        Candidate { table, keys, lookups, filters, covered }
    }

    /// The filters that remove enough rows, or that make it faster to remove them.
    fn worth_it(&self, Candidate { table, lookups, filters, covered, .. }: &Candidate, finished: &[Finished], estimates: &dyn Estimates) -> Vec<usize> {
        let find = |table: usize| finished.iter().find(|finished| finished.stage.table == table).expect("it's stored");
        // Which share of the rows is left, if they have passed some others already.
        let share = |checked: &[usize], filter: usize| {
            let without = Left { table: *table, checked: checked.to_vec() };
            let with = Left { table: *table, checked: [checked, &[filter]].concat() };
            if estimates.price(std::slice::from_ref(&with)) == 0 {
                let rows = estimates.about(&[without, with]);
                return rows[1] / rows[0];
            }
            // If only some of its rows are left, that's probably also about how many of the keys are.
            find(filter).rows as f64 / self.tables[filter].schema.estimated_rows.max(1) as f64
        };
        let mut checked = lookups.clone();
        for filter in filters {
            if share(&checked, *filter) <= 1.0 - ENOUGH_REMOVED {
                checked.push(*filter);
            }
        }
        for (filter, by) in covered {
            let (own, other) = (lookup_cost(find(*filter)), lookup_cost(find(*by)));
            if own < ENOUGH_FASTER * other && own + share(&[], *filter) * other <= ENOUGH_FASTER * other {
                checked.push(*filter);
            }
        }
        checked.split_off(lookups.len())
    }
}

/// Of the candidates that leave out a key, the ones whose rows don't share the others too often. If there's nothing else, the best ones.
fn few_per_key(candidates: Vec<Candidate>, are_all: bool, estimates: &dyn Estimates) -> impl Iterator<Item = Candidate> {
    let rows: Vec<f64> = candidates.iter().map(|candidate| estimates.rows_per_key(candidate.table, &candidate.keys)).collect();
    let fewest = if are_all { rows.iter().copied().fold(f64::INFINITY, f64::min) } else { 0.0 };
    candidates.into_iter().zip(rows).filter(move |(_, rows)| *rows <= fewest.max(FEW_PER_KEY)).map(|(candidate, _)| candidate)
}

/// Roughly how many nanoseconds it takes to look up a row, including reading its columns.
fn lookup_cost(Finished { stage, lookup_time, .. }: &Finished) -> f64 {
    stage.keys.len() as f64 * READ + lookup_time
}
