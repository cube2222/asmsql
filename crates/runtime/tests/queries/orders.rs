//! Other orders to read the tables of a join in than the usual one. The benchmark for orders uses them as well.

use runtime::{Estimates, Finished, JoinRule, Joins, Link, Progress, Stage};
use std::{
    collections::BTreeSet,
    hash::{DefaultHasher, Hash, Hasher},
    sync::Arc,
};

/// The usual order, but one of the tables has to be the last one.
pub fn with_last(last: usize) -> JoinRule {
    Arc::new(move |joins, finished, estimates| joins.smallest_first(finished, Some(last % joins.tables.len()), estimates))
}

/// Any stages that are possible, and other ones each time that it's asked.
pub fn random_rule(seed: u64) -> JoinRule {
    Arc::new(move |joins, finished, estimates| random_stages(joins, finished, &mut Choices(hash(&(seed, finished.len()))), estimates))
}

fn hash(value: &impl Hash) -> u64 {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

struct Choices(u64);

impl Choices {
    fn below(&mut self, n: usize) -> usize {
        self.0 = hash(&self.0);
        (self.0 % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

/// Goes from one possible stage to the next until all tables are joined. If that's not possible from somewhere, it starts again. With
/// many tables, it may not find any way, and then takes the usual one.
fn random_stages(joins: &Joins, finished: &[Finished], random: &mut Choices, estimates: &dyn Estimates) -> Vec<Stage> {
    let start = Progress::new(joins, finished);
    for _ in 0..50 {
        let (mut progress, mut stages) = (start.clone(), vec![]);
        while !progress.is_done() && stages.len() < 3 * joins.tables.len() {
            let tries = (0..100).map(|_| random_stage(joins, &progress, random));
            let possible = tries.filter_map(|stage| {
                let mut after = progress.clone();
                (after.add(&stage) && (after.is_done() || can_go_on(joins, &after))).then_some((stage, after))
            });
            let Some((stage, after)) = possible.into_iter().next() else { break };
            stages.push(stage);
            progress = after;
        }
        if progress.is_done() {
            // To find out in which order a query fails.
            if std::env::var_os("JOIN_STAGES").is_some() {
                println!("after {} stages: {stages:?}", finished.len());
            }
            return stages;
        }
    }
    joins.smallest_first(finished, None, estimates)
}

/// Whether something could still look up each of the tables that are stored. That doesn't have to be possible at the same time.
fn can_go_on(joins: &Joins, progress: &Progress) -> bool {
    let left = progress.unfinished();
    let is_possible = |table: usize, other: usize| {
        let keys = &progress.stored(table).unwrap().keys;
        let has_link = |link: &Link| {
            let pairs = [(link.right, &link.left, table, other), (link.right, &link.left, other, table)];
            link.keys == *keys && pairs.iter().any(|(right, left, a, b)| right == a && left.contains(b))
        };
        let is_same = joins.tables[table].side == joins.tables[other].side && keys.is_subset(&joins.keys_of(other));
        table != other && (is_same || (0..joins.links.len()).any(|link| !progress.done.contains(&link) && has_link(&joins.links[link])))
    };
    let mut waiting = progress.waiting.iter().filter(|table| !progress.can_be_read_again(**table));
    waiting.all(|table| left.iter().any(|other| is_possible(*table, *other)))
}

/// Any stage, which may not be possible.
fn random_stage(joins: &Joins, progress: &Progress, random: &mut Choices) -> Stage {
    let waiting = &progress.waiting;
    let stored: Vec<usize> = waiting.iter().copied().filter(|table| progress.can_be_read_again(*table)).collect();
    let left: Vec<usize> = progress.left.iter().copied().collect();
    let again = !stored.is_empty() && (left.is_empty() || random.below(3) == 0);
    let table = random.pick(match (again, left.is_empty()) {
        (true, _) => &stored,
        (_, false) => &left,
        _ => waiting,
    });
    let mark = (!waiting.is_empty() && random.below(3) == 0).then(|| random.pick(waiting));
    let marks = mark.filter(|other| *other != table);
    let is_last = marks.is_none() && left.iter().all(|other| *other == table) && random.below(2) == 0;
    // Either what it has in common with another table on the same side, or the keys of a link.
    let shared = |other: usize| joins.without_constants(&joins.keys_of(table) & &joins.keys_of(other));
    let is_constant = |keys: &BTreeSet<usize>| keys.iter().all(|key| joins.keys[*key].is_constant);
    let same_side: Vec<usize> = (0..joins.tables.len()).filter(|other| *other != table && joins.tables[*other].side == joins.tables[table].side).collect();
    // Going through all pairs of rows is only an option if nothing with another key is left. Otherwise, there can be billions of them.
    let has_key = same_side.iter().any(|other| progress.left.contains(other) && !is_constant(&shared(*other)));
    let mut ways: Vec<BTreeSet<usize>> = same_side.into_iter().map(shared).filter(|keys| !has_key || !is_constant(keys)).map(|all| {
        let all: Vec<usize> = all.into_iter().collect();
        // Leaves out some of the keys now and then, which have to be compared at the end.
        let first = if all.is_empty() { 0 } else { random.pick(&all) };
        all.iter().copied().filter(|key| *key == first || random.below(4) > 0).collect()
    }).collect();
    ways.extend(joins.links.iter().filter(|link| link.right == table || link.left.contains(&table)).map(|link| link.keys.clone()));
    let keys = if is_last || marks.is_some() || ways.is_empty() { BTreeSet::new() } else { ways.swap_remove(random.below(ways.len())) };
    // The last one needs all of them.
    let skipped: Vec<usize> = waiting.iter().copied().filter(|_| !is_last && marks.is_none() && random.below(3) == 0).collect();
    let lookups = progress.lookups(table, &|other, _| !skipped.contains(&other) && Some(other) != marks);
    let can_filter = |stage: &&Stage| !lookups.contains(&stage.table) && progress.can_filter(table, stage);
    let filters = progress.all_stored().iter().filter(can_filter).map(|stage| stage.table).filter(|_| random.below(2) == 0).collect();
    Stage { table, again, lookups, filters, keys, marks }
}
