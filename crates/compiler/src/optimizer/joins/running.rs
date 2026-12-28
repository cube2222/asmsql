//! Aggregates over all pairs of rows in a range, without going through the pairs:
//!
//! ```text
//! SELECT v.k, v.y, sum(t.x) FROM v JOIN t ON t.k = v.k AND t.y < v.y GROUP BY v.k, v.y
//! ```
//!
//! That's what a subquery with a single inequality becomes. If the rows of `v` with the same key are sorted by `y`, each row of `t` counts
//! for the first one with a larger `y`, and for all after it. So it's only added to that first one. Once this is done for all of `t`, each
//! row of `v` still has to get the totals of the one before it.
//!
//! Every row of `v` needs a group for that, even if nothing was added to it. That's why they also come on their own after all pairs, with
//! nulls for all other tables. The groups are numbered by the rows of `v`, and one without any pair up to it isn't in the result.

use super::{ColumnOf, Joins, find, plan_over};
use crate::{Aggregate, Comparison, Expr, ExprKind, Facts, Finished, Pipelines, Plan, Result, Stage, Type, build::RunningKey};
use std::collections::BTreeSet;

/// A query that can run like this.
#[derive(Debug)]
pub struct Running {
    /// The table whose rows are the groups.
    pub table: usize,
    /// What comes after the joins then. It also needs two more columns: the number of the row in that table, and whether it's a pair.
    pub(crate) rest: Plan,
    /// The position of the first one of these among the keys of the groups.
    pub(crate) key: usize,
}

impl Joins {
    /// Finds out whether a query is like that, and adds the columns that it needs then.
    pub(super) fn with_running(mut self, hash_mask: u32) -> Result<Joins> {
        if let Some(running) = self.running() {
            self.columns.extend([ColumnOf::Row(running.table), ColumnOf::Pair]);
            // It can need more of the other tables, because their columns are null for the rows on their own. For example, `count(t.x)` isn't just the number of rows.
            let mut facts = self.facts(true);
            self.are_missing_for_rows_of(&running, &mut facts);
            let key = RunningKey { key: running.key, descending: false };
            let pipelines = Pipelines::with_running(&plan_over(&running.rest, facts, std::iter::empty()), hash_mask, Some(key))?;
            let is_of_table = |column: &usize| matches!(self.columns.get(*column), Some(ColumnOf::Table(_)));
            self.needed.extend(pipelines.scan.columns.iter().map(|column| column.number).filter(is_of_table));
            self.running = Some(running);
        }
        Ok(self)
    }

    /// All other tables have no row for the rows of that table on their own.
    pub(crate) fn are_missing_for_rows_of(&self, running: &Running, facts: &mut Facts) {
        let is_of_others = |of: &ColumnOf| matches!(of, ColumnOf::Table(table) if *table != running.table);
        facts.columns.iter_mut().zip(&self.columns).filter(|(_, of)| is_of_others(of)).for_each(|(column, _)| column.bounds.nullable = true);
    }

    fn running(&self) -> Option<Running> {
        let above = self.rest.operators();
        let [Plan::Aggregate { keys, sets, aggregates, .. }, above @ ..] = &above[..] else { return None };
        if !sets.is_empty() || !self.links.is_empty() || !self.late.is_empty() {
            return None;
        }
        let owner = |column: usize| if let ColumnOf::Table(table) = self.columns[column] { Some(table) } else { None };
        let columns: BTreeSet<usize> = keys.iter().map(only_column).collect::<Option<_>>()?;
        let table = owner(*columns.first()?)?;
        let is_own = |column: &usize| owner(*column) == Some(table);
        let needs_pairs = |aggregate: &Aggregate| {
            aggregate.needs_groups() || aggregate.value().is_some_and(|value| value.column_numbers().iter().any(is_own))
        };
        if !columns.iter().all(is_own) || aggregates.iter().any(needs_pairs) {
            return None;
        }
        // Everything that connects its rows with others is a key of the groups, and nothing else is.
        let conditions: Vec<&Expr> = self.others.iter().filter(|condition| condition.column_numbers().iter().any(is_own)).collect();
        let [condition] = conditions[..] else { return None };
        let first = self.tables[table].first;
        let connecting = self.keys.iter().filter(|key| !key.is_constant).filter_map(|key| key.of.get(&table));
        let connecting = connecting.map(only_column).chain([only_column(&self.end(condition, table)?.order)]);
        let connecting: BTreeSet<usize> = connecting.map(|column| column.map(|column| first + column)).collect::<Option<_>>()?;
        (connecting == columns).then(|| self.over_rows(table, keys, aggregates, above))
    }

    /// The same query with a group for each row.
    fn over_rows(&self, table: usize, keys: &[Expr], aggregates: &[Aggregate], above: &[&Plan]) -> Running {
        let [row, pair] = [Expr::column(self.columns.len(), Type::Int32), Expr::column(self.columns.len() + 1, Type::Boolean)];
        let pairs = Aggregate::Count(Expr::case(pair.clone(), Expr::constant(1, Type::Int32), Expr::null(Type::Int32)));
        let key = keys.len();
        let count = Expr::column(key + 1 + aggregates.len(), Type::Int64);
        let has_pairs = Expr::compare(Comparison::Gt, count, Expr::constant(0, Type::Int64));
        // A row on its own has no value for any aggregate. Columns of the other tables are null for it, but `CASE`, `coalesce` or a constant could still make something of that.
        let only_of_pairs = |value: &Expr| {
            let is_null_without = !value.column_numbers().is_empty() && value.is_strict();
            if is_null_without { value.clone() } else { Expr::case(pair.clone(), value.clone(), Expr::null(value.ty)) }
        };
        let of_pairs = |aggregate: &Aggregate| if *aggregate == Aggregate::CountRows { pairs.clone() } else { aggregate.map(&only_of_pairs) };
        let groups = Plan::Aggregate {
            input: Box::new(self.rest.source().clone()),
            keys: keys.iter().cloned().chain([row]).collect(),
            sets: vec![],
            aggregates: aggregates.iter().map(of_pairs).chain([pairs.clone()]).collect(),
        };
        // The new key comes before all aggregates.
        let moved = |expr: &Expr| expr.map_columns(&|column| column + (column >= key) as usize);
        let (having, above) = match above {
            [Plan::Filter { predicate, .. }, above @ ..] => (has_pairs.and(moved(predicate)), above),
            above => (has_pairs, above),
        };
        Running { table, rest: groups.filtered(Some(having)).then(above, &moved), key }
    }

    /// Whether the last stage can do that, if everything before it is finished: the rows have to be sorted, all of them different, and
    /// nothing can be left to check.
    pub(crate) fn can_run_on(&self, running: &Running, last: &Stage, finished: &[Finished], left_for_the_end: &[Expr]) -> bool {
        if last.table == running.table {
            return false;
        }
        let stored = find(running.table, finished);
        let is_sorted = stored.order.as_ref().is_some_and(|order| !order.has_ties);
        is_sorted && stored.matches.is_empty() && stored.rows < i32::MAX as usize && left_for_the_end.is_empty()
    }
}

/// The column that this is, maybe with another type.
fn only_column(expr: &Expr) -> Option<usize> {
    match &expr.kind {
        ExprKind::Column(column) => Some(*column),
        ExprKind::Cast(value) => only_column(value),
        _ => None,
    }
}
