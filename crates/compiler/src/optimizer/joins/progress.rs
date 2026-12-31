//! Which stages of a query with joins are possible, given those before them.

use super::{Finished, Joins, Link, LinkKind, Stage};
use std::collections::BTreeSet;

/// What's done after some stages, and what's left.
#[derive(Clone)]
pub struct Progress<'a> {
    joins: &'a Joins,
    /// The tables that haven't been read yet.
    pub left: BTreeSet<usize>,
    /// The latest stage of each table that is stored.
    stored: Vec<Stage>,
    /// Those of them that nothing has looked up yet, in the order in which they were stored.
    pub waiting: Vec<usize>,
    /// The waiting ones whose rows have marks, so they have to be read again.
    marked: BTreeSet<usize>,
    /// Those that can be read again, because they are on the left side of a link that wasn't done when they were stored. Others don't have
    /// all columns anymore.
    complete: BTreeSet<usize>,
    /// The links that are done.
    pub done: BTreeSet<usize>,
    /// The stored tables where each key has only one row, as far as they are finished. For all others, nobody knows.
    single: BTreeSet<usize>,
    /// Those of which some rows are on disk.
    pub(super) split: BTreeSet<usize>,
    /// What the table of the latest stage has got [from its only matches](Self::through).
    pub gained: BTreeSet<usize>,
    has_ended: bool,
}

impl<'a> Progress<'a> {
    pub fn new(joins: &'a Joins, finished: &[Finished]) -> Self {
        let left = (0..joins.tables.len()).collect();
        let mut progress = Progress { joins, left, stored: vec![], waiting: vec![], marked: BTreeSet::new(), complete: BTreeSet::new(), done: BTreeSet::new(), single: BTreeSet::new(), split: BTreeSet::new(), gained: BTreeSet::new(), has_ended: false };
        for Finished { stage, is_stored, is_split, most_matches, .. } in finished {
            let is_possible = progress.add(stage);
            debug_assert!(is_possible, "{stage:?}");
            progress.single.extend((*is_stored && *most_matches <= 1).then_some(stage.table));
            progress.split.extend((*is_stored && *is_split).then_some(stage.table));
        }
        progress
    }

    /// The tables that still have to be read, or looked up from somewhere.
    pub fn unfinished(&self) -> BTreeSet<usize> {
        self.left.iter().chain(&self.waiting).copied().collect()
    }

    /// The latest stage that has stored a table.
    pub fn stored(&self, table: usize) -> Option<&Stage> {
        self.stored.iter().find(|stage| stage.table == table)
    }

    pub fn all_stored(&self) -> &[Stage] {
        &self.stored
    }

    pub fn can_be_read_again(&self, table: usize) -> bool {
        self.waiting.contains(&table) && self.complete.contains(&table)
    }

    pub fn is_marked(&self, table: usize) -> bool {
        self.marked.contains(&table)
    }

    /// All tables that are looked up from one, or from those that it looks up.
    fn below(&self, stage: &Stage) -> BTreeSet<usize> {
        let below = stage.lookups.iter().filter_map(|table| self.stored(*table));
        stage.lookups.iter().copied().chain(below.flat_map(|stage| self.below(stage))).collect()
    }

    /// Whether everything on the right side of a link is joined to the table that has its keys.
    pub fn is_ready(&self, link: usize) -> bool {
        let Joins { tables, links, .. } = self.joins;
        let others = self.unfinished().into_iter().filter(|table| tables[*table].side == Some(link));
        let mut left = (0..links.len()).filter(|other| !self.done.contains(other));
        others.into_iter().all(|table| table == links[link].right) && !left.any(|other| self.joins.links_around(links[other].outer).any(|around| around == link))
    }

    /// The keys that a table has in common with those on the same side that aren't looked up from it.
    pub fn shared(&self, table: usize) -> BTreeSet<usize> {
        let Joins { tables, .. } = self.joins;
        let below = self.stored(table).map(|stage| self.below(stage)).unwrap_or_default();
        let others = (0..tables.len()).filter(|other| *other != table && tables[*other].side == tables[table].side && !below.contains(other));
        let of_others: BTreeSet<usize> = others.flat_map(|other| self.joins.keys_of(other)).collect();
        self.joins.without_constants(&self.joins.keys_of(table) & &of_others)
    }

    /// Whether keys that are left out can be compared at the end. That's not possible on the right side of a link, and on both sides of a full join.
    pub(super) fn is_compared_later(&self, table: usize) -> bool {
        self.joins.tables[table].side.is_none() && !self.joins.links.iter().any(|link| link.kind.keeps_right())
    }

    /// Whether a table has the keys of the link that it's on the right side of, so that it's the last one there.
    pub(super) fn is_root(&self, table: usize) -> bool {
        self.joins.tables[table].side.is_some_and(|link| self.joins.links[link].right == table)
    }

    /// Whether a match in any of the stored tables is certainly the only one.
    pub(super) fn has_single(&self) -> bool {
        !self.single.is_empty()
    }

    /// The keys that a row gets from its only match in a stored table: those that this one has, and what it got in the same way. So if the joins form a cycle, a key that connects two
    /// tables that are looked up already isn't lost. In `a.store = s.store AND b.store = t.store AND s.id = t.id AND a.week = b.week`, `b` can be stored by the week and the id after it
    /// has looked up `t`, and `a` has both as well after it has looked up `s`.
    fn through(&self, table: usize) -> BTreeSet<usize> {
        let Some(stage) = self.stored(table).filter(|_| self.single.contains(&table) && self.is_compared_later(table)) else { return BTreeSet::new() };
        let Joins { tables, keys, .. } = self.joins;
        // Who looks it up has the keys for that anyway. And those that only tables below it have are compared already.
        let below = self.below(stage);
        let is_elsewhere = |other: &usize| *other != table && tables[*other].side.is_none() && !below.contains(other);
        let is_left = |key: &usize| !stage.keys.contains(key) && self.joins.can_be_gained(*key) && keys[*key].of.keys().any(is_elsewhere);
        self.joins.keys_of(table).into_iter().chain(stage.lookups.iter().flat_map(|other| self.through(*other))).filter(is_left).collect()
    }

    /// What a table has got like that when it was stored before.
    fn gained_before(&self, table: usize) -> BTreeSet<usize> {
        self.stored(table).into_iter().flat_map(|stage| &stage.lookups).flat_map(|other| self.through(*other)).collect()
    }

    /// Whether a table has all of these keys, itself or together with some others.
    fn has_keys(&self, table: usize, gained: &BTreeSet<usize>, keys: &BTreeSet<usize>) -> bool {
        let own = self.joins.keys_of(table);
        keys.is_subset(&own) || self.is_compared_later(table) && keys.iter().all(|key| self.joins.can_be_gained(*key) && (own.contains(key) || gained.contains(key)))
    }

    /// What a table can get like that at most, from everything that waits to be looked up.
    pub fn possible(&self, table: usize) -> BTreeSet<usize> {
        let mut gained = self.gained_before(table);
        if self.is_compared_later(table) {
            let next = |gained: &BTreeSet<usize>| {
                let others = self.waiting.iter().filter(|other| **other != table && self.stored(**other).is_some_and(|stage| self.has_keys(table, gained, &stage.keys)));
                others.map(|other| self.through(*other)).find(|more| !more.is_subset(gained))
            };
            while let Some(mut more) = next(&gained) {
                gained.append(&mut more);
            }
        }
        gained
    }

    /// If a stage of this table can look up a stored one, this returns the link for that. Within a side, it's an inner join, which has
    /// none.
    pub fn lookup(&self, table: usize, other: usize) -> Option<Option<usize>> {
        let Joins { tables, links, .. } = self.joins;
        let keys = &self.stored(other).filter(|_| self.waiting.contains(&other) && !self.marked.contains(&other))?.keys;
        if tables[table].side == tables[other].side {
            let has_all = self.is_compared_later(other) || !self.is_root(other) && self.shared(other).is_subset(keys);
            return (self.has_keys(table, &self.gained, keys) && has_all && !self.is_needed_for_link(other, table)).then_some(None);
        }
        let link = self.joins.link_between(table, other)?;
        let Link { kind, ref left, right, ref keys, outer, .. } = links[link];
        let is_forward = right == other;
        let is_possible = if is_forward { left.contains(&table) } else { self.joins.can_come_last(link, other) && outer.is_none() && matches!(kind, LinkKind::Left | LinkKind::Full) };
        (is_possible && self.is_ready(link) && !self.done.contains(&link) && self.stored(other)?.keys == *keys).then_some(Some(link))
    }

    /// Whether a table is the only one left that can do some link. If its rows are looked up from another one, nothing can do that anymore.
    fn is_needed_for_link(&self, table: usize, from: usize) -> bool {
        let unfinished = self.unfinished();
        let is_left = |other: &usize| *other == from || *other != table && unfinished.contains(other);
        (0..self.joins.links.len()).filter(|link| !self.done.contains(link)).map(|link| &self.joins.links[link].left).any(|left| left.contains(&table) && !left.iter().any(is_left))
    }

    /// All stored tables that the next stage can look up, if it's about this table. `is_wanted` gets each of them with its link.
    pub fn lookups(&self, table: usize, is_wanted: &dyn Fn(usize, Option<usize>) -> bool) -> Vec<usize> {
        let mut progress = self.clone();
        progress.left.remove(&table);
        progress.waiting.retain(|other| *other != table);
        progress.gained = self.gained_before(table);
        let mut lookups = vec![];
        // Some of them are only possible after others.
        while let Some((other, link)) = progress.waiting.iter().find_map(|other| Some((*other, progress.lookup(table, *other).filter(|link| is_wanted(*other, *link))?))) {
            progress.looks_up(other, link);
            lookups.push(other);
        }
        lookups
    }

    /// Whether only the last stage can look up a stored table:
    ///
    /// - if rows without a match have to be added after that,
    /// - if its rows are on disk, and not all with the same key match. A row that is stored itself can't carry any of those, because it has to stay once if none of them does,
    /// - if its rows are on disk, a key may have several of them, and this one is from a subquery that's used as a value. A row that's stored comes once for each row that it carries, and then
    ///   it would look as if there were several values.
    pub fn is_only_at_the_end(&self, link: Option<usize>, table: usize, other: usize) -> bool {
        let Joins { tables, links, .. } = self.joins;
        let is_split = self.split.contains(&other);
        let has_rest = |link: usize| self.joins.has_rest_of_rows(link, table) || is_split && links[link].right == other && links[link].kind.adds_all() && links[link].has_rest();
        let is_value = || self.joins.links_around(tables[table].side).any(|link| links[link].kind == LinkKind::Single);
        link.is_some_and(has_rest) || is_split && !self.single.contains(&other) && is_value()
    }

    /// The current stage has looked up a stored table.
    fn looks_up(&mut self, other: usize, link: Option<usize>) {
        self.waiting.retain(|waiting| *waiting != other);
        self.done.extend(link);
        self.gained.append(&mut self.through(other));
    }

    /// Whether a stored table can filter another one.
    pub fn can_filter(&self, table: usize, filter: &Stage) -> bool {
        let is_constant = filter.keys.iter().all(|key| self.joins.keys[*key].is_constant);
        filter.table != table && !is_constant && filter.keys.is_subset(&self.joins.keys_of(table)) && filter.keys.iter().all(|key| self.joins.can_filter(filter.table, table, *key))
    }

    /// Whether a table has these keys, or can still get them.
    fn could_have(&self, table: usize, keys: &BTreeSet<usize>) -> bool {
        self.has_keys(table, &BTreeSet::new(), keys) || self.has_single() && self.has_keys(table, &self.possible(table), keys)
    }

    /// Whether something can still look up a table by these keys. Otherwise, rows without them could be missing.
    fn are_useful(&self, table: usize, keys: &BTreeSet<usize>) -> bool {
        let Joins { tables, links, .. } = self.joins;
        let is_same_side = |other: usize| other != table && tables[other].side == tables[table].side && self.could_have(other, keys);
        let is_of_link = |link: usize| !self.done.contains(&link) && links[link].keys == *keys && (links[link].right == table || links[link].left.contains(&table));
        (0..tables.len()).any(is_same_side) || (0..links.len()).any(is_of_link)
    }

    /// If others look for the best match in a table, equally good rows have to stay in the order of the table. That's only the case if it's stored once, for just that. Returns
    /// whether something would be missing then.
    fn has_to_be_complete(&self, table: usize, keys: &BTreeSet<usize>) -> bool {
        let Joins { tables, links, .. } = self.joins;
        let Some(link) = tables[table].side.map(|link| &links[link]).filter(|link| link.right == table && link.best.is_some()) else { return false };
        link.keys != *keys || self.has_links(table)
    }

    /// Whether a table is on the left side of a link that isn't done.
    pub(super) fn has_links(&self, table: usize) -> bool {
        let links = &self.joins.links;
        (0..links.len()).any(|link| links[link].left.contains(&table) && !self.done.contains(&link))
    }

    /// Whether something could still look up each of the tables that are stored. That doesn't have to be possible at the same time.
    pub fn can_go_on(&self) -> bool {
        let unfinished = self.unfinished();
        let mut waiting = self.waiting.iter().filter(|table| !self.can_be_read_again(**table));
        waiting.all(|table| unfinished.iter().any(|other| other != table && self.could_look_up(*other, *table)))
    }

    fn could_look_up(&self, table: usize, stored: usize) -> bool {
        let Joins { tables, links, .. } = self.joins;
        let keys = &self.stored(stored).expect("it waits").keys;
        let is_of_link = |link: usize| {
            let Link { left, right, keys: of_link, .. } = &links[link];
            of_link == keys && (*right == stored && left.contains(&table) || *right == table && left.contains(&stored))
        };
        let is_same_side = tables[table].side == tables[stored].side && self.could_have(table, keys);
        is_same_side || (0..links.len()).any(|link| !self.done.contains(&link) && is_of_link(link))
    }

    /// If a table can mark the rows of a stored one, the link for that.
    pub fn marks(&self, table: usize, other: usize) -> Option<usize> {
        let link = self.joins.link_between(table, other)?;
        let Link { kind, ref left, right, ref keys, finds_best, .. } = self.joins.links[link];
        let is_possible = right == table && left.contains(&other) && (!kind.adds_right() || finds_best) && !self.done.contains(&link) && self.is_ready(link);
        (is_possible && self.waiting.contains(&other) && self.stored(other)?.keys == *keys).then_some(link)
    }

    /// Adds a stage. Returns whether it's possible.
    pub fn add(&mut self, stage: &Stage) -> bool {
        let Stage { table, again, ref lookups, ref filters, ref keys, marks } = *stage;
        let is_there = if again { self.can_be_read_again(table) } else { self.left.remove(&table) };
        self.waiting.retain(|other| *other != table);
        if !is_there || self.has_ended {
            return false;
        }
        self.marked.remove(&table);
        self.gained = if again { self.gained_before(table) } else { BTreeSet::new() };
        // What it has looked up before belongs to it.
        let before = if again { self.stored(table).expect("it waits").lookups.clone() } else { vec![] };
        let mut has_to_end = false;
        // The right side of a link has to be complete before it can look up the left one.
        let is_left_side = |other: &&usize| self.joins.link_between(table, **other).is_some_and(|link| self.joins.links[link].right == table);
        let (of_left, others): (Vec<&usize>, Vec<&usize>) = lookups.iter().partition(is_left_side);
        for other in others.into_iter().chain(of_left) {
            let Some(link) = self.lookup(table, *other) else { return false };
            self.looks_up(*other, link);
            has_to_end |= self.is_only_at_the_end(link, table, *other);
        }
        let is_new = |at: usize| !filters[..at].contains(&filters[at]) && !lookups.contains(&filters[at]);
        let is_possible = |at: usize| is_new(at) && self.stored(filters[at]).is_some_and(|filter| self.can_filter(table, filter));
        if !(0..filters.len()).all(is_possible) || !self.has_keys(table, &self.gained, keys) {
            return false;
        }
        if let Some(other) = marks {
            // It has to be the last thing that happens to this table.
            let Some(link) = self.marks(table, other).filter(|_| keys.is_empty()) else { return false };
            // Once the best matches are stored, nobody reads this table again to look up something for them.
            if self.joins.links[link].finds_best && self.has_links(table) {
                return false;
            }
            self.done.insert(link);
            self.marked.insert(other);
            if self.joins.links[link].finds_best {
                // It's as if the other one had looked up its matches here.
                self.stored.iter_mut().find(|stage| stage.table == other).expect("it waits").lookups.push(table);
                self.stored.push(stage.clone());
            }
            return !has_to_end;
        }
        if keys.is_empty() {
            self.has_ended = true;
            return self.is_done();
        }
        if !self.are_useful(table, keys) || self.has_to_be_complete(table, keys) {
            return false;
        }
        self.single.remove(&table);
        self.stored.retain(|stage| stage.table != table);
        self.stored.push(Stage { lookups: [before, lookups.clone()].concat(), ..stage.clone() });
        self.waiting.push(table);
        self.complete.remove(&table);
        self.complete.extend((0..self.joins.links.len()).any(|link| !self.done.contains(&link) && self.joins.links[link].left.contains(&table)).then_some(table));
        !has_to_end
    }

    pub fn is_done(&self) -> bool {
        self.has_ended && self.left.is_empty() && self.waiting.is_empty() && self.done.len() == self.joins.links.len()
    }
}

/// How many of the first stages could run at the same time: those that store a table, and need nothing of each other.
pub fn independent(stages: &[Stage]) -> usize {
    let needs = |stage: &Stage, other: &Stage| stage.lookups.contains(&other.table) || stage.filters.contains(&other.table);
    let is_alone = |(number, stage): &(usize, &Stage)| !stage.again && !stage.keys.is_empty() && !stages[..*number].iter().any(|before| needs(stage, before));
    stages.iter().enumerate().take_while(is_alone).count()
}

impl Joins {
    /// The link that has one of two tables on its right side, and could be looked up from the other one, or the other way round.
    pub fn link_between(&self, a: usize, b: usize) -> Option<usize> {
        self.links.iter().position(|link| link.right == a && link.left.contains(&b) || link.right == b && link.left.contains(&a))
    }

    /// Whether the right side of a link can be the last table, with this stored one from the left side.
    pub(crate) fn can_come_last(&self, link: usize, stored: usize) -> bool {
        let Link { left, right, rest, .. } = &self.links[link];
        let tables = rest.iter().flat_map(|condition| condition.column_numbers()).map(|column| self.owner(column));
        left.contains(&stored) && tables.into_iter().all(|table| table == stored || table == *right)
    }

    /// Whether some rows still have to be added once a stage of this table has looked up a link: those of a stored table that had no
    /// match.
    pub(crate) fn has_rest_of_rows(&self, link: usize, table: usize) -> bool {
        let Link { kind, right, .. } = self.links[link];
        kind.keeps_right() || kind == LinkKind::Left && right == table
    }
}
