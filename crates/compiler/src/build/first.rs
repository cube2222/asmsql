//! If only the first groups by their keys are needed, rows of all others are skipped as early as possible:
//!
//! ```text
//! SELECT day, count(*) FROM sales GROUP BY day ORDER BY day DESC LIMIT 7
//! SELECT user, text, count(*) FROM hits GROUP BY user, text LIMIT 10          any groups are right, so these are the first ones by user and text
//! ```
//!
//! Once there are 7 different days, no day before the 7th best one of them can be in the result. So that's a bound for all rows, as for [rows that are
//! sorted](super::order), and it only gets better. It never rules out a row of a group that's in the result, so these groups are complete. All others may
//! have only some of their rows, so they are left out in the end, before anything about them can fail.
//!
//! Rows and groups are compared by a single word, with the first bits of the keys. Whoever runs the query finds the bound from the words of the groups that a thread
//! has so far.

use super::{Ending, Query, Table, groups::Level, order::Packing, output::Groups, steps::Steps};
use crate::{Bounds, Expr, FirstGroups, Input, Pipeline, SortKey, Step, Value};
use std::cmp::Reverse;

/// Without an order, the groups are sorted only because of this, so there should be few of them.
const MOST_WITHOUT_ORDER: usize = 10_000;

pub struct FirstKeys {
    needed: usize,
    /// The first keys that the result is sorted by, in terms of the columns of the groups. They only depend on the group's own keys.
    pub sort: Vec<SortKey>,
    /// The same for rows.
    packing: Packing,
}

impl FirstKeys {
    /// `None` if that isn't possible, or not worth it.
    pub fn new(query: &Query, ending: &Ending, table: &Table) -> Option<Self> {
        let needed = ending.limit?.checked_add(ending.offset)?;
        let facts = table.facts();
        // Anything else between the groups and the limit could leave some of them out.
        let is_possible = query.sets.is_empty() && query.having.is_none() && ending.windows.is_none() && ending.first_of_each.is_none();
        if !is_possible || needed == 0 || needed >= facts.estimated_rows.0 / 2 || ending.sort.is_empty() && needed > MOST_WITHOUT_ORDER {
            return None;
        }
        let bounds = |number: usize| facts.of(number);
        let of_row = |key: &SortKey| key.map(|expr| expr.with_columns(&|number| query.keys[number].clone()));
        // If it could fail, that would count for all rows. And for groups, there are no kernels that calculate texts.
        let is_usable = |key: &&SortKey| {
            let is_about_keys = key.expr.column_numbers().iter().all(|number| *number < query.keys.len());
            let is_possible = |of_row: Expr| !of_row.has_made() && !of_row.can_fail(&bounds);
            is_about_keys && !key.expr.needs_table() && is_possible(of_row(key).expr)
        };
        let own;
        let sort = if ending.sort.is_empty() {
            own = by_keys(query, &bounds);
            &own
        } else {
            ending.sort
        };
        let sort: Vec<SortKey> = sort.iter().take_while(is_usable).cloned().collect();
        let of_rows: Vec<SortKey> = sort.iter().map(of_row).collect();
        Some(FirstKeys { needed, packing: Packing::of_first(&of_rows, &bounds)?, sort })
    }

    /// Adds the filters that skip rows. They only do something once there's a bound.
    pub fn filter(&self, table: &mut Table) {
        // Just the first key is enough for most rows, and then nobody has to read the others for these.
        for (keys, is_first) in [(1, true), (self.packing.keys_in_first_word(), false)] {
            if is_first || keys > 1 {
                let mut steps = Steps::default();
                self.packing.keep_first(&mut steps, keys, &mut |steps, input| table.passing_input(steps, input));
                table.add_filter_with_bound(steps, is_first);
            }
        }
    }

    /// The first word of a group, given what the keys are called there.
    fn word(&self, sort: &[SortKey], steps: &mut Steps, groups: &mut Groups) -> Value {
        let packing = self.packing.with_keys(sort);
        packing.first_word(steps, packing.keys_in_first_word(), &mut |steps, input| groups.input(steps, input))
    }

    /// Leaves out complete groups that come after the last bound, because some of their rows may have been skipped. Then a sum of only some values could be too large,
    /// or a calculation with it could fail.
    pub fn keep(&self, steps: &mut Steps, groups: &mut Groups) {
        let word = self.word(&self.sort, steps, groups);
        steps.push(Step::KeepFirst(word));
    }

    /// What the runtime needs for finding the bound, given the grouping whose groups it looks at. The bounds are about the rows.
    pub fn finish(&self, query: &Query, level: &Level, bounds: &dyn Fn(usize) -> Bounds) -> FirstGroups {
        let complete = level.complete();
        let place = |key: usize| level.keys().iter().position(|own| *own == query.keys[key]).expect("a part of a group has all of its keys");
        let sort: Vec<SortKey> = self.sort.iter().map(|key| key.map(|expr| expr.map_columns(&place))).collect();
        let mut steps = Steps::default();
        let mut groups = Groups::new(&mut steps, complete);
        let word = self.word(&sort, &mut steps, &mut groups);
        steps.push(Step::Output { cells: vec![word] });
        FirstGroups {
            needed: self.needed,
            words: Pipeline { layout: complete.stored.layout.clone(), loops: vec![steps.build(Input::Slots)], ..Pipeline::default() },
            are_whole: level.keys().len() == query.keys.len(),
            key: self.packing.first_key(bounds),
        }
    }
}

/// If any groups are right, the ones that come first by their keys. A number with many possible values is the best one to start with, because it takes little
/// to read, and rules out the most. Without a number, there's no order: texts often start with the same bytes, and many rows have an empty one.
fn by_keys(query: &Query, bounds: &dyn Fn(usize) -> Bounds) -> Vec<SortKey> {
    let can_be_sorted = |number: &usize| {
        let ty = query.keys[*number].ty;
        !ty.is_text() || ty.is_string()
    };
    let mut keys: Vec<usize> = (0..query.keys.len()).filter(can_be_sorted).collect();
    let range = |number: &usize| {
        let Bounds { min, max, .. } = query.keys[*number].clone().ordered().bounds(bounds);
        max as i128 - min as i128
    };
    let is_text = |number: &usize| query.keys[*number].ty.is_text();
    keys.sort_by_key(|number| if is_text(number) { Reverse(-1) } else { Reverse(range(number)) });
    if keys.first().is_none_or(is_text) {
        return vec![];
    }
    keys.into_iter().map(|number| SortKey { expr: Expr::column(number, query.keys[number].ty), descending: false, nulls_first: false }).collect()
}
