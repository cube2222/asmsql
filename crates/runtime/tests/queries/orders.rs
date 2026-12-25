//! Other orders to read the tables of a join in than the usual one. The benchmark for orders uses them as well.

use runtime::{Finished, JoinRule, Joins, Stage};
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
    Arc::new(move |joins, finished, _| random_stages(joins, finished, &mut Choices(hash(&(seed, finished.len())))))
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

fn random_stages(joins: &Joins, finished: &[Finished], random: &mut Choices) -> Vec<Stage> {
    let mut left: Vec<usize> = (0..joins.tables.len()).filter(|table| finished.iter().all(|finished| finished.stage.table != *table)).collect();
    let is_looked_up = |table: usize| finished.iter().any(|finished| finished.stage.lookups.contains(&table));
    let waiting = finished.iter().map(|finished| &finished.stage).filter(|stage| !is_looked_up(stage.table));
    let mut waiting: Vec<(usize, BTreeSet<usize>)> = waiting.map(|stage| (stage.table, stage.keys.clone())).collect();
    let mut stages: Vec<Stage> = vec![];
    let shared = |a: usize, b: usize| &joins.keys_of(a) & &joins.keys_of(b);
    // Any of the tables that can be used for that.
    let filters = |table: usize, lookups: &[usize], stages: &[Stage], random: &mut Choices| {
        let before = finished.iter().map(|finished| &finished.stage).chain(stages);
        let can_filter = |stage: &&Stage| !lookups.contains(&stage.table) && stage.keys.is_subset(&joins.keys_of(table));
        before.filter(can_filter).map(|stage| stage.table).filter(|_| random.below(2) == 0).collect::<Vec<usize>>()
    };
    let are_connected = |tables: &[usize]| {
        let mut reached = vec![tables[0]];
        while let Some(next) = tables.iter().find(|table| !reached.contains(table) && reached.iter().any(|other| !shared(**table, *other).is_empty())) {
            reached.push(*next);
        }
        reached.len() == tables.len()
    };
    while left.len() > 1 {
        let table = random.pick(&left);
        let others: Vec<usize> = left.iter().copied().filter(|other| *other != table).collect();
        if !are_connected(&others) {
            continue;
        }
        let parents: Vec<usize> = others.iter().copied().filter(|other| !shared(table, *other).is_empty()).collect();
        let all: Vec<usize> = shared(table, random.pick(&parents)).into_iter().collect();
        // Leaves out some of the keys now and then, which have to be compared at the end.
        let first = random.pick(&all);
        let keys: BTreeSet<usize> = all.iter().copied().filter(|key| *key == first || random.below(4) > 0).collect();
        let lookups = waiting.extract_if(.., |(_, keys)| {
            let has_others = others.iter().any(|other| keys.is_subset(&joins.keys_of(*other)));
            keys.is_subset(&joins.keys_of(table)) && (!has_others || random.below(2) == 0)
        });
        let lookups: Vec<usize> = lookups.map(|(table, _)| table).collect();
        let filters = filters(table, &lookups, &stages, random);
        stages.push(Stage { table, lookups, filters, keys: keys.clone() });
        waiting.push((table, keys));
        left = others;
    }
    let lookups: Vec<usize> = waiting.into_iter().map(|(table, _)| table).collect();
    let filters = filters(left[0], &lookups, &stages, random);
    stages.push(Stage { table: left[0], lookups, filters, keys: BTreeSet::new() });
    stages
}
