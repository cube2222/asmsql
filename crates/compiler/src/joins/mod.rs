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
//! - `split.rs` finds out which conditions are about a single table, and what has to be the same in several of them. `implied.rs`
//!   finds what else follows from these for single tables.
//! - `rule.rs` decides which table is read when, and which ones look up rows in it. For that, it can ask for [`Estimates`]. Anything
//!   else can decide that as well, because every list of stages that [`Joins::is_valid`] accepts gives the same rows.
//! - `build/joins.rs` makes the pipelines, and `build/across.rs` those for conditions about several tables. After the last stage,
//!   it's an ordinary query over a single table that has the columns of all others as well. So nothing that comes later knows about
//!   joins.

mod implied;
mod rule;
mod split;

pub use rule::{Estimates, Left};

use crate::{Bounds, Expr, Pipelines, Plan, Schema, TextRange, Type};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// What a query needs of several tables. The columns of all tables together are numbered as in [`Plan::Join`].
#[derive(Debug)]
pub struct Joins {
    pub tables: Vec<JoinTable>,
    pub keys: Vec<JoinKey>,
    /// Conditions about several tables that aren't keys, and all that can fail. They are for the columns of all tables. The latter are
    /// checked after the last stage, so that a row without a match never causes an error.
    pub(crate) others: Vec<Expr>,
    /// What comes after the joins. It starts with a table that has the columns of all.
    pub(crate) rest: Plan,
    /// The pipelines for that if there are no rows at all.
    pub without_rows: Pipelines,
    /// The columns of all tables that they need, including the conditions that can fail.
    pub(crate) needed: BTreeSet<usize>,
}

#[derive(Debug)]
pub struct JoinTable {
    pub schema: Schema,
    /// The number that its first column has among those of all tables.
    pub first: usize,
    /// The conditions that are only about this table. None of them can fail.
    pub filter: Vec<Expr>,
}

/// Something that has to be the same in several tables, such as `a.x` and `b.y` if there's the condition `a.x = b.y`.
#[derive(Debug)]
pub struct JoinKey {
    /// What it is in each of these tables, by the number of the table. It can be compared as it is: as a number with 64 bits, or
    /// as text.
    pub of: BTreeMap<usize, Expr>,
}

/// A part of a query with joins: reads a table, and keeps the rows that pass its filter and have a match in some others.
#[derive(Clone, Debug, PartialEq)]
pub struct Stage {
    pub table: usize,
    /// The tables that it looks up rows in. They have been stored by earlier stages, and no other stage does the same.
    pub lookups: Vec<usize>,
    /// Other tables that are stored already, and by a key that this one has as well. Another stage looks up their rows, but it only
    /// needs those that have a match here too. So they can filter this table, which is only for speed.
    pub filters: Vec<usize>,
    /// The keys by which a later stage looks up the rows of this one. That has to be a table with all of them. If there are none,
    /// this is the last stage, whose rows aren't stored.
    pub keys: BTreeSet<usize>,
}

/// What's known about a table once it's stored.
#[derive(Clone, Debug)]
pub struct Finished {
    pub stage: Stage,
    pub rows: usize,
    /// The most rows that have the same key.
    pub most_matches: usize,
    /// Roughly how many nanoseconds it takes to look up a key.
    pub lookup_time: f64,
    /// What's known about the values of its keys. See [`Stage::keys`].
    pub key_values: BTreeMap<usize, KeyValues>,
    /// About the columns that it still has, by their number in the table.
    pub columns: BTreeMap<usize, Bounds>,
}

/// The values of a key in a table that is stored.
#[derive(Clone, Debug)]
pub enum KeyValues {
    /// The smallest and largest number, and all of them in order if there are only a few.
    Numbers { min: i64, max: i64, all: Option<Arc<[i64]>> },
    Texts(TextRange),
}

/// Decides about all stages that are left, given those that are finished. It's asked again after each of them, and only the next
/// stage is certain to happen.
pub type JoinRule = Arc<dyn Fn(&Joins, &[Finished], &dyn Estimates) -> Vec<Stage> + Send + Sync>;

impl Joins {
    /// The numbers of the keys that a table has.
    pub fn keys_of(&self, table: usize) -> BTreeSet<usize> {
        (0..self.keys.len()).filter(|key| self.keys[*key].of.contains_key(&table)).collect()
    }

    /// The columns of a table with text that its filter doesn't need, but something after it does.
    pub fn texts_after_filter(&self, table: usize) -> BTreeSet<usize> {
        let JoinTable { schema, first, filter } = &self.tables[table];
        let needed = self.needed.iter().copied().chain(self.others.iter().flat_map(|condition| condition.column_numbers()));
        let of_table = needed.filter(|column| self.owner(*column) == table).map(|column| column - first);
        let is_filtered = |column: usize| filter.iter().any(|condition| condition.column_numbers().contains(&column));
        of_table.filter(|column| schema.columns[*column].ty == Type::Text && !is_filtered(*column)).collect()
    }

    /// The keys that a table has together with at least one of these.
    fn shared(&self, table: usize, others: impl IntoIterator<Item = usize>) -> BTreeSet<usize> {
        let of_others: BTreeSet<usize> = others.into_iter().filter(|other| *other != table).flat_map(|other| self.keys_of(other)).collect();
        &self.keys_of(table) & &of_others
    }

    /// Whether these stages can follow after the finished ones. Then all of them together read every table once, and every table
    /// but the last one is looked up by exactly one later stage, which has the keys for that. Filters have them as well.
    pub fn is_valid(&self, finished: &[Finished], stages: &[Stage]) -> bool {
        let all: Vec<&Stage> = finished.iter().map(|finished| &finished.stage).chain(stages).collect();
        let reads_all = all.iter().map(|stage| stage.table).collect::<BTreeSet<_>>().len() == self.tables.len() && all.len() == self.tables.len();
        let is_looked_up = |(i, stage): (usize, &&Stage)| {
            let later: Vec<&&Stage> = all[i + 1..].iter().filter(|later| later.lookups.contains(&stage.table)).collect();
            let count = all.iter().flat_map(|stage| &stage.lookups).filter(|table| **table == stage.table).count();
            match later[..] {
                [] => i + 1 == all.len() && count == 0 && stage.keys.is_empty(),
                [later] => count == 1 && !stage.keys.is_empty() && stage.keys.is_subset(&(&self.keys_of(stage.table) & &self.keys_of(later.table))),
                _ => false,
            }
        };
        let can_filter = |stage: &Stage, before: &[&Stage], table: usize| {
            let filter = before.iter().find(|before| before.table == table);
            !stage.lookups.contains(&table) && filter.is_some_and(|filter| filter.keys.is_subset(&self.keys_of(stage.table)))
        };
        let are_possible = |(i, stage): (usize, &&Stage)| {
            let is_new = |at: usize| !stage.filters[..at].contains(&stage.filters[at]);
            stage.filters.iter().enumerate().all(|(at, table)| is_new(at) && can_filter(stage, &all[..i], *table))
        };
        reads_all && all.iter().enumerate().all(is_looked_up) && all.iter().enumerate().all(are_possible)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, ColumnSource, Comparison, Error, JoinedValue};

    /// Tables with these names and numbers of rows. They have the whole numbers `x`, `y` and `z`, and `x` can be null.
    fn joins(from: &str, rows: &[(&str, usize)]) -> Joins {
        let schema = |name: &str| {
            let columns = ["x", "y", "z"].map(|column| Column { nullable: column == "x", min: 0, max: 1000, ..Column::new(column, Type::Int32, true) });
            let rows = rows.iter().find(|(other, _)| *other == name).unwrap().1;
            Ok::<_, Error>(Schema { most_rows: rows, estimated_rows: rows, columns: columns.to_vec(), unsupported: vec![] })
        };
        let query = crate::parse(&format!("SELECT count(*) FROM {from}"), schema).unwrap();
        Joins::new(&query.plan, u32::MAX).unwrap().unwrap()
    }

    /// Nothing but the sizes of the tables, so that nothing has to be read.
    struct Sizes<'a>(&'a Joins);

    impl Estimates for Sizes<'_> {
        fn most(&self, left: &Left) -> usize {
            self.0.tables[left.table].schema.estimated_rows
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
        finished.push(Finished { stage: stage.clone(), rows: 10, most_matches, lookup_time: 1.0, key_values, columns });
    }

    #[test]
    fn conditions_are_split() {
        let conditions = "a.x = b.x AND b.x = c.x AND b.y = c.y AND a.y = 5 AND a.y < c.z AND a.z + 1 > a.x AND c.x = c.z AND c.y = b.z AND 1 = 1";
        let joins = joins(&format!("a, b, c WHERE {conditions}"), &[("a", 10), ("b", 10), ("c", 10)]);
        let keys: Vec<Vec<(usize, usize)>> = joins.keys.iter().map(|key| key.of.iter().map(|(table, expr)| (*table, expr.column_number())).collect()).collect();
        // `b` has two columns in the second one, so that these also have to be the same.
        assert_eq!(keys, [vec![(0, 0), (1, 0), (2, 0)], vec![(1, 1), (2, 1)]]);
        assert_eq!(joins.tables.iter().map(|table| table.filter.len()).collect::<Vec<_>>(), [2, 2, 2]);
        // One of them is about two tables, and the other one can fail. Only the latter has to be checked at the end.
        assert_eq!(joins.others.len(), 2);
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
            let last = joins.last_stage(&stages[2], &done, u32::MAX).unwrap();
            // If there's a single match, it's one of the filters. Otherwise, these have to be copied first.
            let filters = [last.scan.filters.len(), last.pipelines.scan.filters.len()];
            assert_eq!((last.scan.lookups.len(), filters), (1, if most_matches == 1 { [1, 0] } else { [0, 1] }));
        }
    }

    /// They are checked where they meet for the first time.
    #[test]
    fn conditions_about_several_tables() {
        let from = "a, b, c, d WHERE a.x = b.x AND b.y = c.y AND c.z = d.z AND a.z < b.z AND a.y < d.y AND a.z + d.x > 7";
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
        let last = joins.last_stage(&stages[3], &done, u32::MAX).unwrap();
        // It finds the row of `a` through those of the two between them. The last condition can fail, so it comes at the very end.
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
        let last = joins.last_stage(&stages[2], &done, u32::MAX).unwrap();
        // Counting them needs no columns, and nothing is left to filter.
        assert_eq!((&last.sources[..], last.pipelines.scan.filters.len()), (&[] as &[ColumnSource], 0));
        assert!(last.scan.is_filtered && last.scan.enough.is_none());
    }

    /// The range of a key in each table is known before anything is read, and what they have in common can be skipped by.
    #[test]
    fn ranges_of_whole_tables() {
        let conditions = |a: (i64, i64), b: (i64, i64), ty: Type| {
            let schema = |name: &str| {
                let (min, max) = if name == "a" { a } else { b };
                let columns = vec![Column { min, max, ..Column::new("x", ty, false) }];
                Ok::<_, Error>(Schema { most_rows: 10, estimated_rows: 10, columns, unsupported: vec![] })
            };
            let query = crate::parse("SELECT count(*) FROM a, b WHERE a.x = b.x", schema).unwrap();
            let joins = Joins::new(&query.plan, u32::MAX).unwrap().unwrap();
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
    fn impossible_stages() {
        let joins = joins("a, b, c WHERE a.x = b.x AND b.y = c.y", &[("a", 30), ("b", 20), ("c", 10)]);
        let stage = |table, lookups: &[usize], keys: &[usize]| Stage { table, lookups: lookups.to_vec(), filters: vec![], keys: keys.iter().copied().collect() };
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
