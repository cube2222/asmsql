//! Lets a table make groups of its own rows, such as one on a server, where sending all of them would take far longer:
//!
//! ```text
//! SELECT date_trunc('month', day) AS month, count(*), sum(price * (1 - discount)) FROM sales WHERE region LIKE '%east' AND day >= '2026-01-01' GROUP BY month
//!
//! before: each of its rows  →  the filter  →  the groups
//! after:  groups that the table has made, only of rows since 2026: day, region, discount, count(*) AS n, sum(price) AS s
//!         →  SELECT date_trunc('month', day), sum(n), sum(s * (1 - discount)) FROM (that) WHERE region LIKE '%east' GROUP BY 1
//! ```
//!
//! **The table doesn't have to calculate anything.** It groups by all columns that a calculation is about, so what's calculated is the same for all rows of a group. That way, any function works, and nobody
//! needs to know whether it means the same there. Timestamps are rounded down to [what a calculation needs](Expr::rounding_of), such as the day for a month. Only a column with too many different values for that is added up there, or its smallest or largest value is looked for.
//!
//! The same group can come several times, because a server makes them for one part of its table after the other. So they are grouped once more, and everything after that stays as it is. The table that comes
//! back is one like any other, and nobody else has to know what its rows are.
//!
//! **Nobody looks at the rows again,** so a condition that the table checks has to mean exactly the same there. It has to be one [of single columns](exactly), and the table has to say that it can check it
//! exactly as we would. For all others, their columns are keys as well, and the groups are filtered.
//!
//! **Which column is added up?** For `sum(price * (1 - discount))`, it could be either of both, and the other one is a key. It's the one with the most different values, because that leaves the fewest groups.
//! If there are still too many, the table says no, and sends its rows as before.
//!
//! A sum times something can need more bits than the values of a single row. If something fails because of that, the query runs again without these groups.

use super::{
    Optimization, Planner,
    group_first::{Before, average},
};
use crate::{
    Aggregate, Arithmetic, Comparison, Expr, ExprKind, Facts, Hints, Origin, Plan, Source, Type,
    build::filter::{conjuncts, exactly, hints_of},
    front_end::types,
    plan::{columns_of_keys, type_of_missing_keys},
};
use extension::{Grouping, Key, Partial};
use std::fmt;

/// A table that can make groups of its rows.
pub trait MakesGroups: fmt::Debug + Send + Sync {
    /// See [`different`](extension::Table::different).
    fn different(&self, column: usize) -> Option<f64>;
    /// See [`is_exact`](extension::Table::is_exact).
    fn is_exact(&self, conditions: &Hints) -> bool;
    /// See [`grouped`](extension::Table::grouped).
    fn grouped(&self, wanted: &Grouping) -> Option<GroupsOfTable>;
}

/// The groups of a table, which are one more table of the statement.
pub struct GroupsOfTable {
    /// It has to be the next number after those that there are.
    pub number: usize,
    pub source: Source,
    pub facts: Facts,
}

impl Planner<'_> {
    /// For a query that would run next, because everything about it is known by then. Returns whether its table makes the groups.
    pub(super) fn group_there(&mut self, number: usize) -> bool {
        if self.options.without.contains(&Optimization::GroupingThere) || self.states[number].has_failed_groups {
            return false;
        }
        let before = &self.program.queries[number].plan;
        let Some((table, facts)) = table_of_groups(before) else { return false };
        let Some(table) = &self.sources[table].groups else { return false };
        let Some(wanted) = Wanted::new(before, facts, &**table) else { return false };
        let Some(GroupsOfTable { number: made, source, facts: of_groups }) = table.grouped(&wanted.grouping) else { return false };
        // After these columns, there can be a number for each row.
        assert!(made == self.sources.len() && of_groups.columns.len() >= wanted.grouping.keys.len() + wanted.grouping.partial.len(), "it's one more table, with a column for all that was asked for");
        let (before, large) = (before.clone(), wanted.large_columns(facts));
        let plan = wanted.plan(&before, Plan::Scan { origin: Origin::Table(made), facts: of_groups });
        // It's there now, also if nobody reads it.
        self.sources.push(source);
        if !self.set_plan_with_table(number, plan, &|column| large.contains(&column)) {
            return false;
        }
        let query = &self.program.queries[number];
        let before = Before::new(before.with_large_columns_of(&query.plan), query.outputs.clone());
        self.states[number].before_groups.get_or_insert(before);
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

/// What a query asks for, and how it goes on with that.
struct Wanted {
    grouping: Grouping,
    /// What still has to be checked, now for each group.
    filter: Option<Expr>,
    /// What the groups are grouped by.
    keys: Vec<Expr>,
    aggregates: Vec<Aggregate>,
    /// What each aggregate of the query is, given these.
    results: Vec<Expr>,
}

impl Wanted {
    /// `None` if something needs all of the rows.
    fn new(plan: &Plan, facts: &Facts, table: &dyn MakesGroups) -> Option<Wanted> {
        let operators = plan.operators();
        let filters = operators.iter().map_while(|operator| if let Plan::Filter { predicate, .. } = operator { Some(predicate) } else { None });
        let input = |number: usize| facts.of(number);
        let (mut conditions, mut left) = (Hints::default(), vec![]);
        for condition in filters.cloned().reduce(Expr::and).map_or(vec![], |predicate| conjuncts(&predicate, &input).concat()) {
            match exactly(&condition, &input).filter(|hints| table.is_exact(hints)) {
                Some(hints) => conditions.add_conditions(hints),
                None => left.push(condition),
            }
        }
        let mut groups = Groups { facts, table, keys: vec![], partial: vec![], totals: vec![], first_total: 0, has_constants: false };
        loop {
            let before = groups.keys.clone();
            let (filter, keys, results) = groups.rewritten(&left, plan)?;
            if groups.keys == before {
                // The table can still leave out rows that certainly don't match.
                let grouping = Grouping { conditions, hints: hints_of(&left, &input), keys: groups.keys, partial: groups.partial };
                return Some(Wanted { grouping, filter, keys, aggregates: groups.totals, results });
            }
            // More columns are keys than before. So all others have another number, and some of them may not be needed anymore.
            groups.partial.clear();
            groups.totals.clear();
        }
    }

    /// Which columns of the groups have [128 bits](crate::large) because the same ones of the table do.
    fn large_columns(&self, of_table: &Facts) -> Vec<usize> {
        let of_partial = self.grouping.partial.iter().map(|partial| if let Partial::Min(number) | Partial::Max(number) | Partial::Sum(number) = partial { Some(*number) } else { None });
        let same = self.grouping.keys.iter().map(|key| Some(key.column)).chain(of_partial);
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
        let input = match self.filter.clone() {
            Some(predicate) => Plan::Filter { input: Box::new(groups), predicate },
            None => groups,
        };
        Plan::Aggregate { input: Box::new(input), keys: self.keys.clone(), sets: sets.clone(), aggregates: self.aggregates.clone() }.then(above, &result)
    }
}

/// The groups of a table while it's decided what they need.
struct Groups<'a> {
    facts: &'a Facts,
    table: &'a dyn MakesGroups,
    /// What the table groups by. In here, that's what is known, because it's the same for all rows of a group.
    keys: Vec<Key>,
    partial: Vec<Partial>,
    /// What's calculated from all of them. The columns of these start with this number.
    totals: Vec<Aggregate>,
    first_total: usize,
    /// Whether that includes something constant, as in `sum(5)`. Without any keys, there's also a group for no rows, and nothing may be added up for it then.
    has_constants: bool,
}

/// In how many rows of a group something counts.
#[derive(Clone, Copy)]
enum Times {
    Rows,
    /// Where this column isn't null.
    Values(usize),
}

/// The place of something in a list, where it's added if it isn't there.
fn place<T: PartialEq>(all: &mut Vec<T>, value: T) -> usize {
    all.iter().position(|other| *other == value).unwrap_or_else(|| {
        all.push(value);
        all.len() - 1
    })
}

/// Whether a sum of them is exact, whatever the order is.
fn can_be_added(ty: Type) -> bool {
    matches!(ty, Type::Int32 | Type::Int64 | Type::Small(_) | Type::Decimal { .. })
}

const fn decimal(scale: u8) -> Type {
    Type::Decimal { digits: types::MAX_DIGITS, scale }
}

/// The same number as a decimal, which can have more digits. That's what a sum needs for calculating with it.
fn as_decimal(number: Expr) -> Expr {
    let ty = decimal(number.ty.scale());
    if number.ty == ty { number } else { types::converted(number, ty) }
}

impl Groups<'_> {
    /// The filter, the keys and the aggregates of the query, all of them about the groups.
    fn rewritten(&mut self, left: &[Expr], plan: &Plan) -> Option<(Option<Expr>, Vec<Expr>, Vec<Expr>)> {
        let Some(Plan::Aggregate { keys, sets, aggregates, .. }) = plan.operators().into_iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { unreachable!("it was looked for") };
        self.first_total = columns_of_keys(keys, sets);
        let of_query = keys.iter().map(|key| self.known(key)).collect::<Option<Vec<Expr>>>()?;
        let filter = left.iter().map(|condition| self.known(condition)).collect::<Option<Vec<Expr>>>()?.into_iter().reduce(Expr::and);
        // Without any keys, there's a result also if there are no groups.
        let can_be_empty = keys.is_empty() || !sets.is_empty();
        let results = aggregates.iter().map(|aggregate| self.aggregate(aggregate, can_be_empty)).collect::<Option<Vec<Expr>>>()?;
        let has_rows = (self.keys.is_empty() && self.has_constants).then(|| Expr::compare(Comparison::Ne, self.times(Times::Rows), Expr::constant(0, Type::Int64)));
        Some((filter.into_iter().chain(has_rows).reduce(Expr::and), of_query, results))
    }

    /// Something that's calculated once for each group. All of its columns become keys.
    fn known(&mut self, value: &Expr) -> Option<Expr> {
        if !value.find(|part| matches!(part.kind, ExprKind::Place | ExprKind::Unknown)).is_empty() {
            return None;
        }
        let columns = value.column_numbers();
        self.has_constants |= columns.is_empty();
        for column in columns {
            let rounding = value.rounding_of(column);
            match self.keys.iter_mut().find(|key| key.column == column) {
                // It may be needed in more detail than before.
                Some(key) => key.rounding = key.rounding.zip(rounding).map(|(before, needed)| before.and(needed)),
                None => self.keys.push(Key { column, rounding }),
            }
        }
        Some(value.map_columns(&|column| self.keys.iter().position(|key| key.column == column).expect("it's one of them")))
    }

    fn is_known(&self, value: &Expr) -> bool {
        self.unknown_columns(value).is_empty()
    }

    fn unknown_columns(&self, value: &Expr) -> Vec<usize> {
        let is_known = |column: &usize| {
            let Some(key) = self.keys.iter().find(|key| key.column == *column) else { return false };
            let Some(has) = key.rounding else { return true };
            value.rounding_of(*column).is_some_and(|needed| has.and(needed) == has)
        };
        value.column_numbers().into_iter().filter(|column| !is_known(column)).collect()
    }

    /// How many different values its largest column has, among those that aren't known.
    fn different(&self, value: &Expr) -> f64 {
        self.unknown_columns(value).into_iter().map(|column| self.table.different(column).unwrap_or(f64::INFINITY)).fold(0.0, f64::max)
    }

    /// Whether it's only null where one of its columns is.
    fn is_strict(&self, value: &Expr) -> bool {
        value.is_strict_for(&|column| self.facts.of(column))
    }

    fn partial(&mut self, wanted: Partial, ty: Type) -> Expr {
        Expr::column(self.keys.len() + place(&mut self.partial, wanted), ty)
    }

    fn total(&mut self, aggregate: Aggregate) -> Expr {
        let ty = aggregate.ty();
        Expr::column(self.first_total + place(&mut self.totals, aggregate), ty)
    }

    fn times(&mut self, times: Times) -> Expr {
        let partial = match times {
            Times::Rows => Partial::Rows,
            Times::Values(column) => Partial::Count(column),
        };
        self.partial(partial, Type::Int64)
    }

    /// What an aggregate of the query becomes. `None` if it needs all of the rows.
    fn aggregate(&mut self, aggregate: &Aggregate, can_be_empty: bool) -> Option<Expr> {
        let or_zero = |sum: Expr| if can_be_empty { Expr::case(sum.clone().is_null(), Expr::constant(0, Type::Int64), sum) } else { sum };
        Some(match aggregate {
            Aggregate::CountRows => {
                let rows = self.times(Times::Rows);
                or_zero(self.total(Aggregate::Sum(rows)))
            }
            Aggregate::Count(value) => {
                let count = self.count(value)?;
                or_zero(self.total(Aggregate::Sum(count)))
            }
            // A sum with 128 bits is one of [pieces](Expr::pieces) by now. Those of all partial sums also add up to the total.
            Aggregate::Sum(value) if let Some(Expr { ty, kind: ExprKind::Column(number) }) = value.whole() && !self.is_known(value) => {
                let sum = self.partial(Partial::Sum(*number), *ty);
                self.total(Aggregate::Sum(value.with_columns(&|_| sum.clone())))
            }
            Aggregate::Sum(value) => {
                let sum = self.sum(value, Times::Rows)?;
                let (total, ty) = (self.total(Aggregate::Sum(sum)), aggregate.ty());
                // Only the total has to fit.
                if total.ty == ty { total } else { total.cast(ty) }
            }
            Aggregate::Average(value) => {
                let (sum, count) = (as_decimal(self.sum(value, Times::Rows)?), self.count(value)?);
                average(self.total(Aggregate::Sum(sum)), self.total(Aggregate::Sum(count)))
            }
            Aggregate::Min(value) | Aggregate::Max(value) => {
                let value = self.extreme(value, matches!(aggregate, Aggregate::Min(_)))?;
                self.total(aggregate.map(&|_| value.clone()))
            }
            // How often a value comes makes no difference for these.
            aggregate if !aggregate.counts_rows() && !aggregate.depends_on_order() => {
                let known: Vec<(&Expr, Expr)> = aggregate.exprs().into_iter().map(|expr| Some((expr, self.known(expr)?))).collect::<Option<_>>()?;
                let of_groups = aggregate.map(&|expr| known.iter().find(|(before, _)| *before == expr).expect("it's one of these").1.clone());
                self.total(of_groups)
            }
            _ => return None,
        })
    }

    /// The sum of a value over all rows of a group, and null if it's null in all of them. What's the same in all rows counts so many times.
    fn sum(&mut self, value: &Expr, times: Times) -> Option<Expr> {
        if self.is_known(value) || !can_be_added(value.ty) {
            return self.sum_of_known(value, times);
        }
        match &value.kind {
            ExprKind::Column(number) => {
                // A sum of whole numbers with 64 bits can need more in between.
                let ty = match self.facts.columns[*number].ty {
                    Type::Int64 => decimal(0),
                    Type::Decimal { scale, .. } => decimal(scale),
                    _ => Type::Int64,
                };
                Some(self.partial(Partial::Sum(*number), ty))
            }
            ExprKind::Cast(of) if of.ty.scale() == value.ty.scale() && can_be_added(of.ty) => self.sum(of, times),
            ExprKind::Case { condition, then, otherwise } => {
                let condition = self.known(condition)?;
                let [then, otherwise] = [as_decimal(self.sum(then, times)?), as_decimal(self.sum(otherwise, times)?)];
                Some(Expr::case(condition, then, otherwise))
            }
            // One side has to be the same in all rows.
            ExprKind::Arithmetic { op: Arithmetic::Multiply, left, right } => {
                let (unknown, factor) = if self.different(left) >= self.different(right) { (left, right) } else { (right, left) };
                let factor = self.known(factor)?;
                Some(types::calculation(Arithmetic::Multiply, as_decimal(self.sum(unknown, times)?), factor, decimal(value.ty.scale())))
            }
            ExprKind::Arithmetic { op: op @ (Arithmetic::Add | Arithmetic::Subtract), left, right } => {
                let Some(times) = self.times_of(value, times) else { return self.sum_of_known(value, times) };
                let [left, right] = [as_decimal(self.sum(left, times)?), as_decimal(self.sum(right, times)?)];
                Some(types::calculation(*op, left, right, decimal(value.ty.scale())))
            }
            _ => self.sum_of_known(value, times),
        }
    }

    fn sum_of_known(&mut self, value: &Expr, times: Times) -> Option<Expr> {
        // Of floats, a product has other last digits than a sum.
        if !can_be_added(value.ty) {
            return None;
        }
        let scale = value.ty.scale();
        let value = self.known(value)?;
        if value.kind == ExprKind::Constant(0) {
            return Some(Expr::constant(0, decimal(scale)));
        }
        let times = self.times(times);
        Some(if value.kind == ExprKind::Constant(1) && scale == 0 { times } else { types::calculation(Arithmetic::Multiply, as_decimal(value), times, decimal(scale)) })
    }

    /// In how many rows a sum of several things isn't null. `None` if that can't be said for all of them together, because each could be null in other rows.
    fn times_of(&self, value: &Expr, times: Times) -> Option<Times> {
        let unknown = self.unknown_columns(value);
        match (unknown.iter().any(|column| self.facts.of(*column).nullable), &unknown[..]) {
            (false, _) => Some(times),
            (true, [column]) if self.is_strict(value) => Some(Times::Values(*column)),
            _ => None,
        }
    }

    /// In how many rows of a group a value isn't null.
    fn count(&mut self, value: &Expr) -> Option<Expr> {
        let zero = || Expr::constant(0, Type::Int64);
        match &value.kind {
            ExprKind::Null => return Some(zero()),
            _ if !value.bounds(&|column| self.facts.of(column)).nullable => return Some(self.times(Times::Rows)),
            ExprKind::Case { condition, then, otherwise } if !self.is_known(value) => {
                let condition = self.known(condition)?;
                return Some(Expr::case(condition, self.count(then)?, self.count(otherwise)?));
            }
            _ => {}
        }
        // The known columns are null in all rows of a group, or in none.
        match self.times_of(value, Times::Rows) {
            Some(times) if self.is_strict(value) => {
                let unknown = self.unknown_columns(value);
                let columns = value.column_numbers().into_iter().filter(|column| !unknown.contains(column) && self.facts.of(*column).nullable);
                let are_null: Vec<Expr> = columns.map(|column| Expr::column(column, self.facts.columns[column].ty).is_null()).collect();
                let times = self.times(times);
                are_null.iter().try_fold(times, |times, is_null| Some(Expr::case(self.known(is_null)?, zero(), times)))
            }
            _ => {
                let value = self.known(value)?;
                Some(Expr::case(value.is_null(), zero(), self.times(Times::Rows)))
            }
        }
    }

    /// The smallest or the largest value of a group.
    fn extreme(&mut self, value: &Expr, is_min: bool) -> Option<Expr> {
        match &value.kind {
            _ if self.is_known(value) => self.known(value),
            ExprKind::Column(number) => Some(self.partial(if is_min { Partial::Min(*number) } else { Partial::Max(*number) }, value.ty)),
            ExprKind::Case { condition, then, otherwise } => {
                let condition = self.known(condition)?;
                Some(Expr::case(condition, self.extreme(then, is_min)?, self.extreme(otherwise, is_min)?))
            }
            _ => self.known(value),
        }
    }
}
