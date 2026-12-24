//! Decides in which order tables are read, and which ones look up rows in others.

use super::{Finished, Joins, Stage};
use std::{cmp::Reverse, collections::BTreeSet};

impl Joins {
    /// Goes by about how many rows the tables have, from the smallest to the largest. `last` is a table that has to be the last
    /// one, whatever its size is.
    ///
    /// The next table is always one whose keys are all in a single other table that isn't finished, so that its rows can be looked
    /// up from there. If there's none, the joins form a cycle. Then some of the keys are left out, and compared at the end.
    pub fn smallest_first(&self, finished: &[Finished], last: Option<usize>) -> Vec<Stage> {
        let mut left: Vec<usize> = (0..self.tables.len()).filter(|table| finished.iter().all(|finished| finished.stage.table != *table)).collect();
        left.sort_by_key(|table| self.tables[*table].schema.estimated_rows);
        let is_looked_up = |table: usize| finished.iter().any(|finished| finished.stage.lookups.contains(&table));
        // Tables that nothing has looked up yet, and their keys.
        let mut waiting: Vec<(usize, BTreeSet<usize>)> =
            finished.iter().map(|finished| (finished.stage.table, finished.stage.keys.clone())).filter(|(table, _)| !is_looked_up(*table)).collect();
        let mut stages = vec![];
        while !left.is_empty() {
            let (table, keys) = self.next(&left, last);
            left.retain(|other| *other != table);
            // The smallest table that can do it looks them up, which makes it even smaller.
            let own = self.keys_of(table);
            let lookups = waiting.extract_if(.., |(_, keys)| keys.is_subset(&own)).map(|(table, _)| table).collect();
            waiting.push((table, keys.clone()));
            stages.push(Stage { table, lookups, keys });
        }
        stages
    }

    /// One of the tables that are left, which are sorted, and the keys to look up its rows with.
    fn next(&self, left: &[usize], last: Option<usize>) -> (usize, BTreeSet<usize>) {
        if let [table] = left[..] {
            return (table, BTreeSet::new());
        }
        let candidates = || left.iter().copied().filter(|table| Some(*table) != last);
        let others = |table: usize| left.iter().copied().filter(move |other| *other != table);
        for table in candidates() {
            let shared = self.shared(table, others(table));
            if others(table).any(|other| shared.is_subset(&self.keys_of(other))) {
                return (table, shared);
            }
        }
        // The others have to stay connected without it.
        let table = candidates().find(|table| self.are_connected(&others(*table).collect::<Vec<_>>())).expect("there are always two of these");
        // The more keys, the fewer rows match. With the same number, the smallest one gets even smaller.
        let keys = others(table).map(|other| self.shared(table, [other])).min_by_key(|shared| Reverse(shared.len()));
        (table, keys.expect("there are others"))
    }
}
