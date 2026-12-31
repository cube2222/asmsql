//! Finds any order for the tables that are left, if the usual [rule](super::rule) gets stuck. That's rare: it takes several outer or semi joins that need the same
//! tables. Of random queries with up to 8 tables, it was about one in 40,000.

use super::{Joins, Progress, Stage};
use std::collections::BTreeSet;

/// How many stages to try. That takes up to 0.1 s.
const MOST_TRIES: usize = 10_000;

impl Joins {
    /// Stages that finish everything, or `None` if there are none, or if it takes too long to find some.
    pub(super) fn any_stages(&self, progress: &Progress) -> Option<Vec<Stage>> {
        Search { joins: self, seen: BTreeSet::new(), tries: MOST_TRIES }.finish(progress)
    }
}

struct Search<'a> {
    joins: &'a Joins,
    /// Where it was already, so that it never goes round in circles.
    seen: BTreeSet<State>,
    tries: usize,
}

/// What's left, what's stored by which keys and with which others, what can be read again, and what's done.
type State = (BTreeSet<usize>, Vec<(usize, BTreeSet<usize>, Vec<usize>)>, BTreeSet<usize>, BTreeSet<usize>);

impl Search<'_> {
    fn finish(&mut self, progress: &Progress) -> Option<Vec<Stage>> {
        if progress.is_done() {
            return Some(vec![]);
        }
        for stage in self.next(progress) {
            self.tries = self.tries.checked_sub(1)?;
            let mut after = progress.clone();
            if after.add(&stage) && after.can_go_on() && self.seen.insert(state(&after)) && let Some(rest) = self.finish(&after) {
                return Some([vec![stage], rest].concat());
            }
        }
        None
    }

    /// Everything that could come next, starting with what gets furthest. Not all of it is possible.
    fn next(&self, progress: &Progress) -> Vec<Stage> {
        let Joins { tables, links, .. } = self.joins;
        let mut left: Vec<(usize, bool)> = progress.left.iter().map(|table| (*table, false)).collect();
        left.sort_by_key(|(table, _)| tables[*table].facts.estimated_rows);
        left.extend(progress.waiting.iter().filter(|table| progress.can_be_read_again(**table)).map(|table| (*table, true)));
        let (mut stages, mut stored) = (vec![], vec![]);
        for (table, again) in left {
            let stage = |keys: BTreeSet<usize>, marks: Option<usize>| {
                let is_end = keys.is_empty() && marks.is_none();
                // Rows without a match can only be added at the end.
                let lookups = progress.lookups(table, &|other, link| Some(other) != marks && (is_end || !link.is_some_and(|link| progress.is_only_at_the_end(link, table, other))));
                Stage { table, again, lookups, filters: vec![], keys, marks }
            };
            let marked = progress.waiting.iter().filter(|other| progress.marks(table, **other).is_some());
            stages.extend(marked.map(|other| stage(BTreeSet::new(), Some(*other))));
            stages.push(stage(BTreeSet::new(), None));
            let others = (0..tables.len()).filter(|other| *other != table && tables[*other].side == tables[table].side);
            let shared = others.map(|other| self.joins.without_constants(&self.joins.keys_of(table) & &self.joins.keys_of(other)));
            let of_links = links.iter().filter(|link| link.right == table || link.left.contains(&table)).map(|link| link.keys.clone());
            let all = [progress.shared(table)].into_iter().chain(shared).chain(of_links).filter(|keys| !keys.is_empty());
            let mut ways: Vec<BTreeSet<usize>> = vec![];
            all.for_each(|keys| if !ways.contains(&keys) { ways.push(keys) });
            stored.extend(ways.into_iter().map(|keys| stage(keys, None)));
        }
        stages.extend(stored);
        stages
    }
}

fn state(progress: &Progress) -> State {
    let waiting = |table: &&usize| progress.waiting.contains(table);
    let stored = progress.all_stored().iter().filter(|stage| waiting(&&stage.table)).map(|stage| (stage.table, stage.keys.clone(), stage.lookups.clone())).collect();
    let again = progress.waiting.iter().filter(|table| progress.can_be_read_again(**table)).map(|table| table * 2 + progress.is_marked(*table) as usize).collect();
    (progress.left.clone(), stored, again, progress.done.clone())
}
