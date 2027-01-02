//! What a query computes, with resolved columns and known types.

mod aggregates;
mod change;
mod choice;
mod conversions;
mod different;
mod expr;
mod facts;
#[cfg(debug_assertions)]
mod form;
mod joins;
mod large;
mod like;
mod moments;
mod needed;
mod nulls;
mod numbers;
mod ranks;
mod sql;
mod windows;

pub use aggregates::{Aggregate, BestRow, OfCounts, OfPairs, Precision, Spread, TextOfRows, collected, with_sorted_texts};
pub use change::{Copied, Kept, Numbering};
pub use expr::{Each, Expr, ExprKind, PLACES_IN_MORSEL, Reduce, either_bounds, extreme_bounds, infinities};
pub use facts::{become_exact, rows_of_all};
pub use joins::{BestMatch, JoinInput, JoinKind, JoinTree, conditions_of};
pub(crate) use needed::{MOST_PARTS, if_not_true, if_true};
pub use numbers::{Arithmetic, NO_RESULT, TOO_LARGE};
pub use ranks::{Fraction, Rank};
pub use sql::{aggregates_to_sql, all_to_sql};
pub use conversions::{conversion_can_fail, converted, power_of_ten};
pub use windows::{Excluded, Frame, FrameEnd, FrameLimit, FrameUnits, WindowFunction, WindowPlace, WindowValue, are_in_table_order};

use crate::Origin;
use extension::{Bounds, Column, Comparison, Exact, Facts, Type, float_order};
use std::collections::BTreeSet;

/// A chain of operators, from the table to the result: scan, filter, aggregate, filter, window, filter, sort, limit,
/// project. Most of them are optional. Expressions refer to the columns of the operator's input.
#[derive(Clone, Debug, PartialEq)]
pub enum Plan {
    Scan { origin: Origin, facts: Facts },
    /// Combines the rows of several tables. Its columns are those of the first input, then those of the second one, and so on,
    /// wherever these are in the tree. Conditions on its rows are part of the tree, and never in a filter after it.
    Join { inputs: Vec<JoinInput>, tree: JoinTree },
    /// Keeps the rows for which the predicate is true, so neither false nor null.
    Filter { input: Box<Plan>, predicate: Expr },
    /// Makes a row for each distinct combination of the keys, or a single one if there are no keys.
    /// Its columns are the keys, and then the aggregates.
    ///
    /// If there are some `sets`, it does that once for each of them, only with the keys whose numbers are in there. The others are null then,
    /// and after the keys comes one more column that says which ones these are, see [`missing_keys`].
    Aggregate { input: Box<Plan>, keys: Vec<Expr>, sets: Vec<KeySet>, aggregates: Vec<Aggregate> },
    /// Adds the values of window functions to its rows, which are sorted by some keys for that. Its columns are the ones that are kept of the
    /// input, and then the functions.
    Window { input: Box<Plan>, kept: Vec<Expr>, keys: Vec<SortKey>, functions: Vec<WindowFunction> },
    /// With `first_of_each`, some rows can already be left out, but don't have to be.
    Sort { input: Box<Plan>, keys: Vec<SortKey>, first_of_each: Option<FirstOfKeys> },
    /// Skips `offset` rows, and keeps at most `rows` of the others. If the input is sorted, the first ones.
    Limit { input: Box<Plan>, offset: usize, rows: Option<usize> },
    Project { input: Box<Plan>, columns: Vec<Expr> },
}

/// The numbers of the keys that rows are grouped by.
pub type KeySet = BTreeSet<usize>;

/// What the column after the keys has in the groups of a set, given how many keys there are: a number with a bit for each of them, which is 1 if
/// the set doesn't have it. The last key has the lowest bit.
pub fn missing_keys(keys: usize, set: &KeySet) -> Expr {
    let bits = (0..keys).fold(0, |bits, key| bits << 1 | !set.contains(&key) as i64);
    Expr::constant(bits, type_of_missing_keys(keys))
}

pub fn type_of_missing_keys(keys: usize) -> Type {
    if keys < 32 { Type::Int32 } else { Type::Int64 }
}

/// How many columns come before the aggregates of a [`Plan::Aggregate`].
pub fn columns_of_keys(keys: &[Expr], sets: &[KeySet]) -> usize {
    keys.len() + !sets.is_empty() as usize
}

/// For each combination of values that this many of the first sort keys have, only this many of the first rows are needed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FirstOfKeys {
    pub keys: usize,
    pub rows: usize,
}

impl Plan {
    /// Where the chain starts.
    pub fn source(&self) -> &Plan {
        self.input().map_or(self, Plan::source)
    }

    pub fn source_mut(&mut self) -> &mut Plan {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => self,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.source_mut(),
        }
    }

    /// Whether what comes after it is about other columns than those of its input.
    pub fn has_own_columns(&self) -> bool {
        matches!(self, Plan::Aggregate { .. } | Plan::Window { .. } | Plan::Project { .. })
    }

    /// Whether it only filters a table and calculates something for each row.
    pub fn is_about_table(&self) -> bool {
        match self {
            Plan::Scan { .. } => true,
            Plan::Filter { input, .. } | Plan::Project { input, .. } => input.is_about_table(),
            _ => false,
        }
    }

    /// What the rows of the table have to pass, if that's not up to a join.
    pub fn table_filter(&self) -> Option<&Expr> {
        match self {
            Plan::Filter { input, predicate } if matches!(**input, Plan::Scan { .. }) => Some(predicate),
            _ => self.input()?.table_filter(),
        }
    }

    /// The same with a filter. There's never one right after another one or after a join, because rules only look at a single one after the tables.
    pub fn filtered(self, predicate: Option<Expr>) -> Plan {
        match (self, predicate) {
            (Plan::Join { inputs, tree }, Some(predicate)) => Plan::Join { inputs, tree: tree.filtered(predicate) },
            (Plan::Filter { input, predicate: first }, Some(predicate)) => Plan::Filter { input, predicate: first.and(predicate) },
            (input, Some(predicate)) => Plan::Filter { input: Box::new(input), predicate },
            (input, None) => input,
        }
    }

    /// Where the rows of its tables come from, and what these are like.
    pub fn tables(&self) -> Vec<(&Origin, &Facts)> {
        match self.source() {
            Plan::Scan { origin, facts } => vec![(origin, facts)],
            Plan::Join { inputs, .. } => inputs.iter().filter_map(|input| if let JoinInput::Table { origin, facts, .. } = input { Some((origin, facts)) } else { None }).collect(),
            _ => unreachable!("it starts with tables"),
        }
    }

    /// The numbers of these among the inputs of the join, if there is one.
    pub fn numbers_of_tables(&self) -> Vec<usize> {
        match self.source() {
            Plan::Join { inputs, .. } => inputs.iter().enumerate().filter(|(_, input)| matches!(input, JoinInput::Table { .. })).map(|(number, _)| number).collect(),
            _ => vec![0],
        }
    }

    pub fn tables_mut(&mut self) -> Vec<(&mut Origin, &mut Facts)> {
        match self.source_mut() {
            Plan::Scan { origin, facts } => vec![(origin, facts)],
            Plan::Join { inputs, .. } => {
                inputs.iter_mut().filter_map(|input| if let JoinInput::Table { origin, facts, .. } = input { Some((origin, facts)) } else { None }).collect()
            }
            _ => unreachable!("it starts with tables"),
        }
    }

    /// Sorts rows by their place where they otherwise just stay in the order of the table, for texts and window functions. That takes longer, but sorted rows can go to disk. Returns whether that changes
    /// anything.
    pub fn sort_by_place(&mut self) -> bool {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => false,
            Plan::Window { input, keys, functions, .. } if input.is_about_table() && are_in_table_order(functions, keys.len()) => {
                keys.push(SortKey { expr: Expr::place(), descending: false, nulls_first: false });
                true
            }
            Plan::Aggregate { input, aggregates, .. } => {
                let changed = aggregates.iter_mut().map(Aggregate::sort_by_place).fold(false, |any, changed| any | changed);
                input.sort_by_place() | changed
            }
            Plan::Filter { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.sort_by_place(),
        }
    }

    /// Whether its rows can say where others are in a table, so that somebody looks for them there. It's only about an order if a text is put together, or if window functions are sorted by it.
    pub fn finds_places(&self) -> bool {
        let has_place = |expr: &Expr| !expr.find(|expr| expr.kind == ExprKind::Place).is_empty();
        let has_own = match self {
            Plan::Aggregate { keys, aggregates, .. } => keys.iter().chain(aggregates.iter().filter(|aggregate| !matches!(aggregate, Aggregate::Concat(_))).flat_map(Aggregate::exprs)).any(has_place),
            Plan::Window { kept, functions, .. } => kept.iter().chain(functions.iter().flat_map(WindowFunction::exprs)).any(has_place),
            _ => self.own_exprs().into_iter().any(has_place),
        };
        has_own || self.input().is_some_and(Plan::finds_places)
    }

    /// The expressions of all operators, including the conditions of joins.
    pub fn exprs(&self) -> Vec<&Expr> {
        [self.own_exprs(), self.input().map_or(vec![], Plan::exprs)].concat()
    }

    /// The same without those of the operators below.
    pub fn own_exprs(&self) -> Vec<&Expr> {
        match self {
            Plan::Scan { .. } | Plan::Limit { .. } => vec![],
            Plan::Join { tree, .. } => tree.exprs(),
            Plan::Filter { predicate, .. } => vec![predicate],
            Plan::Aggregate { keys, aggregates, .. } => keys.iter().chain(aggregates.iter().flat_map(Aggregate::exprs)).collect(),
            Plan::Window { kept, keys, functions, .. } => kept.iter().chain(keys.iter().map(|key| &key.expr)).chain(functions.iter().flat_map(WindowFunction::exprs)).collect(),
            Plan::Sort { keys, .. } => keys.iter().map(|key| &key.expr).collect(),
            Plan::Project { columns, .. } => columns.iter().collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SortKey {
    pub expr: Expr,
    pub descending: bool,
    pub nulls_first: bool,
}

impl SortKey {
    /// The same order by something else.
    pub fn map(&self, change: impl Fn(&Expr) -> Expr) -> SortKey {
        SortKey { expr: change(&self.expr), ..self.clone() }
    }
}
