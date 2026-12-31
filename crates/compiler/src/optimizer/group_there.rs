//! Lets a table make groups of its own rows, such as one on a server, where sending all of them would take far longer:
//!
//! ```text
//! SELECT kind, count(*), avg(amount) FROM events WHERE day >= '2026-01-01' GROUP BY kind
//!
//! before: each of its rows  →  the filter  →  the groups
//! after:  groups that the table has made: kind, count(*) AS n, sum(amount) AS s, count(amount) AS c
//!         →  SELECT kind, sum(n), sum(s) / sum(c) FROM (that) GROUP BY kind
//! ```
//!
//! The same group can come several times, because a server makes them for one part of its table after the other. So they are grouped once more, and everything after that stays as it is. The table that comes
//! back is one like any other, and nobody else has to know what its rows are.
//!
//! **Nobody looks at the rows again,** so the filter has to mean exactly the same there. All of it has to be [conditions of single columns](all_conditions), and the table has to say that it can check each of
//! them exactly as we would. If either isn't the case, nothing changes.

use super::{Optimization, Planner, group_first::average};
use crate::{
    Aggregate, Expr, ExprKind, Facts, Origin, Plan, Source, Type,
    build::filter::{all_conditions, column},
    front_end::types,
    plan::{columns_of_keys, type_of_missing_keys},
};
use extension::{Grouping, Partial};
use std::{fmt, sync::Arc};

/// Asks a table for groups of its rows.
#[derive(Clone)]
pub struct AskForGroups(Arc<dyn Fn(&Grouping) -> Option<GroupsOfTable> + Send + Sync>);

/// A table that has them, which is one more table of the statement.
pub struct GroupsOfTable {
    /// It has to be the next number after those that there are.
    pub number: usize,
    pub source: Source,
    pub facts: Facts,
}

impl AskForGroups {
    pub fn new(ask: impl Fn(&Grouping) -> Option<GroupsOfTable> + Send + Sync + 'static) -> AskForGroups {
        AskForGroups(Arc::new(ask))
    }
}

impl fmt::Debug for AskForGroups {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("AskForGroups")
    }
}

impl Planner<'_> {
    /// For a query that would run next, because everything about it is known by then. Returns whether its table makes the groups.
    pub(super) fn group_there(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        if self.options.without.contains(&Optimization::GroupingThere) {
            return false;
        }
        let Some((table, before)) = table_of_groups(plan) else { return false };
        let Some(ask) = &self.sources[table].groups else { return false };
        let Some(wanted) = Wanted::new(plan, before) else { return false };
        let Some(GroupsOfTable { number: made, source, facts }) = (ask.0)(&wanted.grouping) else { return false };
        // After these columns, there can be a number for each row.
        assert!(made == self.sources.len() && facts.columns.len() >= wanted.grouping.keys.len() + wanted.grouping.partial.len(), "it's one more table, with a column for all that was asked for");
        let large = wanted.large_columns(before);
        let plan = wanted.plan(plan, Plan::Scan { origin: Origin::Table(made), facts });
        // It's there now, also if nobody reads it.
        self.sources.push(source);
        if !self.set_plan_with_table(number, plan, &|column| large.contains(&column)) {
            return false;
        }
        self.note(|planner| format!("query {number} lets the table make its groups: {}", planner.describe(&planner.program.queries[number].plan)));
        true
    }
}

/// The table of a query, if that's grouped right after it was filtered.
fn table_of_groups(plan: &Plan) -> Option<(usize, &Facts)> {
    let Plan::Scan { origin: Origin::Table(table), facts } = plan.source() else { return None };
    let is_grouped = plan.operators().into_iter().find(|operator| !matches!(operator, Plan::Filter { .. })).is_some_and(|operator| matches!(operator, Plan::Aggregate { .. }));
    is_grouped.then_some((*table, facts))
}

/// What a query asks for.
struct Wanted {
    grouping: Grouping,
    /// What the groups are grouped by.
    keys: Vec<Expr>,
    /// The aggregates of the partial results.
    aggregates: Vec<Aggregate>,
    /// What each aggregate of the query is, given the groups of the groups.
    results: Vec<Expr>,
}

/// The column that something has the same numbers as.
fn plain(value: &Expr, facts: &Facts) -> Option<usize> {
    let number = if let ExprKind::Column(number) = value.kind { number } else { column(value)? };
    let is_same = facts.columns[number].ty.scale() == value.ty.scale() && facts.columns[number].ty.is_float() == value.ty.is_float();
    (is_same && !value.can_fail(&|number| facts.of(number))).then_some(number)
}

/// The place of something in a list, where it's added if it isn't there.
fn place<T: PartialEq>(all: &mut Vec<T>, value: T) -> usize {
    all.iter().position(|other| *other == value).unwrap_or_else(|| {
        all.push(value);
        all.len() - 1
    })
}

impl Wanted {
    /// `None` if something in there isn't about single columns.
    fn new(plan: &Plan, facts: &Facts) -> Option<Wanted> {
        let operators = plan.operators();
        let filters = operators.iter().map_while(|operator| if let Plan::Filter { predicate, .. } = operator { Some(predicate) } else { None });
        let predicate = filters.cloned().reduce(Expr::and);
        let conditions = predicate.map_or(Some(Default::default()), |predicate| all_conditions(&predicate, &|number| facts.of(number)))?;
        let Some(Plan::Aggregate { keys, sets, aggregates, .. }) = operators.iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { unreachable!("it was looked for") };

        // Different values are a part of the keys, because the same one can come from several parts of the table.
        let mut own_keys = vec![];
        let mut key = |value: &Expr| if let ExprKind::Column(number) = value.kind { Some(Expr::column(place(&mut own_keys, number), value.ty)) } else { None };
        let keys = keys.iter().map(|expr| if expr.columns().is_empty() { Some(expr.clone()) } else { key(expr) }).collect::<Option<Vec<Expr>>>()?;
        let distinct = |aggregate: &Aggregate| matches!(aggregate, Aggregate::Distinct(of) if matches!(**of, Aggregate::Count(_) | Aggregate::Sum(_) | Aggregate::Average(_))) || matches!(aggregate, Aggregate::ApproximateCount { .. });
        // A sum with 128 bits is one of [pieces](Expr::pieces) by now.
        let mut key_of = |value: &Expr| Some(value.with_columns(&{
            let key = key(value.whole().unwrap_or(value))?;
            move |_| key.clone()
        }));
        let values = aggregates.iter().map(|aggregate| if distinct(aggregate) { key_of(aggregate.value().expect("it's about something")).map(Some) } else { Some(None) }).collect::<Option<Vec<Option<Expr>>>>()?;

        let (first_partial, first_result) = (own_keys.len(), columns_of_keys(&keys, sets));
        let (mut partial, mut finals) = (vec![], vec![]);
        // Without any keys, there's a result also if there are no groups.
        let can_be_empty = keys.is_empty() || !sets.is_empty();
        let mut results = vec![];
        for (aggregate, value) in aggregates.iter().zip(values) {
            let mut total = |aggregate: Aggregate| {
                let ty = aggregate.ty();
                Expr::column(first_result + place(&mut finals, aggregate), ty)
            };
            let mut of_groups = |wanted: Partial, ty: Type| Expr::column(first_partial + place(&mut partial, wanted), ty);
            let or_zero = |sum: Expr| if can_be_empty { Expr::case(sum.clone().is_null(), Expr::constant(0, Type::Int64), sum) } else { sum };
            // A sum of whole numbers with 64 bits can need more in between.
            let type_of_sum = |number: usize| match facts.columns[number].ty {
                Type::Int64 => Type::Decimal { digits: types::MAX_DIGITS, scale: 0 },
                Type::Decimal { scale, .. } => Type::Decimal { digits: types::MAX_DIGITS, scale },
                _ => Type::Int64,
            };
            results.push(match aggregate {
                aggregate if let Some(value) = value => total(aggregate.map(&|_| value.clone())),
                Aggregate::CountRows => or_zero(total(Aggregate::Sum(of_groups(Partial::Rows, Type::Int64)))),
                Aggregate::Count(value) => or_zero(total(Aggregate::Sum(of_groups(Partial::Count(plain(value, facts)?), Type::Int64)))),
                // The pieces of all partial sums also add up to the total.
                Aggregate::Sum(value) if let Some(Expr { ty, kind: ExprKind::Column(number) }) = value.whole() => {
                    let sum = of_groups(Partial::Sum(*number), *ty);
                    total(Aggregate::Sum(value.with_columns(&|_| sum.clone())))
                }
                Aggregate::Sum(value) if can_be_added(value.ty) => {
                    let number = plain(value, facts)?;
                    let sum = total(Aggregate::Sum(of_groups(Partial::Sum(number), type_of_sum(number))));
                    let ty = aggregate.ty();
                    // Only the total has to fit.
                    if sum.ty == ty { sum } else { sum.cast(ty) }
                }
                Aggregate::Average(value) if can_be_added(value.ty) => {
                    let number = plain(value, facts)?;
                    let sum = of_groups(Partial::Sum(number), type_of_sum(number));
                    let sum = if sum.ty == Type::Int64 { sum.cast(Type::Decimal { digits: types::MAX_DIGITS, scale: 0 }) } else { sum };
                    average(total(Aggregate::Sum(sum)), total(Aggregate::Sum(of_groups(Partial::Count(number), Type::Int64))))
                }
                Aggregate::Min(value) | Aggregate::Max(value) if let ExprKind::Column(number) = value.kind => {
                    let wanted = if let Aggregate::Min(_) = aggregate { Partial::Min(number) } else { Partial::Max(number) };
                    let partial = of_groups(wanted, value.ty);
                    total(aggregate.map(&|_| partial.clone()))
                }
                _ => return None,
            });
        }
        Some(Wanted { grouping: Grouping { conditions, keys: own_keys, partial }, keys, aggregates: finals, results })
    }

    /// Which columns of the groups have [128 bits](crate::large) because the same ones of the table do.
    fn large_columns(&self, of_table: &Facts) -> Vec<usize> {
        let of_partial = self.grouping.partial.iter().map(|partial| if let Partial::Min(number) | Partial::Max(number) | Partial::Sum(number) = partial { Some(*number) } else { None });
        let same = self.grouping.keys.iter().copied().map(Some).chain(of_partial);
        same.enumerate().filter(|(_, number)| number.is_some_and(|number| of_table.columns[number].ty.is_large())).map(|(place, _)| place).collect()
    }

    /// The same query over the groups.
    fn plan(self, before: &Plan, groups: Plan) -> Plan {
        let operators = before.operators();
        let at = operators.iter().position(|operator| matches!(operator, Plan::Aggregate { .. })).expect("it was looked for");
        let (Plan::Aggregate { keys, sets, .. }, above) = (operators[at], &operators[at + 1..]) else { unreachable!("it's this one") };
        let first = columns_of_keys(keys, sets);
        let result = |expr: &Expr| expr.with_columns(&|column| match column.checked_sub(first) {
            Some(number) => self.results[number].clone(),
            None => Expr::column(column, if column < keys.len() { keys[column].ty } else { type_of_missing_keys(keys.len()) }),
        });
        Plan::Aggregate { input: Box::new(groups), keys: self.keys.clone(), sets: sets.clone(), aggregates: self.aggregates.clone() }.then(above, &result)
    }
}

/// Whether a sum of them is exact, whatever the order is.
fn can_be_added(ty: Type) -> bool {
    matches!(ty, Type::Int32 | Type::Int64 | Type::Small(_) | Type::Decimal { .. })
}
