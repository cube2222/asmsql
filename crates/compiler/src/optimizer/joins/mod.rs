//! Queries over several tables. One of them comes last, and all others are stored before that, so that later ones can look up
//! rows in them.
//!
//! ```text
//!       split                rule                     build
//! plan ───────→ `Joins` ─────────────→ `Stage`s ───────────────→ pipelines of the next stage
//!                          ↑                                              │
//!                          └────── what's known once it's finished ───────┘
//! ```
//!
//! - `tree.rs` makes the tree of joins simpler, and `split.rs` finds out which conditions are about a single table, and what has to be
//!   the same in several of them. `equal.rs` says what can be a key, and `implied.rs` finds what else follows from these for single
//!   tables. If a part of the tree has to run on its own first, `separate.rs` makes a plan for it.
//! - `running.rs` finds queries that don't need all pairs of rows in a range, and `by_row.rs` those that can be grouped by the rows of a table
//!   instead of by its columns.
//! - `rule.rs` decides which table is read when, and which ones look up rows in it. For that, it can ask for [`Estimates`]. Anything
//!   else can decide that as well, because every list of stages that [`Joins::is_valid`] accepts gives the same rows. What's possible is
//!   in `progress.rs`. `next.rs` decides everything else about the next step, such as which tables are read at the same time.
//! - `build/joins.rs` makes the pipelines, `build/links.rs` what's special about joins that aren't inner ones, and `build/across.rs` the
//!   conditions about several tables. After the last stage, it's an ordinary query over a single table that has the columns of all others
//!   as well. So nothing that comes later knows about joins.
//!
//! # Kinds of joins
//!
//! Tables that are only connected by inner joins can be read in any order. All other joins are a [`Link`] between two such groups of
//! tables, a left and a right side. The right side is a table with whatever is joined to it. There are two ways to run a link:
//!
//! - The right side is stored, and a table of the left one looks up its rows. Depending on the kind of the link, it only keeps rows with
//!   a match (`SEMI JOIN`), only those without one (`ANTI JOIN`), or all of them.
//! - The left side is stored, and the right one looks up its rows, and marks those that it finds. After that, the stored rows are read
//!   again, now with these marks. For outer joins, this has to be the end of the query: the right side is the last table, and all rows
//!   of the left one without a mark come after it. If only the best match of each row counts, it finds that instead (`best.rs`).

mod best;
mod between;
mod by_row;
mod equal;
mod implied;
mod marks;
mod open;
mod next;
mod progress;
mod rule;
mod running;
mod search;
mod separate;
mod split;
mod tree;

pub use by_row::{ByRow, GroupedRows};
pub use next::{AtOnce, ByRows, Choosing, JoinStep};
pub use progress::{Progress, independent};
pub use rule::{Estimates, Left};
pub use running::Running;
pub(crate) use equal::without_failing;
pub(super) use equal::{equal_sides, same_or_null_sides};
pub(super) use implied::{for_some_tables, without_common};
pub(super) use split::is_possible;
pub(super) use tree::simplified;
pub(crate) use split::plan_over;
pub(super) use tree::flat;

use crate::{AddedFilter, Hashing, Bounds, Expr, Facts, Pipelines, Plan, SortKey, StoredEnd, StoredOrder, TextRange};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// How the tables of a query are connected. That's a part of [`Joins`], which is known before the query can run.
#[derive(Debug)]
pub struct Connections {
    pub tables: Vec<JoinTable>,
    pub keys: Vec<JoinKey>,
    pub links: Vec<Link>,
}

/// What a query needs of several tables. The columns of all inputs together are numbered as in [`Plan::Join`].
#[derive(Debug)]
pub struct Joins {
    pub tables: Vec<JoinTable>,
    pub keys: Vec<JoinKey>,
    /// All joins that aren't inner ones.
    pub links: Vec<Link>,
    /// What each column is about.
    pub(crate) columns: Vec<ColumnOf>,
    /// Conditions about several tables that aren't keys. They are for the columns of all inputs, and only about tables whose rows all have
    /// to match.
    pub(crate) others: Vec<Expr>,
    /// The same for conditions that are also about tables of which a row may have nothing, because of an outer join, such as `b.x IS NULL OR b.x < a.y` after `a LEFT JOIN b`. None of them can
    /// fail. They are checked as soon as it's known what a row has in each of these tables.
    pub(crate) outer: Vec<Expr>,
    /// The same, but these are only checked after the last stage: if they can fail, because a row without a match never causes an error, or
    /// if they are about whether there was a match.
    pub(crate) late: Vec<Expr>,
    /// What comes after the joins. It starts with a table that has the columns of all.
    pub(crate) rest: Plan,
    /// The pipelines for that if there are no rows at all.
    pub without_rows: Pipelines,
    /// The columns of all inputs that they need, including the late conditions.
    pub(crate) needed: BTreeSet<usize>,
    /// Whether it makes a difference how often a row comes.
    pub(crate) counts_rows: bool,
    /// If the query can do without going through all pairs.
    pub running: Option<Running>,
    /// Whether conditions of single tables that can fail run before the joins. That's only right if none of them fails, because a row without a
    /// match must not cause an error. If one does, everything has to run again without this.
    pub filters_early: bool,
    /// Whether to [stop](crate::Outcome::ManyPairs) if there will be far too many pairs.
    pub counts_pairs: bool,
    /// See [`Part::filter`](crate::Part::filter).
    pub filter: Option<AddedFilter>,
    pub(crate) hashing: Hashing,
}

#[derive(Debug)]
pub struct JoinTable {
    pub facts: Facts,
    /// The number that its first column has among those of all inputs.
    pub first: usize,
    /// The conditions that are only about this table. None of them can fail, unless it's one side of a full join.
    pub filter: Vec<Expr>,
    /// The same for conditions that can fail. Only with [`Joins::filters_early`].
    pub then: Vec<Expr>,
    /// The number of the link whose right side it's on. `None` for the tables that the query is about in the first place. All tables on
    /// the same side are only connected by inner joins.
    pub side: Option<usize>,
    /// Whether something after the joins goes by the order of its rows. Only the last table is read in order, so it has to be that one.
    pub keeps_order: bool,
}

impl JoinTable {
    /// Whether some of its rows may not be needed, going only by itself.
    pub fn is_filtered(&self) -> bool {
        !self.filter.is_empty() || !self.then.is_empty()
    }
}

/// A join that isn't an inner one.
#[derive(Debug)]
pub struct Link {
    pub kind: LinkKind,
    /// The side that its left side is on.
    pub outer: Option<usize>,
    /// The tables on the left that have all of its keys.
    pub left: Vec<usize>,
    /// The table on the right with the keys. All others there are looked up from it.
    pub right: usize,
    pub keys: BTreeSet<usize>,
    /// The rest of its condition, for the columns of all inputs. It's about the table on the right, and one on the left if that's only a
    /// single one. If the right side is added to the rows, it can also be about any other table on the left.
    pub(crate) rest: Vec<Expr>,
    /// If a row only gets the best one of its matches, which one that is.
    pub best: Option<BestOfTable>,
    /// Whether that also works the other way around: with the left side stored, the right one can be read to find the best match for each of its rows. See
    /// [`Joins::with_best`].
    pub finds_best: bool,
}

impl Link {
    /// Whether rows with the same keys may still not match.
    pub fn has_rest(&self) -> bool {
        !self.rest.is_empty()
    }
}

/// Which row of a table is the best match. See [`BestMatch`](crate::BestMatch).
#[derive(Clone, Debug)]
pub struct BestOfTable {
    /// For the columns of just this table.
    pub by: Expr,
    pub is_largest: bool,
    pub then: Vec<SortKey>,
}

/// See [`JoinKind`](crate::JoinKind).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LinkKind {
    Left,
    Full,
    Single,
    Semi,
    Anti,
    Mark,
    Best { keeps_left: bool, keeps_right: bool },
}

impl LinkKind {
    /// Whether the rows of the right side become a part of the result.
    pub fn adds_right(self) -> bool {
        matches!(self, LinkKind::Left | LinkKind::Full | LinkKind::Single | LinkKind::Best { .. })
    }

    /// Whether all matches of a row are combined with it, or just one if there's an error otherwise. The rest of the condition can then wait until that happens.
    pub fn adds_all(self) -> bool {
        matches!(self, LinkKind::Left | LinkKind::Full | LinkKind::Single)
    }

    /// Whether rows of the right side stay without one of the left side.
    pub fn keeps_right(self) -> bool {
        matches!(self, LinkKind::Full | LinkKind::Best { keeps_right: true, .. })
    }

    /// Whether a row only gets the best one of its matches.
    pub fn is_best(self) -> bool {
        matches!(self, LinkKind::Best { .. })
    }

    /// Whether only rows of the left side are needed that have a match.
    pub fn needs_match(self) -> bool {
        matches!(self, LinkKind::Semi | LinkKind::Best { keeps_left: false, .. })
    }
}

/// What a column of an input is about.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ColumnOf {
    Table(usize),
    /// Whether there's a row of this table.
    Present(usize),
    /// Whether a link has found a match.
    Mark(usize),
    /// The number of the row of this table, or of another one with the same values. See [`Running`] and [`ByRow`].
    Row(usize),
    /// Whether it's more than just a row of that table. See [`Running`].
    Pair,
    /// Whether a row starts to count for others, or doesn't anymore. See [`Running::is_between`].
    Sign,
    /// It isn't used.
    Nothing,
}

/// Something that has to be the same in several tables, such as `a.x` and `b.y` if there's the condition `a.x = b.y`.
#[derive(Debug)]
pub struct JoinKey {
    /// What it is in each of these tables, by the number of the table. It can be compared as it is: as a number with 64 bits, or
    /// as text. If that fails for a row that the query gets to, so does the query. Which rows these are depends on the order of the joins.
    pub of: BTreeMap<usize, Expr>,
    /// Whether it's the same for all rows of all tables. That connects tables if there's no condition with an equality between them, and
    /// then all pairs of their rows have to be looked at.
    pub is_constant: bool,
}

/// A part of a query with joins: reads a table, and keeps the rows that pass its filter and have a match in some others.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stage {
    pub table: usize,
    /// Whether an earlier stage has stored it, and it's read from there again. Then nothing has looked it up yet.
    pub again: bool,
    /// The tables that it looks up rows in. They have been stored by earlier stages, and no other stage does the same.
    pub lookups: Vec<usize>,
    /// Other tables that are stored already, and by a key that this one has as well. This one is only needed as far as it has a match
    /// there too. So they can filter this table, which is only for speed.
    pub filters: Vec<usize>,
    /// The keys by which a later stage finds the rows of this one. If there are none, its rows aren't stored: it marks rows of another
    /// table, or is the last stage. The table can also have some of them [from its only match](Progress::through) in another one.
    pub keys: BTreeSet<usize>,
    /// The stored table whose rows it marks if they have a match here. That's the left side of a link, and this is the right one. If only the best match counts,
    /// it finds that for each of these rows, and stores it. After that, the stored table has to be read again.
    pub marks: Option<usize>,
}

/// What's known about a stage once it's done.
#[derive(Clone, Debug)]
pub struct Finished {
    pub stage: Stage,
    /// Whether its rows are stored. If it has only marked those of another table, they aren't.
    pub is_stored: bool,
    /// Whether some of its rows are on disk, so that whoever looks them up may have to wait.
    pub is_split: bool,
    /// How many rows are stored.
    pub rows: usize,
    /// If it has marked the rows of another table, how many of these are left.
    pub marked: usize,
    /// The most rows that have the same key.
    pub most_matches: usize,
    /// What the rows with the same key are sorted by, if they are. If that's for finding the best matches, also the smallest and largest of these numbers.
    pub order: Option<StoredOrder>,
    pub order_range: Option<(i64, i64)>,
    /// If these rows also have a second number for inequalities.
    pub end: Option<StoredEnd>,
    /// Roughly how many nanoseconds it takes to look up a key.
    pub lookup_time: f64,
    /// What's known about the values of its keys. See [`Stage::keys`].
    pub key_values: BTreeMap<usize, KeyValues>,
    /// About the columns that it still has, by their number in the table.
    pub columns: BTreeMap<usize, Bounds>,
    /// The tables that it has looked up, as far as their rows are needed later, and the links that it knows about whether there was a
    /// match.
    pub matches: Vec<usize>,
    pub marks: Vec<usize>,
}

/// The values of a key in a table that is stored.
#[derive(Clone, Debug)]
pub enum KeyValues {
    /// The smallest and largest number, and all of them in order if there are only a few.
    Numbers { min: i64, max: i64, all: Option<Arc<[i64]>> },
    /// If there are only a few, and all of them in order, unless they are long.
    Texts { range: TextRange, all: Option<Arc<[Arc<[u8]>]>> },
}

/// Decides about all stages that are left, given those that are finished. It's asked again after each of them, and only the next
/// stage is certain to happen.
pub type JoinRule = Arc<dyn Fn(&Joins, &[Finished], &dyn Estimates) -> Vec<Stage> + Send + Sync>;

impl Joins {
    pub fn counting(self, counts_pairs: bool) -> Self {
        Joins { counts_pairs, ..self }
    }

    pub fn with_filter(self, filter: Option<AddedFilter>) -> Self {
        Joins { filter, ..self }
    }

    /// The numbers of the keys that a table has.
    pub fn keys_of(&self, table: usize) -> BTreeSet<usize> {
        (0..self.keys.len()).filter(|key| self.keys[*key].of.contains_key(&table)).collect()
    }

    /// Whether a row can also have a key from its only match in another table.
    fn can_be_gained(&self, key: usize) -> bool {
        // Text is only put together in a query's last stage if it's from another table.
        !self.keys[key].is_constant && !self.keys[key].of.values().any(Expr::has_made)
    }

    /// The columns of a table with text that its filter doesn't need, but something after it does.
    pub fn texts_after_filter(&self, table: usize) -> BTreeSet<usize> {
        let JoinTable { facts, first, filter, then, .. } = &self.tables[table];
        let needed = self.needed.iter().copied().chain(self.others.iter().chain(&self.outer).flat_map(|condition| condition.column_numbers()));
        let of_table = needed.filter(|column| self.columns[*column] == ColumnOf::Table(table)).map(|column| column - first);
        let is_filtered = |column: usize| filter.iter().chain(then).any(|condition| condition.column_numbers().contains(&column));
        of_table.filter(|column| facts.columns[*column].ty.is_text() && !is_filtered(*column)).collect()
    }

    /// The keys that a table has together with at least one of these.
    fn shared(&self, table: usize, others: impl IntoIterator<Item = usize>) -> BTreeSet<usize> {
        let of_others: BTreeSet<usize> = others.into_iter().filter(|other| *other != table).flat_map(|other| self.keys_of(other)).collect();
        self.without_constants(&self.keys_of(table) & &of_others)
    }

    /// Constants only matter if there's no other key.
    pub fn without_constants(&self, keys: BTreeSet<usize>) -> BTreeSet<usize> {
        let (constant, others): (BTreeSet<usize>, BTreeSet<usize>) = keys.into_iter().partition(|key| self.keys[*key].is_constant);
        if others.is_empty() { constant } else { others }
    }

    /// What decides about the possible stages, for messages about them.
    pub(crate) fn shape(&self) -> String {
        let sides: Vec<Option<usize>> = self.tables.iter().map(|table| table.side).collect();
        let keys: Vec<Vec<usize>> = self.keys.iter().map(|key| key.of.keys().copied().collect()).collect();
        let links: Vec<_> = self.links.iter().map(|link| (link.kind, link.outer, &link.left, link.right, &link.keys)).collect();
        format!("sides {sides:?}, tables of keys {keys:?}, links {links:?}")
    }

    /// Whether a query has no rows if there are none of this table.
    pub fn is_essential(&self, table: usize) -> bool {
        let keeps_right = self.links.iter().any(|link| link.kind.keeps_right());
        !keeps_right && self.links_around(self.tables[table].side).all(|link| self.links[link].kind.needs_match())
    }

    /// Whether rows of a table that are looked up in another one need a match there, or mustn't have one. `None` if this doesn't say
    /// anything about how many are left.
    pub fn needs_match(&self, table: usize, other: usize) -> Option<bool> {
        if self.tables[table].side == self.tables[other].side {
            return Some(true);
        }
        let Some(link) = self.link_between(table, other) else { return Some(true) };
        match self.links[link].kind {
            kind if self.links[link].right == table => (!kind.keeps_right()).then_some(true),
            kind if kind.needs_match() => Some(true),
            LinkKind::Anti if self.links[link].rest.is_empty() => Some(false),
            _ => None,
        }
    }

    /// Whether something after the joins asks if there's a row of a table.
    pub fn needs_presence(&self, table: usize) -> bool {
        self.needed.iter().any(|column| self.columns[*column] == ColumnOf::Present(table))
    }

    /// Whether these stages can follow after the finished ones, and are all that's left to do.
    pub fn is_valid(&self, finished: &[Finished], stages: &[Stage]) -> bool {
        let mut progress = Progress::new(self, finished);
        stages.iter().all(|stage| progress.add(stage)) && progress.is_done()
    }

    /// Whether everything can still be finished if some rows of these stages are on disk. They are stored at the same time.
    pub fn can_be_split(&self, finished: &[Finished], stages: &[Stage]) -> bool {
        let mut progress = Progress::new(self, finished);
        let is_possible = stages.iter().all(|stage| progress.add(stage));
        progress.split.extend(stages.iter().map(|stage| stage.table));
        is_possible && self.any_stages(&progress).is_some()
    }
}

/// What's known about a table since it was stored the last time.
pub fn find(table: usize, finished: &[Finished]) -> &Finished {
    finished.iter().rfind(|finished| finished.stage.table == table && finished.is_stored).expect("it was stored before")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, ColumnSource, Comparison, Error, JoinedValue, Schema, Type, optimizer::tests::optimized};

    /// Tables with these names and numbers of rows. They have the whole numbers `x`, `y` and `z`, and `x` can be null.
    fn joins(from: &str, rows: &[(&str, usize)]) -> Joins {
        joins_with(from, rows, true)
    }

    fn joins_with(from: &str, rows: &[(&str, usize)], filters_early: bool) -> Joins {
        let schema = |name: &str| {
            let columns = [true, false, false].map(|nullable| Column::new(Type::Int32, Bounds { min: 0, max: 1000, nullable }));
            let rows = rows.iter().find(|(other, _)| *other == name).unwrap().1;
            Ok::<_, Error>(Schema::new(["x", "y", "z"], Facts::exact(rows, columns.to_vec())))
        };
        let query = crate::parse(&format!("SELECT count(*) FROM {from}"), schema).unwrap();
        Joins::new(&query.plan, Hashing::default(), filters_early).unwrap().unwrap()
    }

    /// Nothing but the sizes of the tables, so that nothing has to be read.
    struct Sizes<'a>(&'a Joins);

    impl Estimates for Sizes<'_> {
        fn most(&self, left: &Left) -> usize {
            self.0.tables[left.table].facts.estimated_rows.0
        }

        fn about(&self, _: &[Left]) -> Vec<f64> {
            unreachable!("it's too expensive")
        }

        fn price(&self, _: &[Left]) -> usize {
            usize::MAX
        }

        fn reading_texts(&self, _: &Left, _: f64) -> f64 {
            0.0
        }

        fn rows_per_key(&self, _: usize, _: &BTreeSet<usize>) -> f64 {
            1.0
        }

        fn is_remote(&self, _: usize) -> bool {
            false
        }

        fn is_for_one_thread(&self, _: &Left) -> bool {
            false
        }
    }

    /// The same sizes, but asking for them costs nothing, and all keys are different. So the rule also looks at ways that leave out a key.
    struct Samples<'a>(&'a Joins);

    impl Estimates for Samples<'_> {
        fn most(&self, _: &Left) -> usize {
            usize::MAX
        }

        fn about(&self, left: &[Left]) -> Vec<f64> {
            left.iter().map(|left| self.0.tables[left.table].facts.estimated_rows.0 as f64).collect()
        }

        fn price(&self, _: &[Left]) -> usize {
            0
        }

        fn reading_texts(&self, _: &Left, _: f64) -> f64 {
            0.0
        }

        fn rows_per_key(&self, _: usize, _: &BTreeSet<usize>) -> f64 {
            1.0
        }

        fn is_remote(&self, _: usize) -> bool {
            false
        }

        fn is_for_one_thread(&self, _: &Left) -> bool {
            false
        }
    }

    fn stages(joins: &Joins, last: Option<usize>) -> Vec<(usize, Vec<usize>, Vec<usize>)> {
        let stages = joins.smallest_first(&[], last, &Sizes(joins));
        assert!(joins.is_valid(&[], &stages), "{stages:?}");
        stages.into_iter().map(|stage| (stage.table, stage.lookups, stage.keys.into_iter().collect())).collect()
    }

    /// Adds what's known once the next stage is finished. All of its keys and columns have numbers from 3 to 50.
    fn finish(joins: &Joins, stage: &Stage, most_matches: usize, finished: &mut Vec<Finished>) {
        let columns = joins.stored_stage(stage, finished).columns.into_iter().map(|(number, _)| (number, Bounds::new(3, 50))).collect();
        let key_values = stage.keys.iter().map(|key| (*key, KeyValues::Numbers { min: 3, max: 50, all: None })).collect();
        let matches = stage.lookups.clone();
        finished.push(Finished { stage: stage.clone(), is_stored: true, is_split: false, rows: 10, marked: 0, most_matches, order: None, order_range: None, end: None, lookup_time: 1.0, key_values, columns, matches, marks: vec![] });
    }

    #[test]
    fn conditions_are_split() {
        let conditions = "a.x = b.x AND b.x = c.x AND b.y = c.y AND a.y = 5 AND a.y < c.z AND a.z + 9223372036854775000 > a.x AND c.x = c.z AND c.y = b.z AND 1 = 1";
        let joins = joins(&format!("a, b, c WHERE {conditions}"), &[("a", 10), ("b", 10), ("c", 10)]);
        let keys: Vec<Vec<(usize, usize)>> = joins.keys.iter().map(|key| key.of.iter().map(|(table, expr)| (*table, expr.column_number())).collect()).collect();
        // `b` has two columns in the second one, so that these also have to be the same.
        assert_eq!(keys, [vec![(0, 0), (1, 0), (2, 0)], vec![(1, 1), (2, 1)]]);
        assert_eq!(joins.tables.iter().map(|table| table.filter.len()).collect::<Vec<_>>(), [2, 2, 2]);
        // One of them is about two tables, and the other one can fail. It's either assumed that it doesn't, or it has to be checked at the end.
        assert_eq!((joins.others.len(), joins.late.len(), joins.tables[0].then.len()), (1, 0, 1));
        assert_eq!(joins.needed, BTreeSet::new());
        let joins = joins_with(&format!("a, b, c WHERE {conditions}"), &[("a", 10), ("b", 10), ("c", 10)], false);
        assert_eq!((joins.others.len(), joins.late.len(), joins.tables[0].then.len()), (1, 1, 0));
        assert_eq!(joins.needed, BTreeSet::from([0, 2]));
    }

    #[test]
    fn what_all_sides_of_an_or_have_in_common() {
        let count = |condition: &str| {
            let joins = joins(&format!("a, b WHERE {condition}"), &[("a", 10), ("b", 10)]);
            (joins.keys.len(), joins.tables[0].filter.len(), joins.others.len())
        };
        // What's left also says something about each of them.
        assert_eq!(count("(a.x = b.x AND a.y = 1 AND b.y = 2) OR (a.y = 2 AND b.x > 3 AND a.x = b.x)"), (1, 1, 1));
        assert_eq!(count("(a.x = b.x AND a.y = 1) OR (a.y = 2 AND a.x = b.x)"), (1, 1, 0));
        assert_eq!(count("(a.x = b.x AND a.y = 1) OR a.x = b.x"), (1, 0, 0));
    }

    #[test]
    fn the_smallest_tables_come_first() {
        // Both small tables filter the one in the middle, before the largest one looks it up.
        let chain = joins("a JOIN b ON a.x = b.x JOIN c ON b.y = c.y JOIN d ON b.z = d.z", &[("a", 1000), ("b", 100), ("c", 10), ("d", 5)]);
        assert_eq!(stages(&chain, None), [(3, vec![], vec![2]), (2, vec![], vec![1]), (1, vec![3, 2], vec![0]), (0, vec![1], vec![])]);
        assert_eq!(stages(&chain, Some(3)).last(), Some(&(3, vec![1], vec![])));
        // Tables with the same key form a chain.
        let same = joins("a, b, c WHERE a.x = b.x AND a.x = c.x", &[("a", 30), ("b", 20), ("c", 10)]);
        assert_eq!(stages(&same, None), [(2, vec![], vec![0]), (1, vec![2], vec![0]), (0, vec![1], vec![])]);
        // The smallest one is in the middle, so it has to wait.
        let middle = joins("a, b, c WHERE a.x = b.x AND b.y = c.y", &[("a", 30), ("b", 1), ("c", 20)]);
        assert_eq!(stages(&middle, None), [(2, vec![], vec![1]), (1, vec![2], vec![0]), (0, vec![1], vec![])]);
    }

    /// One of the keys is left out, and becomes a filter.
    #[test]
    fn cycles() {
        let joins = joins("a, b, c WHERE a.x = b.x AND b.y = c.y AND c.z = a.z", &[("a", 30), ("b", 20), ("c", 10)]);
        let stages = joins.smallest_first(&[], None, &Sizes(&joins));
        assert_eq!(stages.iter().map(|stage| (stage.table, stage.keys.len())).collect::<Vec<_>>(), [(2, 1), (1, 1), (0, 0)]);
        for most_matches in [1, 2] {
            let first = joins.stored_stage(&stages[0], &[]);
            // Its column is still needed at the end, and nothing else is.
            assert_eq!(first.columns.iter().map(|(number, _)| *number).collect::<Vec<_>>(), [2]);
            let mut done = vec![];
            finish(&joins, &stages[0], most_matches, &mut done);
            assert_eq!(joins.stored_stage(&stages[1], &done).columns, []);
            finish(&joins, &stages[1], 1, &mut done);
            let last = joins.last_stage(&stages[2], &done, true, None).unwrap();
            // If there's a single match, it's one of the filters. Otherwise, these have to be copied first.
            let filters = [last.scan.filters.len(), last.pipelines.scan.filters.len()];
            assert_eq!((last.scan.lookups.len(), filters), (1, if most_matches == 1 { [1, 0] } else { [0, 1] }));
        }
    }

    /// They are checked where they meet for the first time.
    #[test]
    fn conditions_about_several_tables() {
        let from = "a, b, c, d WHERE a.x = b.x AND b.y = c.y AND c.z = d.z AND a.z < b.z AND a.y < d.y AND a.z * d.x * d.z * d.z * d.z * d.z * d.z > 7";
        let joins = joins(from, &[("a", 10), ("b", 20), ("c", 30), ("d", 40)]);
        let stages = joins.smallest_first(&[], None, &Sizes(&joins));
        assert_eq!(stages.iter().map(|stage| stage.table).collect::<Vec<_>>(), [0, 1, 2, 3]);
        let mut done = vec![];
        let columns = |stage: usize, done: &[Finished]| joins.stored_stage(&stages[stage], done).columns.into_iter().map(|(number, _)| number).collect::<Vec<_>>();
        assert_eq!(columns(0, &done), [1, 2]);
        finish(&joins, &stages[0], 1, &mut done);
        let second = joins.stored_stage(&stages[1], &done);
        assert_eq!((second.scan.filters.len(), second.scan.any_order, second.scan.joined.len()), (1, 0, 1));
        // The other column isn't needed anymore.
        assert_eq!(columns(1, &done), []);
        finish(&joins, &stages[1], 1, &mut done);
        assert_eq!(joins.stored_stage(&stages[2], &done).scan.filters.len(), 0);
        finish(&joins, &stages[2], 1, &mut done);
        let last = joins.last_stage(&stages[3], &done, true, None).unwrap();
        // It finds the row of `a` through those of the two between them. The last condition can fail, because the product can be too large. So it comes at the very end.
        let matches = last.scan.joined.iter().filter(|column| matches!(column.value, JoinedValue::Match { .. })).count();
        assert_eq!((last.scan.filters.len(), matches, last.scan.joined.len(), last.pipelines.scan.filters.len()), (1, 2, 3, 1));
    }

    /// Whatever a condition says about a key is true for all tables that have it.
    #[test]
    fn conditions_that_follow_from_others() {
        let filters = |condition: &str| {
            let joins = joins(&format!("a, b WHERE a.x = b.x AND {condition}"), &[("a", 10), ("b", 10)]);
            joins.tables.iter().map(|table| table.filter.clone()).collect::<Vec<_>>()
        };
        for condition in ["x = 5", "x < 7", "x BETWEEN 3 AND 9", "x IN (1, 2, 5)", "x = 1 OR x > 900"] {
            let all = filters(&format!("({})", condition.replace('x', "a.x")));
            assert!(!all[0].is_empty() && all[0] == all[1], "{condition}");
        }
        assert_eq!(filters("a.x <> 5").iter().map(|filters| filters.len()).collect::<Vec<_>>(), [1, 0]);
        assert_eq!(filters("(a.x = 5 OR a.y = 6)").iter().map(|filters| filters.len()).collect::<Vec<_>>(), [1, 0]);
        // One side of the `OR` says nothing about `b`.
        assert_eq!(filters("(a.y = 5 AND b.y = 6 OR a.y = 7 AND b.z < a.z)").iter().map(|filters| filters.len()).collect::<Vec<_>>(), [1, 0]);
    }

    #[test]
    fn rows_can_match_several_times() {
        let joins = joins("a, b, c WHERE a.x = b.x AND b.y = c.y AND c.z < 7", &[("a", 100), ("b", 20), ("c", 10)]);
        let stages = joins.smallest_first(&[], None, &Sizes(&joins));
        let mut done = vec![];
        finish(&joins, &stages[0], 3, &mut done);
        finish(&joins, &stages[1], 5, &mut done);
        assert_eq!(joins.most_rows(&stages[2], &done), 100 * 3 * 5);
        let last = joins.last_stage(&stages[2], &done, true, None).unwrap();
        // Counting them needs no columns, and nothing is left to filter.
        assert_eq!((&last.sources[..], last.pipelines.scan.filters.len()), (&[] as &[ColumnSource], 0));
        assert!(last.scan.is_filtered && last.scan.enough.is_none());
    }

    /// Conditions above a join can make another kind of it.
    #[test]
    fn simpler_kinds_of_joins() {
        let kinds = |from: &str| {
            let joins = joins(&format!("(SELECT 1 AS one FROM {from}) AS s"), &[("a", 10), ("b", 20), ("c", 30)]);
            joins.links.iter().map(|link| (link.kind, link.right)).collect::<Vec<_>>()
        };
        use LinkKind::{Anti, Full, Left, Semi};
        for (from, expected) in [
            ("a LEFT JOIN b ON a.x = b.x", vec![(Left, 1)]),
            ("a LEFT JOIN b ON a.x = b.x WHERE a.y > 3", vec![(Left, 1)]),
            // Rows without a match never pass these.
            ("a LEFT JOIN b ON a.x = b.x WHERE b.y > 3", vec![]),
            ("a LEFT JOIN b ON a.x = b.x WHERE b.x IS NOT NULL", vec![]),
            ("a LEFT JOIN b ON a.x = b.x WHERE a.y = 1 AND b.y = 3 OR b.y = 4", vec![]),
            ("a LEFT JOIN b ON a.x = b.x WHERE b.y > 3 OR a.y = 1", vec![(Left, 1)]),
            ("a LEFT JOIN b ON a.x = b.x JOIN c ON b.y = c.y", vec![]),
            ("a LEFT JOIN b ON a.x = b.x LEFT JOIN c ON b.y = c.y WHERE c.x = 5", vec![]),
            ("a LEFT JOIN b ON a.x = b.x SEMI JOIN c ON b.y = c.y", vec![(Semi, 2)]),
            ("a FULL JOIN b ON a.x = b.x", vec![(Full, 1)]),
            ("a FULL JOIN b ON a.x = b.x WHERE a.y = 1", vec![(Left, 1)]),
            ("a FULL JOIN b ON a.x = b.x WHERE b.y = 1", vec![(Left, 0)]),
            ("a FULL JOIN b ON a.x = b.x WHERE a.y = b.y", vec![]),
            // Something has to be null that isn't if there's a match. Here, `x` can be null, but not if it equals something.
            ("a LEFT JOIN b ON a.x = b.x WHERE b.x IS NULL", vec![(Anti, 1)]),
            ("a LEFT JOIN b ON a.x = b.x WHERE b.y IS NULL", vec![(Anti, 1)]),
            ("a LEFT JOIN b ON a.y = b.y WHERE b.x IS NULL", vec![(Left, 1)]),
            ("a RIGHT JOIN b ON a.x = b.x WHERE a.z IS NULL AND b.y > 3", vec![(Anti, 0)]),
            ("a LEFT JOIN b ON a.x = b.x LEFT JOIN c ON a.y = c.y WHERE b.x IS NULL", vec![(Left, 2), (Anti, 1)]),
            // A row of `c` has a match also if that one is left out after that.
            ("a LEFT JOIN b ON a.x = b.x FULL JOIN c ON a.y = c.y WHERE b.x IS NULL", vec![(Full, 2), (Left, 1)]),
        ] {
            assert_eq!(kinds(from), expected, "{from}");
        }
    }

    /// Goes through all stages of the usual rule. Each of them has to be possible, and to have pipelines. Returns how many of them mark rows,
    /// how many have to add rows without a match at the end, and how many read a table again.
    fn all_stages(joins: &Joins, last: Option<usize>, below: &mut dyn FnMut(usize) -> usize, context: &str) -> [usize; 3] {
        let (mut done, mut marks, mut again) = (vec![], 0, 0);
        let estimates: &dyn Estimates = if below(2) == 0 { &Sizes(joins) } else { &Samples(joins) };
        loop {
            let stages = joins.smallest_first(&done, last, estimates);
            assert!(joins.is_valid(&done, &stages), "{context}: {stages:?} after {done:?}");
            again += stages[0].again as usize;
            if let [stage] = &stages[..] {
                return [marks, joins.last_stage(stage, &done, true, None).unwrap().rest_of.is_some() as usize, again];
            }
            assert!(done.len() < 5 * joins.tables.len(), "{context}: {:?}", done.iter().map(|finished| &finished.stage).collect::<Vec<_>>());
            let finds_best = |stored: usize| joins.link_between(stages[0].table, stored).is_some_and(|link| joins.links[link].finds_best);
            if let Some(stored) = stages[0].marks.filter(|stored| finds_best(*stored)) {
                // This is stored as well, and from then on, it's as if the other table had looked up its matches there.
                let stage = joins.finding_stage(&stages[0], &done);
                let columns = stage.columns.iter().map(|(number, _)| (*number, Bounds::new(3, 50))).collect();
                let (matches, own_marks) = (stage.matches.iter().map(|(table, _)| *table).collect(), stage.marks.iter().map(|(link, _)| *link).collect());
                done.iter_mut().rfind(|finished| finished.stage.table == stored && finished.is_stored).unwrap().matches.push(stages[0].table);
                done.push(Finished {
                    is_stored: true, is_split: false, rows: 5, marked: 10, most_matches: 1, order: None, order_range: None, end: None, lookup_time: 1.0, key_values: BTreeMap::new(), columns, matches, marks: own_marks,
                    stage: stages[0].clone(),
                });
                marks += 1;
            } else if stages[0].marks.is_some() {
                joins.marking_stage(&stages[0], &done);
                marks += 1;
                let nothing = Finished {
                    is_stored: false, is_split: false, rows: 0, marked: 10, most_matches: 0, order: None, order_range: None, end: None, lookup_time: 0.0, key_values: BTreeMap::new(), columns: BTreeMap::new(), matches: vec![], marks: vec![],
                    stage: stages[0].clone(),
                };
                done.push(nothing);
            } else {
                let stage = joins.stored_stage(&stages[0], &done);
                let order = stage.orders.first().cloned().filter(|_| below(2) == 0);
                let (matches, marks) = (stage.matches.iter().map(|(table, _)| *table).collect(), stage.marks.iter().map(|(link, _)| *link).collect());
                finish(joins, &stages[0], 1 + below(2), &mut done);
                let last = done.last_mut().unwrap();
                (last.matches, last.marks, last.order) = (matches, marks, order);
            }
        }
    }

    /// Both `b` and `c` can look up `d`. If they are stored for something else before that, one of them has to be read again for it, before
    /// `a` looks up both.
    #[test]
    fn several_tables_for_the_same_join() {
        let from = "a JOIN b ON a.x = b.x AND a.y = b.y JOIN c ON b.x = c.x AND b.z = c.z LEFT JOIN d ON b.z = d.z ANTI JOIN e ON c.z = e.z AND c.y = e.y \
                    SEMI JOIN f ON a.z = f.x LEFT JOIN g ON a.y + 1 = g.x ANTI JOIN h ON a.x + 1 = h.x ANTI JOIN i ON b.z + 1 = i.x";
        let mut state = 7u64;
        let mut below = |n: usize| (random::next(&mut state) % n as u64) as usize;
        for _ in 0..1000 {
            let sizes = ["a", "b", "c", "d", "e", "f", "g", "h", "i"].map(|name| (name, 1 + below(1000)));
            let last = (below(3) == 0).then(|| below(9));
            all_stages(&joins(from, &sizes), last, &mut below, &format!("{sizes:?}"));
        }
    }

    /// Both `a` and `e` can look up `c`. If `e` is stored for that, and `a` does it instead because it's read again for `b`, then `e` has the wrong key for the
    /// full join, where nothing can be compared later.
    #[test]
    fn tables_that_were_stored_for_a_join_of_another_one() {
        let from = "a LEFT JOIN b ON a.y = b.y LEFT JOIN c ON a.x = c.y ANTI JOIN d ON a.x = d.x AND a.z < d.z JOIN e ON a.x = e.y FULL JOIN f ON a.x = f.y";
        let joins = joins(from, &[("a", 1), ("b", 1000), ("c", 40), ("d", 300), ("e", 5), ("f", 100)]);
        let mut state = 1u64;
        let mut below = |n: usize| {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            (state >> 33) as usize % n
        };
        for _ in 0..200 {
            let last = (below(3) == 0).then(|| below(6));
            all_stages(&joins, last, &mut below, from);
        }
    }

    /// The condition of the semi join isn't about any table on its left, so all of these get the same constant as a key. But that must not be the
    /// only key for tables that have a real one in common with others, or the query goes through all pairs of their rows.
    #[test]
    fn constants_are_no_reason_to_leave_out_a_key() {
        let from = "a JOIN b ON a.x = b.x JOIN c ON b.y = c.y SEMI JOIN d ON d.z > 5";
        for sizes in [[1000, 10, 1000, 5], [1000, 10, 500, 2000], [10, 1000, 20, 5], [500, 100, 10, 50], [10, 10, 10, 10]] {
            let joins = joins(from, &[("a", sizes[0]), ("b", sizes[1]), ("c", sizes[2]), ("d", sizes[3])]);
            // `b` is between the other two. If it was the first one of them, these would only have the constant in common.
            for estimates in [&Sizes(&joins) as &dyn Estimates, &Samples(&joins)] {
                let stages = joins.smallest_first(&[], None, estimates);
                assert_ne!(stages.iter().map(|stage| stage.table).find(|table| *table < 3), Some(1), "{sizes:?}: {stages:?}");
            }
        }
    }

    /// Queries with all kinds of joins, on both sides of each other. Each stage of the rule has to be possible, and to have pipelines.
    #[test]
    fn stages_of_all_kinds_of_joins() {
        let sizes = [("a", 1000), ("b", 100), ("c", 10_000), ("d", 5), ("e", 300), ("f", 40), ("g", 5000), ("h", 1)];
        let mut state = 1u64;
        let mut below = |n: usize| (random::next(&mut state) % n as u64) as usize;
        let (mut marks, mut rests, mut again) = (0, 0, 0);
        for _ in 0..10_000 {
            // With many tables, several of them can often do the same join, and some stages can be in the way of others.
            let count = if below(2) == 0 { 2 + below(3) } else { 5 + below(4) };
            let mut others: Vec<&str> = sizes.iter().map(|(name, _)| *name).collect();
            let names: Vec<&str> = (0..count).map(|_| others.swap_remove(below(others.len()))).collect();
            // Now and then, the first one isn't a table, but a single row. Then some joins have no table on the left.
            let has_row = below(6) == 0;
            let mut from = if has_row { format!("(SELECT 3 AS x, 4 AS y, 5 AS z) AS {}", names[0]) } else { names[0].to_string() };
            let mut visible = vec![names[0]];
            // Often a full join at the end, after several inner ones, because more has to be done before that. All others run on their own.
            let ends_with_full = below(3) == 0;
            for (number, name) in names.iter().enumerate().skip(1) {
                let kind = match below(14) {
                    _ if ends_with_full && number == count - 1 => "FULL JOIN",
                    0..4 => "JOIN",
                    4..6 => "LEFT JOIN",
                    6 => "RIGHT JOIN",
                    7 => "FULL JOIN",
                    8..10 => "SEMI JOIN",
                    10..12 => "ANTI JOIN",
                    12 => "ASOF JOIN",
                    _ => "ASOF LEFT JOIN",
                };
                let other = visible[below(visible.len())];
                if kind.starts_with("ASOF") {
                    let (key, op) = (["x", "y"][below(2)], [">=", ">", "<", "<="][below(4)]);
                    from = format!("{from} {kind} {name} ON {other}.{key} = {name}.x AND {other}.z {op} {name}.y");
                    visible.push(name);
                    continue;
                }
                let more = ["", "", " AND {a}.z < {b}.z", " AND {b}.y > 5", " AND {a}.y = {b}.z"][below(5)].replace("{a}", other).replace("{b}", name);
                // Without an equality, all tables on the left get a constant as a key.
                let op = if below(if kind.contains("SEMI") || kind.contains("ANTI") { 2 } else { 6 }) == 0 { "<" } else { "=" };
                from = format!("{from} {kind} {name} ON {other}.{} {op} {name}.{}{more}", ["x", "y"][below(2)], ["x", "y"][below(2)]);
                if !kind.contains("SEMI") && !kind.contains("ANTI") {
                    visible.push(name);
                }
            }
            let schema = |name: &str| {
                let columns = [Column::new(Type::Int32, Bounds { min: 0, max: 1000, nullable: true }); 3];
                let rows = sizes.iter().find(|(other, _)| *other == name).unwrap().1;
                Schema::new(["x", "y", "z"], Facts::exact(rows, columns.to_vec()))
            };
            println!("{from}");
            // Some of its joins can have queries of their own.
            let mut program = optimized(&format!("SELECT count(*), sum(z1) FROM (SELECT {}.z AS z1 FROM {from})", visible[0]), schema);
            let query = program.queries.swap_remove(program.root);
            // It's only a single table if there's nothing else than that row.
            let Some(joins) = Joins::new(&query.plan, Hashing::default(), true).unwrap_or_else(|error| panic!("{from}: {error}")) else { continue };
            let last = (below(3) == 0).then(|| below(joins.tables.len()));
            let [new_marks, new_rests, new_again] = all_stages(&joins, last, &mut below, &from);
            (marks, rests, again) = (marks + new_marks, rests + new_rests, again + new_again);
        }
        assert!(marks > 100 && rests > 100 && again > 100, "{marks} {rests} {again}");
    }

    /// With these, the usual rule gets stuck, depending on how many rows the first tables turn out to have. Then any other order has to do.
    #[test]
    fn joins_where_the_rule_gets_stuck() {
        let sizes = [("a", 1000), ("b", 100), ("c", 10_000), ("d", 5), ("e", 300), ("f", 40), ("g", 5000), ("h", 1)];
        for from in [
            "e FULL JOIN d ON e.x = d.x LEFT JOIN f ON d.x = f.x AND d.y = f.z LEFT JOIN c ON d.x < c.x FULL JOIN b ON f.y = b.y RIGHT JOIN h ON f.x = h.x AND f.z \
             < h.z",
            "d JOIN c ON d.y = c.y AND d.y = c.z JOIN h ON d.x = h.x ANTI JOIN a ON c.y = a.y SEMI JOIN f ON h.x = f.y FULL JOIN g ON d.x = g.x AND g.y > 5 LEFT \
             JOIN e ON h.y = e.x SEMI JOIN b ON d.x = b.y AND d.y = b.z",
            "h LEFT JOIN g ON h.x = g.y AND h.z < g.z JOIN f ON h.y = f.x SEMI JOIN b ON f.x < b.x AND f.y = b.z RIGHT JOIN d ON f.y = d.x LEFT JOIN c ON h.y = \
             c.y AND c.y > 5 RIGHT JOIN a ON f.y = a.y AND a.y > 5",
            "h FULL JOIN e ON h.y = e.y JOIN d ON h.x = d.x AND h.y = d.z ANTI JOIN a ON d.y = a.y AND d.z < a.z JOIN g ON d.y = g.y AND d.y = g.z FULL JOIN f ON \
             g.y = f.x JOIN c ON f.y = c.y LEFT JOIN b ON h.y = b.y AND b.y > 5",
        ] {
            let mut state = 1u64;
            let mut below = |n: usize| (random::next(&mut state) % n as u64) as usize;
            for _ in 0..300 {
                let joins = joins(from, &sizes);
                let last = (below(3) == 0).then(|| below(joins.tables.len()));
                all_stages(&joins, last, &mut below, from);
            }
        }
    }

    /// The range of a key in each table is known before anything is read, and what they have in common can be skipped by.
    #[test]
    fn ranges_of_whole_tables() {
        let conditions = |a: (i64, i64), b: (i64, i64), ty: Type| {
            let schema = |name: &str| {
                let (min, max) = if name == "a" { a } else { b };
                Ok::<_, Error>(Schema::new(["x"], Facts::exact(10, vec![Column::new(ty, Bounds::new(min, max))])))
            };
            let query = crate::parse("SELECT count(*) FROM a, b WHERE a.x = b.x", schema).unwrap();
            let joins = Joins::new(&query.plan, Hashing::default(), true).unwrap().unwrap();
            let scans = [0, 1].map(|table| joins.skipping(table, &[], &[]).conditions);
            scans.map(|conditions| conditions.iter().map(|condition| (condition.op, condition.constant)).collect::<Vec<_>>())
        };
        use Comparison::{Ge, Le};
        assert_eq!(conditions((0, 1000), (0, 1000), Type::Int32), [vec![], vec![]]);
        assert_eq!(conditions((0, 1000), (200, 300), Type::Int32), [vec![(Ge, 200), (Le, 300)], vec![]]);
        assert_eq!(conditions((0, 250), (200, 300), Type::Int64), [(); 2].map(|_| vec![(Ge, 200), (Le, 250)]));
        // Then nothing matches.
        assert_eq!(conditions((0, 10), (20, 30), Type::Date), [(); 2].map(|_| vec![(Ge, 20), (Le, 10)]));
        assert_eq!(conditions((0, 10), (2, 3), Type::Float64), [vec![], vec![]]);
    }

    /// Only the range of the keys in a finished table is known before looking anything up, and that only helps to skip row groups. If
    /// all of them are the same, they still have to be read.
    #[test]
    fn samples_read_all_keys() {
        let joins = joins("a, b WHERE a.x = b.x", &[("a", 100), ("b", 20)]);
        let mut done = vec![];
        finish(&joins, &joins.smallest_first(&[], None, &Sizes(&joins))[0], 1, &mut done);
        done[0].key_values.insert(0, KeyValues::Numbers { min: 7, max: 7, all: Some([7].into()) });
        let sampled = joins.sampled(0, &[1], &done);
        assert_eq!((sampled.scan.conditions.len(), sampled.scan.key_conditions.len()), (2, 1));
        assert_eq!((sampled.scan.columns.len(), sampled.keys[0].1.pipeline.columns.len()), (1, 1));
        assert!(sampled.keys[0].1.can_be_null);
        assert_eq!(joins.sampled(0, &[], &done).scan.conditions, []);
    }

    #[test]
    fn stages_that_need_nothing_of_each_other() {
        // `d` isn't next to `a`, so it has to look up `c`.
        let joins = joins("a, b, c, d WHERE a.x = b.x AND a.y = c.y AND c.z = d.z", &[("a", 1000), ("b", 10), ("c", 20), ("d", 30)]);
        let mut stages = joins.smallest_first(&[], None, &Sizes(&joins));
        assert_eq!(stages.iter().map(|stage| (stage.table, stage.lookups.clone())).collect::<Vec<_>>(), [(1, vec![]), (3, vec![]), (2, vec![3]), (0, vec![1, 2])]);
        assert_eq!([independent(&stages), independent(&stages[1..]), independent(&stages[2..]), independent(&stages[3..])], [2, 1, 1, 0]);
        stages[1].filters = vec![1];
        assert_eq!(independent(&stages), 1);
    }

    #[test]
    fn stages_that_filter_none_of_the_others() {
        let count = |from: &str, rows: &[(&str, usize)]| {
            let joins = joins(from, rows);
            joins.at_once(&joins.smallest_first(&[], None, &Sizes(&joins)), &[])
        };
        let star = "a, b, c, d WHERE a.x = b.x AND a.y = c.y AND a.z = d.z";
        assert_eq!(count(star, &[("a", 1000), ("b", 10), ("c", 20), ("d", 30)]), 3);
        // The first one filters the second one.
        assert_eq!(count("a, b, c WHERE a.x = b.x AND a.x = c.x", &[("a", 1000), ("b", 10), ("c", 20)]), 1);
    }

    #[test]
    fn impossible_stages() {
        let joins = joins("a, b, c WHERE a.x = b.x AND b.y = c.y", &[("a", 30), ("b", 20), ("c", 10)]);
        let stage = |table, lookups: &[usize], keys: &[usize]| Stage { table, lookups: lookups.to_vec(), keys: keys.iter().copied().collect(), ..Stage::default() };
        assert!(joins.is_valid(&[], &[stage(0, &[], &[0]), stage(1, &[0], &[1]), stage(2, &[1], &[])]));
        for stages in [
            // Without `c`, twice the same one, nobody looks up `a`, or two do.
            vec![stage(0, &[], &[0]), stage(1, &[0], &[])],
            vec![stage(0, &[], &[0]), stage(0, &[], &[0]), stage(1, &[0], &[])],
            vec![stage(0, &[], &[0]), stage(1, &[], &[1]), stage(2, &[1], &[])],
            vec![stage(0, &[], &[0]), stage(1, &[0], &[1]), stage(2, &[0, 1], &[])],
            // `c` doesn't have the key of `a`, it isn't stored yet, or there's no key.
            vec![stage(0, &[], &[0]), stage(1, &[], &[1]), stage(2, &[0, 1], &[])],
            vec![stage(1, &[0], &[1]), stage(0, &[], &[0]), stage(2, &[1], &[])],
            vec![stage(0, &[], &[]), stage(1, &[0], &[1]), stage(2, &[1], &[])],
        ] {
            assert!(!joins.is_valid(&[], &stages), "{stages:?}");
        }
        // In the first list, `a` can't filter `c` without its key, and nothing can filter by a table that isn't stored yet, twice by the
        // same one, or by one that it looks up anyway.
        for (at, filter, is_valid) in [(0, vec![], true), (2, vec![0], false), (0, vec![1], false), (1, vec![0], false), (2, vec![1], false)] {
            let mut stages = vec![stage(0, &[], &[0]), stage(1, &[0], &[1]), stage(2, &[1], &[])];
            stages[at].filters = filter;
            assert_eq!(joins.is_valid(&[], &stages), is_valid, "{stages:?}");
        }
        let same = self::joins("a, b, c, d WHERE a.x = b.x AND a.x = c.x AND c.y = d.y", &[("a", 1), ("b", 2), ("c", 3), ("d", 4)]);
        for (filters, is_valid) in [(vec![], true), (vec![0], true), (vec![0, 0], false)] {
            let stages = [stage(0, &[], &[0]), stage(1, &[0], &[0]), Stage { filters, ..stage(2, &[1], &[1]) }, stage(3, &[2], &[])];
            assert_eq!(same.is_valid(&[], &stages), is_valid, "{stages:?}");
        }
    }
}
