//! Decides in which order tables are read, and which ones look up rows in others.
//!
//! The next table to store is always the one with the fewest rows left, after its own filter and after looking them up in the tables
//! that are finished. So the largest one comes last, which is never stored. It has to be one whose rows can be looked up from a
//! single other table.
//!
//! There's one exception: strings that are only needed for the rows that are left. A few thousand of these can be in all pages of a
//! table, which then have to be decompressed. If other tables remove most of the rows first, that's not necessary.
//!
//! For joins that aren't inner ones, either side can be the smaller one. If it's the right side, it's stored and looked up, like all
//! others. If it's the left side, there are four ways to go on after it's stored:
//!
//! - For `SEMI JOIN` and the like, the right side marks its rows, and then it's read again.
//! - For outer joins, the right side can come last, and the rows without a match after it.
//! - If there are other tables left, it can filter the right side, which is stored then. After that, it's read again.
//! - If only the best match counts, the right side finds that for each of its rows, and then it's read again. That's only worth it if there are far fewer.
//!
//! If something after the joins goes by the order of the rows in a table, that one comes last in any case.
//!
//! Every table is read once in any order. So what a wrong choice costs is mostly to store rows that something else could have
//! removed before, or that don't have to be stored at all. That's at most as much as storing the whole table, and if this takes less
//! time than finding out more, the rule doesn't ask.

use super::{Finished, Joins, LinkKind, Progress, Stage, best::FAR_MORE, independent};
use std::{cmp::Reverse, collections::{BTreeMap, BTreeSet}};

/// The rows of a table that are left after its filter, and after looking them up in some finished tables. If the table is stored
/// already, it's about these rows.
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

    /// Whether every read of a table takes a while to start.
    fn is_remote(&self, table: usize) -> bool;

    /// Whether several threads couldn't share the work of reading these rows.
    fn is_for_one_thread(&self, left: &Left) -> bool;
}

/// If a key has more rows than this, combining tables by it can make far more rows than there are in the end.
const FEW_PER_KEY: f64 = 2.0;

/// Looking up rows in one more table is worth it if it removes at least this share of them. It hardly matters: from 0.05 to 0.5, all joins
/// in TPC-H, TPC-DS and our synthetic ones but one kept their order, and so did the first half of the Join Order Benchmark.
const ENOUGH_REMOVED: f64 = 0.15;

/// If a table can't remove more rows than another one does, it still helps to look them up there first, if that makes both together
/// take at most this share of the time. With 0.4, synthetic joins with a cycle or with the same key in three tables took up to 1.5 times
/// as long, and one query in TPC-H 1.07 times. With 1.0, some got faster and others slower, by less than a tenth.
const ENOUGH_FASTER: f64 = 0.8;

/// Roughly how many nanoseconds it takes to read a value.
const READ: f64 = 1.0;

/// A table that could be read next.
struct Candidate {
    /// Its filters are those that could also remove some rows, once somebody has [looked for them](Joins::find_filters).
    stage: Stage,
    /// Other filters, but one of those before removes all of these rows as well. Each with that one.
    covered: Vec<(usize, usize)>,
    /// If it's only stored to filter another table, which has to be stored after it.
    then: Option<usize>,
    /// How many times each of its rows counts, compared with other candidates.
    times: usize,
}

impl Candidate {
    fn left(&self) -> Left {
        self.stage.left()
    }
}

impl Progress<'_> {
    /// Whether all rows that have a match in a stored table certainly have one in an earlier one as well.
    fn covers(&self, table: usize, earlier: &Stage) -> bool {
        // Tables that were read again can have filtered what they look up.
        let (mut next, mut seen) = (vec![table], BTreeSet::new());
        while let Some(Stage { table, lookups, filters, keys, .. }) = next.pop().and_then(|table| self.stored(table)) {
            if seen.insert(*table) && earlier.keys.is_subset(keys) {
                if lookups.iter().chain(filters).any(|other| *other == earlier.table) {
                    return true;
                }
                next.extend(lookups.iter().chain(filters));
            }
        }
        false
    }

    /// The links that aren't done yet and that only a single table can do, because all others with their keys are looked up already. For each of these tables. If
    /// several could, but all of them are stored, one has to be read again for that. That's the one that was stored last.
    fn own_links(&self, joins: &Joins) -> BTreeMap<usize, Vec<usize>> {
        let unfinished = self.unfinished();
        let owner = |link: usize| {
            let possible: Vec<usize> = joins.links[link].left.iter().copied().filter(|left| unfinished.contains(left)).collect();
            match possible[..] {
                [only] => Some(only),
                _ if possible.iter().all(|table| self.waiting.contains(table)) => self.waiting.iter().copied().rfind(|table| possible.contains(table)),
                _ => None,
            }
        };
        let mut own = BTreeMap::<usize, Vec<usize>>::new();
        for link in (0..joins.links.len()).filter(|link| !self.done.contains(link)) {
            if let Some(table) = owner(link) {
                own.entry(table).or_default().push(link);
            }
        }
        own
    }

    /// Whether a table was stored for a link, but another one with the same keys has done that since then. Nothing on its own side can look it up like that,
    /// so it has to be stored again.
    fn is_left_over(&self, table: usize) -> bool {
        self.can_be_read_again(table) && !self.is_compared_later(table) && !self.is_root(table) && self.stored(table).is_some_and(|stage| !self.shared(table).is_subset(&stage.keys))
    }
}

impl Joins {
    /// All stages that are left. `last` is a table that has to be the last one, whatever its size is, if that's possible.
    ///
    /// Only the first stage uses estimates, and the others go by the sizes of whole tables. Nobody knows yet how many rows the tables
    /// before them are going to have, and the rule is asked again then. There should always be a way. If there's none, nothing is returned.
    pub fn smallest_first(&self, finished: &[Finished], last: Option<usize>, estimates: &dyn Estimates) -> Vec<Stage> {
        let last = self.tables.iter().position(|table| table.keeps_order).or(last);
        let progress = Progress::new(self, finished);
        if progress.is_done() {
            return vec![];
        }
        let first = self.next(&progress, last, finished, estimates);
        let more = first.as_ref().and_then(|first| self.with_more_keys(first, &progress, estimates));
        // If a table waits to be looked up by keys that only one other table can have, the one that is usually next can get in the way. Then those that were expected back then still work.
        let mut ways = more.into_iter().chain(first).chain(std::iter::once_with(|| self.guess(&progress, last)).flatten());
        let stages = ways.find_map(|first| self.with_rest(first, progress.clone(), last)).or_else(|| self.any_stages(&progress));
        debug_assert!(stages.is_some(), "no way to go on after {:?}, for {}", finished.iter().map(|finished| &finished.stage).collect::<Vec<_>>(), self.shape());
        stages.unwrap_or_default()
    }

    /// The first stage and all others after it. `None` if this gets stuck.
    fn with_rest(&self, first: Stage, mut progress: Progress, last: Option<usize>) -> Option<Vec<Stage>> {
        let (mut stages, mut next) = (vec![], Some(first));
        while stages.len() < 5 * self.tables.len() {
            let stage = next?;
            let is_possible = progress.add(&stage);
            stages.push(stage);
            if !is_possible || progress.is_done() {
                return is_possible.then_some(stages);
            }
            next = self.guess(&progress, last);
        }
        None
    }

    /// If the joins form a cycle, the rows that share the keys of a stage can be far too many. Then this adds those that the table and another one both get from others, see
    /// [`Progress::possible`]. A table that's read again still has what it got when it was stored before.
    fn with_more_keys(&self, stage: &Stage, progress: &Progress, estimates: &dyn Estimates) -> Option<Stage> {
        let Stage { table, ref keys, .. } = *stage;
        let mut after = progress.clone();
        if keys.is_empty() || !progress.has_single() || !after.add(stage) || !after.is_compared_later(table) || after.has_links(table) {
            return None;
        }
        let own = &self.keys_of(table) | &after.gained;
        let shared = |other: &usize| self.without_constants(&own & &(&self.keys_of(*other) | &after.possible(*other)));
        let is_more = |all: &BTreeSet<usize>| all.len() > keys.len() && all.is_superset(keys) && all.iter().all(|key| self.can_be_gained(*key));
        let more = after.left.iter().filter(|other| self.tables[**other].side.is_none()).map(shared).filter(is_more).max_by_key(|all| all.len())?;
        (estimates.rows_per_key(table, keys) > FEW_PER_KEY).then(|| Stage { keys: more, ..stage.clone() })
    }

    /// How many of these stages can run at the same time, starting with the first one, without missing that one could have ruled out some rows of
    /// another one. It's only faster if they have to wait for something, or can't keep all threads busy. And once it's known how many rows the
    /// first one has, others could turn out to be better.
    pub fn at_once(&self, stages: &[Stage], finished: &[Finished]) -> usize {
        let progress = Progress::new(self, finished);
        let is_filtered = |number: usize| {
            let stage = &stages[number];
            let mut before = progress.all_stored().iter().chain(&stages[..number]);
            before.any(|other| !stage.lookups.contains(&other.table) && progress.can_filter(stage.table, other))
        };
        (0..independent(stages)).take_while(|number| *number == 0 || !is_filtered(*number)).count().max(1)
    }

    /// The candidate with the fewest rows left.
    fn next(&self, progress: &Progress, last: Option<usize>, finished: &[Finished], estimates: &dyn Estimates) -> Option<Stage> {
        let (mut candidates, mut others) = self.candidates(progress, last, finished);
        candidates.iter_mut().chain(&mut others).for_each(|candidate| self.find_filters(candidate, progress));
        let mut best = self.without_reading(&candidates, estimates);
        if best.is_none() {
            candidates.extend(few_per_key(others, candidates.is_empty(), estimates));
            best = self.without_reading(&candidates, estimates);
        }
        let best = best.or_else(|| {
            let left: Vec<Left> = candidates.iter().map(Candidate::left).collect();
            let then: Vec<Left> = candidates.iter().filter_map(|candidate| Some(Left { table: candidate.then?, checked: vec![] })).collect();
            let rows = estimates.about(&[&left[..], &then].concat());
            let (rows, mut then) = (&rows[..left.len()], rows[left.len()..].iter());
            let cost = |((candidate, left), rows): ((&Candidate, &Left), &f64)| {
                // If only some of the rows are left, that's probably also about how many of the other ones have a match. And with few rows, there are only so many matches.
                let share = (rows / self.tables[left.table].facts.estimated_rows.0.max(1) as f64).min(1.0);
                let after = candidate.then.map_or(0.0, |table| {
                    let all = then.next().expect("it's one of these");
                    let different = candidate.stage.keys.iter().map(|key| self.different_numbers(table, *key)).product::<f64>().min(*all);
                    (share * all).min(rows * all / different.max(1.0))
                });
                rows * candidate.times as f64 + estimates.reading_texts(left, *rows) + after
            };
            let costs: Vec<f64> = candidates.iter().zip(&left).zip(rows).map(cost).collect();
            (0..costs.len()).min_by(|a, b| costs[*a].total_cmp(&costs[*b]))
        });
        let next = candidates.swap_remove(best?);
        Some(Stage { filters: self.worth_it(&next, finished, estimates), ..next.stage })
    }

    /// The position of the best candidate if there's only one, or if a wrong choice can't cost more than finding out which one is the
    /// best.
    fn without_reading(&self, candidates: &[Candidate], estimates: &dyn Estimates) -> Option<usize> {
        let left: Vec<Left> = candidates.iter().map(Candidate::left).collect();
        let most: Vec<usize> = left.iter().zip(candidates).map(|(left, candidate)| estimates.most(left).saturating_mul(candidate.times)).collect();
        // If there could be as many, one with a filter probably has fewer.
        let is_whole = |i: usize| !self.tables[candidates[i].stage.table].is_filtered();
        let smallest = (0..left.len()).min_by_key(|i| (most[*i], candidates[*i].then.is_some(), is_whole(*i), Reverse(candidates[*i].stage.keys.len())))?;
        (left.len() == 1 || most[smallest] <= estimates.price(&left)).then_some(smallest)
    }

    /// The same without any estimates.
    fn guess(&self, progress: &Progress, last: Option<usize>) -> Option<Stage> {
        let (ready, others) = self.candidates(progress, last, &[]);
        let candidates = if ready.is_empty() { others } else { ready };
        let rows = |candidate: &Candidate| self.tables[candidate.stage.table].facts.estimated_rows.0.saturating_mul(candidate.times);
        let best = candidates.into_iter().min_by_key(|candidate| (candidate.then.is_some(), rows(candidate), Reverse(candidate.stage.keys.len())));
        Some(best?.stage)
    }

    /// The tables that can come next. First those whose keys are all in a single other table, so that its rows can be looked up from
    /// there. For the others, some keys have to be left out, because the joins form a cycle. These are compared later. There can be
    /// several ways to do that.
    fn candidates(&self, progress: &Progress, last: Option<usize>, finished: &[Finished]) -> (Vec<Candidate>, Vec<Candidate>) {
        // Stored tables have to be read again if they have marks, or if only they can do some link.
        let own_links = progress.own_links(self);
        let again = progress.waiting.iter().copied().filter(|table| progress.is_marked(*table) || own_links.contains_key(table) || progress.is_left_over(*table));
        let left: Vec<usize> = progress.left.iter().copied().chain(again).collect::<BTreeSet<_>>().into_iter().collect();
        let (mut ready, mut with_less) = (vec![], vec![]);
        // Rows that only one side of a full join has don't have these keys, so nothing can be compared later.
        let has_full = self.links.iter().any(|link| link.kind.keeps_right());
        let candidate = |table: usize, keys: BTreeSet<usize>| self.candidate(table, keys, None, &left, progress);
        for &table in &left {
            let side = self.tables[table].side;
            let own_links = own_links.get(&table).map_or(&[][..], |links| links);
            let own: Vec<usize> = own_links.iter().copied().filter(|link| left.contains(&self.links[*link].right)).collect();
            // Tables where others look for the best match are only stored for that, and look up everything else before.
            if !own.is_empty() && self.best_of(table).is_some() {
                continue;
            }
            if own.is_empty() {
                let others: Vec<usize> = left.iter().copied().filter(|other| *other != table && self.tables[*other].side == side).collect();
                let root = side.filter(|link| self.links[*link].right == table);
                if others.is_empty() {
                    // The last one has to wait for the other sides.
                    if side.is_none() && left.len() > 1 {
                        continue;
                    }
                    ready.push(candidate(table, side.map_or(BTreeSet::new(), |link| self.links[link].keys.clone())));
                    continue;
                }
                let shared = self.shared(table, others.iter().copied());
                // The table with the keys of a side is the last one there, and the same goes for the only one that can do a full join.
                let is_full = |link: &usize| self.links[*link].kind.keeps_right();
                if root.is_some() || own_links.iter().any(is_full) {
                    continue;
                } else if others.iter().any(|other| shared.is_subset(&self.keys_of(*other))) {
                    ready.push(candidate(table, shared));
                } else if side.is_none() && !has_full && self.are_connected_without(table, &others) {
                    let ways: BTreeSet<BTreeSet<usize>> = others.iter().map(|other| self.shared(table, [*other])).filter(|keys| !keys.is_empty()).collect();
                    with_less.extend(ways.into_iter().map(|keys| candidate(table, keys)));
                }
                continue;
            }
            // Those that it was stored for come first.
            let is_stored = |link: usize| {
                let is_waiting = progress.waiting.contains(&table) && !progress.is_marked(table);
                is_waiting && progress.stored(table).is_some_and(|stage| stage.keys == self.links[link].keys)
            };
            let has_stored = own.iter().any(|link| is_stored(*link));
            for link in own.into_iter().filter(|link| !has_stored || is_stored(*link)) {
                let super::Link { right, kind, ref keys, finds_best, .. } = self.links[link];
                // A full join also has to be the end.
                let is_full = |other: &usize| *other != link && !progress.done.contains(other) && self.links[*other].kind.keeps_right();
                let has_others = left.len() > 2 || (0..self.links.len()).any(|other| is_full(&other));
                if left.iter().any(|other| *other != right && self.links_around(self.tables[*other].side).any(|around| around == link)) {
                    continue;
                }
                match (is_stored(link), kind) {
                    // It was stored for that.
                    (true, LinkKind::Semi | LinkKind::Anti | LinkKind::Mark) => return (vec![self.candidate(right, BTreeSet::new(), Some(table), &left, progress)], vec![]),
                    (true, LinkKind::Left | LinkKind::Full) if !has_others && self.can_come_last(link, table) => {
                        let last = self.candidate(right, BTreeSet::new(), None, &left, progress);
                        if progress.clone().add(&last.stage) {
                            return (vec![last], vec![]);
                        }
                        // It has to look up others that have been stored since then.
                        ready.push(candidate(table, keys.clone()));
                    }
                    // Now it's known how many rows the left side really has. If they aren't few enough, the right one is stored after all. If it needs other tables itself, they are stored
                    // first.
                    (true, LinkKind::Best { .. }) if finds_best && self.has_far_more(right, table, finished) => {
                        let candidate = self.candidate(right, BTreeSet::new(), Some(table), &left, progress);
                        if progress.clone().add(&candidate.stage) {
                            return (vec![candidate], vec![]);
                        }
                    }
                    (true, _) => {}
                    (false, LinkKind::Best { .. }) if finds_best => ready.push(Candidate { times: FAR_MORE, ..candidate(table, keys.clone()) }),
                    (false, LinkKind::Semi | LinkKind::Anti | LinkKind::Mark) => ready.push(candidate(table, keys.clone())),
                    (false, LinkKind::Left | LinkKind::Full) if !has_others && self.can_come_last(link, table) => ready.push(candidate(table, keys.clone())),
                    (false, LinkKind::Left | LinkKind::Single) => ready.push(Candidate { then: Some(right), ..candidate(table, keys.clone()) }),
                    _ => {}
                }
            }
        }
        // Its rows have to be stored to do without all pairs. That's worth more than reading the smaller table first.
        let is_stored_first = |candidate: &Candidate| progress.left.len() == 2 && last != Some(candidate.stage.table) && !candidate.stage.keys.is_empty();
        if let Some(running) = self.running.as_ref().map(|running| running.table)
            && let Some(at) = ready.iter().position(|candidate| candidate.stage.table == running && is_stored_first(candidate))
        {
            return (vec![ready.swap_remove(at)], vec![]);
        }
        let is_last = |candidate: &Candidate| Some(candidate.stage.table) == last && !candidate.stage.keys.is_empty();
        let others = |candidates: Vec<Candidate>| candidates.into_iter().filter(|candidate| !is_last(candidate)).collect::<Vec<_>>();
        if ready.iter().chain(&with_less).all(is_last) { (ready, with_less) } else { (others(ready), others(with_less)) }
    }

    /// Whether a table probably has far more rows than another one that's stored, see [`FAR_MORE`].
    fn has_far_more(&self, table: usize, stored: usize, finished: &[Finished]) -> bool {
        let is_about = |finished: &&Finished| finished.stage.table == stored && finished.is_stored;
        let rows = finished.iter().rfind(is_about).map_or(self.tables[stored].facts.estimated_rows.0, |finished| finished.rows);
        rows.saturating_mul(FAR_MORE) <= self.tables[table].facts.estimated_rows.0
    }

    fn candidate(&self, table: usize, keys: BTreeSet<usize>, marks: Option<usize>, left: &[usize], progress: &Progress) -> Candidate {
        let again = progress.waiting.contains(&table);
        // Those that are read again wait for that, unless this is the last table.
        let is_end = keys.is_empty() && marks.is_none();
        let lookups = progress.lookups(table, &|other, link| {
            let is_ready = Some(other) != marks && (!left.contains(&other) || is_end);
            is_ready && (is_end || !progress.is_only_at_the_end(link, table, other))
        });
        Candidate { stage: Stage { table, again, lookups, filters: vec![], keys, marks }, covered: vec![], then: None, times: 1 }
    }

    /// The stored tables that could filter a candidate. With many tables, that takes long, so it's only for the next stage.
    fn find_filters(&self, Candidate { stage, covered, .. }: &mut Candidate, progress: &Progress) {
        let Stage { table, again, lookups, filters, .. } = stage;
        // Later ones have often been filtered by earlier ones.
        for stored in progress.all_stored().iter().rev().filter(|stored| !*again && !lookups.contains(&stored.table) && progress.can_filter(*table, stored)) {
            match lookups.iter().chain(&*filters).find(|table| progress.covers(**table, stored)) {
                Some(by) => covered.push((stored.table, *by)),
                None => filters.push(stored.table),
            }
        }
    }

    /// The filters that remove enough rows, or that make it faster to remove them.
    fn worth_it(&self, Candidate { stage, covered, .. }: &Candidate, finished: &[Finished], estimates: &dyn Estimates) -> Vec<usize> {
        let Stage { table, lookups, filters, .. } = stage;
        let find = |table: usize| super::find(table, finished);
        // Which share of the rows is left, if they have passed some others already.
        let share = |checked: &[usize], filter: usize| {
            let without = Left { table: *table, checked: checked.to_vec() };
            let with = Left { table: *table, checked: [checked, &[filter]].concat() };
            if estimates.price(std::slice::from_ref(&with)) == 0 {
                let rows = estimates.about(&[without, with]);
                return rows[1] / rows[0];
            }
            // If only some of its rows are left, that's probably also about how many of the keys are.
            find(filter).rows as f64 / self.tables[filter].facts.estimated_rows.0.max(1) as f64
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
    let rows: Vec<f64> = candidates.iter().map(|candidate| estimates.rows_per_key(candidate.stage.table, &candidate.stage.keys)).collect();
    let fewest = if are_all { rows.iter().copied().fold(f64::INFINITY, f64::min) } else { 0.0 };
    candidates.into_iter().zip(rows).filter(move |(_, rows)| *rows <= fewest.max(FEW_PER_KEY)).map(|(candidate, _)| candidate)
}

/// Roughly how many nanoseconds it takes to look up a row, including reading its columns.
fn lookup_cost(Finished { stage, lookup_time, .. }: &Finished) -> f64 {
    stage.keys.len() as f64 * READ + lookup_time
}
