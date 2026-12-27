//! Decides what a query with joins does next, given everything that's finished. Whoever runs it asks again after each step, so all of these decisions
//! go by the exact numbers of the tables that are stored.

use super::{ByRow, Estimates, Finished, GroupedRows, JoinRule, Joins, Left, Stage, find, independent};
use std::slice::from_ref;

/// What to do next.
#[derive(Debug)]
pub enum JoinStep {
    /// Stores the tables of these stages, all at the same time.
    Store(Vec<Stage>),
    /// Marks the rows of a stored table, see [`Stage::marks`].
    Mark(Stage),
    /// The last stage, with whatever comes after the joins.
    Last(Stage),
    /// The same, but the groups are for the rows of stored tables.
    ByRow(Stage, ByRow),
}

/// How the next step is chosen. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy)]
pub struct Choosing<'a> {
    pub rule: &'a JoinRule,
    pub at_once: AtOnce,
    pub by_row: ByRows,
}

/// Whether to group by the rows of a table instead of by its columns, see [`ByRow`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ByRows {
    Never,
    /// If that's probably faster.
    #[default]
    Adaptive,
    Always,
}

/// Which tables are read at the same time, if none of them needs another one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AtOnce {
    Never,
    /// Small ones, if that's probably faster.
    #[default]
    Small,
    Always,
}

/// If the last table has at least this many times as many rows as another one, storing the latter is right whatever is left of the others.
/// Otherwise, it could be better to look up rows from it, which is only known after the first one. Tables with 100,000 rows gain a bit more with 2
/// instead of 8, but a single thread may also have to store a million rows.
const FAR_LARGER: usize = 8;

/// How many rows can be stored in the time that it takes to find out for one whether others have the same values. Measured on Graviton5 with
/// texts of different lengths.
const TO_FIND: usize = 4;

impl Joins {
    /// `None` if the rule has no order for the tables that are left.
    pub fn next_step(&self, finished: &[Finished], Choosing { rule, at_once, by_row }: Choosing, estimates: &dyn Estimates) -> Option<JoinStep> {
        let mut stages = rule(self, finished, estimates);
        if !self.is_valid(finished, &stages) {
            debug_assert!(false, "{stages:?} after {finished:?}");
            return None;
        }
        Some(match &stages[..] {
            [last] => {
                let grouped = self.chosen_rows(last, finished, by_row, estimates);
                let last = stages.swap_remove(0);
                if grouped.is_empty() { JoinStep::Last(last) } else { JoinStep::ByRow(last, self.by_row(grouped, finished)) }
            }
            [Stage { marks: Some(_), .. }, ..] => JoinStep::Mark(stages.swap_remove(0)),
            _ => {
                stages.truncate(self.how_many(&stages, finished, at_once, estimates));
                JoinStep::Store(stages)
            }
        })
    }

    /// How many of the next stages to run at the same time. That's faster if they are small, because a single thread reads such a table.
    fn how_many(&self, stages: &[Stage], finished: &[Finished], at_once: AtOnce, estimates: &dyn Estimates) -> usize {
        let rows = |stage: &Stage| self.tables[stage.table].facts.estimated_rows.0;
        // If the statistics rule out all rows of the first one, the query is probably done after it.
        let has_rows = |first: &Stage| estimates.most(&first.left()) > 0;
        // If they are remote, most of the time goes to waiting, and it doesn't matter much if one was stored for nothing.
        let is_worth_it = |stage: &&Stage| {
            let is_far_smaller = || rows(stage).saturating_mul(FAR_LARGER) <= rows(&stages[stages.len() - 1]);
            estimates.is_for_one_thread(&stage.left()) && (estimates.is_remote(stage.table) || is_far_smaller())
        };
        let count = match at_once {
            AtOnce::Small if has_rows(&stages[0]) => stages[..self.at_once(stages, finished)].iter().take_while(is_worth_it).count(),
            AtOnce::Always => independent(stages),
            _ => 1,
        };
        // A stage on its own can also read a stored table again.
        count.max(1)
    }

    /// The tables whose rows the last stage should be grouped by, instead of by their columns.
    fn chosen_rows(&self, last: &Stage, finished: &[Finished], by_row: ByRows, estimates: &dyn Estimates) -> Vec<GroupedRows> {
        if self.running.is_some() || by_row == ByRows::Never {
            return vec![];
        }
        let all = self.grouped_rows(last, finished);
        if all.is_empty() || by_row == ByRows::Always {
            return all;
        }
        let left = last.left();
        // If a sample is cheaper than finding the rows with the same values, it's worth it to know whether that pays off.
        let to_find: usize = TO_FIND * all.iter().filter(|rows| !rows.are_different).map(|rows| find(rows.table, finished).rows).sum::<usize>();
        let rows = if estimates.price(from_ref(&left)) < to_find { estimates.about(from_ref(&left))[0] } else { self.guess_last(last, finished).min(estimates.most(&left) as f64) };
        self.worth_grouping(all, rows, finished)
    }

    /// About how many rows of the last table are left, without a sample. If its keys are spread evenly, as many have a match in another table as this
    /// one still has rows for each key that's possible. These are all of its rows, or the numbers between the smallest and largest key in the last
    /// table if there are fewer. For example, a year is only a small part of a calendar, but a large one of five years of orders.
    fn guess_last(&self, last: &Stage, finished: &[Finished]) -> f64 {
        self.tables[last.table].facts.estimated_rows.0 as f64 * last.lookups.iter().map(|other| self.share_with_match(last, *other, finished)).product::<f64>()
    }

    /// The same for just one of the tables, as a share of the rows.
    pub(crate) fn share_with_match(&self, last: &Stage, other: usize, finished: &[Finished]) -> f64 {
        if self.needs_match(last.table, other) != Some(true) {
            return 1.0;
        }
        let Finished { rows, key_values, .. } = find(other, finished);
        let all = self.tables[other].facts.estimated_rows.0.max(1) as f64;
        let shared: Vec<&usize> = key_values.keys().filter(|key| self.keys[**key].of.contains_key(&last.table)).collect();
        let possible = if shared.is_empty() { all } else { shared.into_iter().map(|key| self.different_numbers(last.table, *key)).product::<f64>().min(all) };
        (*rows as f64 / possible).min(1.0)
    }

    /// A table can't have more different values of a key than there are numbers between the smallest and the largest.
    pub fn different_numbers(&self, table: usize, key: usize) -> f64 {
        let bounds = self.keys[key].of[&table].bounds(&|column| self.tables[table].facts.of(column));
        (bounds.max as f64 - bounds.min as f64 + 1.0).max(1.0)
    }
}

impl Stage {
    /// The rows that are left after it.
    pub(super) fn left(&self) -> Left {
        Left { table: self.table, checked: [&self.lookups[..], &self.filters].concat() }
    }
}
