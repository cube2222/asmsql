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
//! - `split.rs` finds out which conditions are about a single table, and what has to be the same in several of them.
//! - `rule.rs` decides which table is read when, and which ones look up rows in it. Anything else can decide that as well,
//!   because every list of stages that [`Joins::is_valid`] accepts gives the same rows.
//! - `build/joins.rs` makes the pipelines. After the last stage, it's an ordinary query over a single table that has the columns
//!   of all others as well. So nothing that comes later knows about joins.

mod rule;
mod split;

use crate::{Bounds, Expr, Pipelines, Plan, Schema};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

/// What a query needs of several tables. The columns of all tables together are numbered as in [`Plan::Join`].
#[derive(Debug)]
pub struct Joins {
    pub tables: Vec<JoinTable>,
    pub keys: Vec<JoinKey>,
    /// Conditions about several tables that aren't keys, and all that can fail. They are for the columns of all tables, and are
    /// checked after the last stage, so that a row without a match never causes an error.
    pub(crate) others: Vec<Expr>,
    /// What comes after the joins. It starts with a table that has the columns of all.
    pub(crate) rest: Plan,
    /// The pipelines for that if there are no rows at all.
    pub without_rows: Pipelines,
    /// The columns of all tables that they need, including the conditions.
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
    /// About the columns that it still has, by their number in the table.
    pub columns: BTreeMap<usize, Bounds>,
}

/// Decides about all stages that are left, given those that are finished. It's asked again after each of them, and only the next
/// stage is certain to happen.
pub type JoinRule = Arc<dyn Fn(&Joins, &[Finished]) -> Vec<Stage> + Send + Sync>;

impl Joins {
    /// The numbers of the keys that a table has.
    pub fn keys_of(&self, table: usize) -> BTreeSet<usize> {
        (0..self.keys.len()).filter(|key| self.keys[*key].of.contains_key(&table)).collect()
    }

    /// The keys that a table has together with at least one of these.
    fn shared(&self, table: usize, others: impl IntoIterator<Item = usize>) -> BTreeSet<usize> {
        let of_others: BTreeSet<usize> = others.into_iter().filter(|other| *other != table).flat_map(|other| self.keys_of(other)).collect();
        &self.keys_of(table) & &of_others
    }

    /// Whether these stages can follow after the finished ones. Then all of them together read every table once, and every table
    /// but the last one is looked up by exactly one later stage, which has the keys for that.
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
        reads_all && all.iter().enumerate().all(is_looked_up)
    }
}
