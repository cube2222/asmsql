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
//! The same goes for periods, such as how many sessions were active in each minute:
//!
//! ```text
//! SELECT m.minute, count(*) FROM minutes AS m JOIN sessions AS s ON s.started <= m.minute AND m.minute < s.ended GROUP BY m.minute
//! ```
//!
//! A session counts from the first minute after it has started, and doesn't anymore from the first one after it has ended. So it's added to the one, and subtracted from the other.
//! That works for counts, and for sums and averages of whole numbers and decimals. Sums of floats would get rounding errors, and nothing can be taken out of a maximum.
//!
//! Every row of `v` needs a group for that, even if nothing was added to it. That's why they also come on their own after all pairs, with
//! nulls for all other tables. The groups are numbered by the rows of `v`, and one without any pair up to it isn't in the result, unless it's a `LEFT JOIN`.

use super::{ColumnOf, Joins, Link, LinkKind, find, plan_over};
use crate::{Aggregate, Arithmetic, Comparison, Expr, ExprKind, Facts, Finished, Pipelines, Plan, Result, Stage, Type, build::{End, RunningKey}};
use std::{cell::RefCell, collections::BTreeSet};

/// A query that can run like this.
#[derive(Debug)]
pub struct Running {
    /// The table whose rows are the groups.
    pub table: usize,
    /// Whether rows of the other tables only count from one row of that table to another one. Otherwise, it's from one row on, or up to one.
    pub is_between: bool,
    /// What comes after the joins then. It also needs two more columns: the number of the row in that table, and whether it's a pair. If rows only count
    /// [between two others](Self::is_between), the latter is 1 where a row starts to count, -1 where it doesn't anymore, and 0 for a row on its own.
    pub(crate) rest: Plan,
    /// The position of the first one of these among the keys of the groups.
    pub(crate) key: usize,
}

impl Joins {
    /// Finds out whether a query is like that, and adds the columns that it needs then.
    pub(super) fn with_running(mut self) -> Result<Joins> {
        if let Some(running) = self.running() {
            self.columns.extend([ColumnOf::Row(running.table), if running.is_between { ColumnOf::Sign } else { ColumnOf::Pair }]);
            // It can need more of the other tables, because their columns are null for the rows on their own. For example, `count(t.x)` isn't just the number of rows.
            let mut facts = self.facts(true);
            self.are_missing_for_rows_of(&running, &mut facts);
            let key = RunningKey { key: running.key, descending: false };
            let pipelines = Pipelines::with_running(&plan_over(&running.rest, facts, std::iter::empty()), self.hashing, Some(key))?;
            let is_of_table = |column: &usize| matches!(self.columns.get(*column), Some(ColumnOf::Table(_)));
            self.needed.extend(pipelines.scan.reads().into_iter().filter(is_of_table));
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
        if !sets.is_empty() || !self.outer.is_empty() || !self.late.is_empty() {
            return None;
        }
        let owner = |column: usize| if let ColumnOf::Table(table) = self.columns[column] { Some(table) } else { None };
        let columns: BTreeSet<usize> = keys.iter().map(only_column).collect::<Option<_>>()?;
        let table = owner(*columns.first()?)?;
        let is_own = |column: &usize| owner(*column) == Some(table);
        let values = || aggregates.iter().flat_map(|aggregate| aggregate.exprs());
        let needs_pairs = |aggregate: &Aggregate| aggregate.needs_groups() || aggregate.exprs().iter().any(|value| value.column_numbers().iter().any(is_own));
        if !columns.iter().all(is_own) || aggregates.iter().any(needs_pairs) {
            return None;
        }
        // All inequalities, and whether rows of the table stay if there's no pair with them.
        let (conditions, keeps_all) = match &self.links[..] {
            [] => (&self.others, false),
            [Link { kind: LinkKind::Left, left, rest, .. }] if self.others.is_empty() && left[..] == [table] => {
                // Several rows with null would be the same group. And a value that isn't null without a pair would count there as well.
                let is_nullable = |column: &usize| self.tables[table].facts.of(column - self.tables[table].first).nullable;
                let is_null_without = |value: &Expr| !value.column_numbers().is_empty() && value.is_strict();
                if columns.iter().any(is_nullable) || !values().all(is_null_without) {
                    return None;
                }
                (rest, true)
            }
            _ => return None,
        };
        // Everything that connects its rows with others is a key of the groups. If no two rows have the same there, other columns make no difference.
        let ends: Vec<End> = conditions.iter().filter(|condition| condition.column_numbers().iter().any(is_own)).map(|condition| self.end(condition, table)).collect::<Option<_>>()?;
        let is_smaller = |end: &End| matches!(end.op, Comparison::Lt | Comparison::Le);
        let (order, is_between) = match &ends[..] {
            [end] => (&end.order, false),
            [a, b] if a.order == b.order && is_smaller(a) != is_smaller(b) => (&a.order, true),
            _ => return None,
        };
        let first = self.tables[table].first;
        let connecting = self.keys.iter().filter(|key| !key.is_constant).filter_map(|key| key.of.get(&table));
        let connecting = connecting.map(only_column).chain([only_column(order)]);
        let connecting: BTreeSet<usize> = connecting.map(|column| column.map(|column| first + column)).collect::<Option<_>>()?;
        if !connecting.is_subset(&columns) {
            return None;
        }
        let totals = if is_between { self.totals_between(table, keys.len(), aggregates)? } else { self.totals(keys.len(), aggregates) };
        Some(self.over_rows(table, keys, totals, keeps_all, above))
    }

    /// The same query with a group for each row. If `keeps_all` is set, that's also for those without any pair.
    fn over_rows(&self, table: usize, keys: &[Expr], totals: Totals, keeps_all: bool, above: &[&Plan]) -> Running {
        let Totals { aggregates, results, pairs, is_between } = totals;
        let (count, zero) = (keys.len(), Expr::constant(0, Type::Int64));
        let has_pairs = Expr::compare(Comparison::Gt, pairs, zero);
        // Without a pair, there's still the row itself.
        let result = |(counts_all, of_pairs)| if counts_all && keeps_all { Expr::case(has_pairs.clone(), of_pairs, Expr::constant(1, Type::Int64)) } else { of_pairs };
        let results: Vec<Expr> = results.into_iter().map(result).collect();
        let row = Expr::column(self.columns.len(), Type::Int32);
        let groups = Plan::Aggregate { input: Box::new(self.rest.source().clone()), keys: keys.iter().cloned().chain([row]).collect(), sets: vec![], aggregates };
        let moved = |expr: &Expr| expr.with_columns(&|column| if column < count { Expr::column(column, keys[column].ty) } else { results[column - count].clone() });
        let (having, above) = match above {
            [Plan::Filter { predicate, .. }, above @ ..] => (Some(moved(predicate)), above),
            above => (None, above),
        };
        let having = (!keeps_all).then_some(has_pairs.clone()).into_iter().chain(having).reduce(Expr::and);
        Running { table, is_between, rest: groups.filtered(having).then(above, &moved), key: count }
    }

    /// If rows count from another one on, or up to it. `keys` is how many keys the groups have without the number of the row.
    fn totals(&self, keys: usize, aggregates: &[Aggregate]) -> Totals {
        let pair = Expr::column(self.columns.len() + 1, Type::Boolean);
        let pairs = Aggregate::Count(Expr::case(pair.clone(), Expr::constant(1, Type::Int32), Expr::null(Type::Int32)));
        // A row on its own has no value for any aggregate. Columns of the other tables are null for it, but `CASE`, `coalesce` or a constant could still make something of that.
        let only_of_pairs = |value: &Expr| {
            let is_null_without = !value.column_numbers().is_empty() && value.is_strict();
            if is_null_without { value.clone() } else { Expr::case(pair.clone(), value.clone(), Expr::null(value.ty)) }
        };
        let of_pairs = |aggregate: &Aggregate| if *aggregate == Aggregate::CountRows { pairs.clone() } else { aggregate.map(&only_of_pairs) };
        // The number of the row comes before all of them.
        let column = |(number, aggregate): (usize, &Aggregate)| (*aggregate == Aggregate::CountRows, Expr::column(keys + 1 + number, aggregate.ty()));
        Totals {
            aggregates: aggregates.iter().map(of_pairs).chain([pairs.clone()]).collect(),
            results: aggregates.iter().enumerate().map(column).collect(),
            pairs: Expr::column(keys + 1 + aggregates.len(), Type::Int64),
            is_between: false,
        }
    }

    /// If they count between two others, so that they have to be subtracted again. `None` if that's not possible.
    fn totals_between(&self, table: usize, keys: usize, aggregates: &[Aggregate]) -> Option<Totals> {
        let sign = Expr::column(self.columns.len() + 1, Type::Int32);
        let (facts, int) = (self.facts(false), |number: i64| Expr::constant(number, Type::Int64));
        // A pair has a row of each other table.
        let others = self.tables.iter().enumerate().filter(|(other, _)| *other != table);
        let most_rows = others.fold(1u128, |most, (_, other)| most.saturating_mul(other.facts.most_rows as u128));
        let sums = RefCell::new(vec![Aggregate::Sum(sign.clone())]);
        let sum = |of: Expr| {
            let (sum, mut sums) = (Aggregate::Sum(of), sums.borrow_mut());
            let number = sums.iter().position(|other| *other == sum).unwrap_or(sums.len());
            let column = Expr::column(keys + 1 + number, sum.ty());
            if number == sums.len() {
                sums.push(sum);
            }
            column
        };
        // Only counts rows where the value isn't null.
        let is_present = |value: &Expr, of: Expr| if value.bounds_in(&facts).nullable { Expr::case(value.clone().is_null(), Expr::constant(0, of.ty), of) } else { of };
        let count = |value: &Expr| sum(is_present(value, sign.clone()));
        let result = |aggregate: &Aggregate| match aggregate {
            Aggregate::CountRows => Some(sum(sign.clone())),
            Aggregate::Count(value) => Some(count(value)),
            Aggregate::Sum(value) | Aggregate::Average(value) if aggregate.can_be_subtracted() => {
                let bounds = value.bounds_in(&facts);
                let largest = bounds.min.unsigned_abs().max(bounds.max.unsigned_abs()) as u128;
                let is_average = matches!(aggregate, Aggregate::Average(_));
                // On the way to an average, the sum could be larger than the largest number, but not here.
                if bounds.min == i64::MIN || is_average && largest.checked_mul(most_rows).is_none_or(|most| most > i64::MAX as u128) {
                    return None;
                }
                let zero = Expr::constant(0, value.ty);
                let is = |op| Expr::compare(op, sign.clone(), Expr::constant(0, Type::Int32));
                let negative = Expr::arithmetic(Arithmetic::Subtract, zero.clone(), value.clone(), value.ty);
                let total = sum(is_present(value, Expr::case(is(Comparison::Gt), value.clone(), Expr::case(is(Comparison::Lt), negative, zero))));
                let rows = count(value);
                let result = if is_average {
                    let unit = if let Type::Decimal { scale, .. } = value.ty { 10i64.pow(scale as u32) } else { 1 };
                    let number = Expr { ty: Type::Int64, kind: ExprKind::Cast(Box::new(total)) }.convert(Type::Float64);
                    let units = Expr::float_arithmetic(Arithmetic::Multiply, rows.clone().convert(Type::Float64), int(unit).convert(Type::Float64));
                    Expr::float_arithmetic(Arithmetic::Divide, number, units)
                } else {
                    total
                };
                let null = Expr::null(result.ty);
                Some(Expr::case(Expr::compare(Comparison::Gt, rows, int(0)), result, null))
            }
            _ => None,
        };
        let results = aggregates.iter().map(|aggregate| Some((*aggregate == Aggregate::CountRows, result(aggregate)?))).collect::<Option<_>>()?;
        Some(Totals { results, aggregates: sums.into_inner(), pairs: Expr::column(keys + 1, Type::Int64), is_between: true })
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

/// What the groups of all rows need, and what becomes of that.
struct Totals {
    aggregates: Vec<Aggregate>,
    /// For each aggregate of the query, whether it counts all rows, and what it is, given the columns of the groups.
    results: Vec<(bool, Expr)>,
    /// How many pairs there are.
    pairs: Expr,
    is_between: bool,
}

/// The column that this is, maybe with another type.
fn only_column(expr: &Expr) -> Option<usize> {
    match &expr.kind {
        ExprKind::Column(column) => Some(*column),
        ExprKind::Cast(value) => only_column(value),
        _ => None,
    }
}
