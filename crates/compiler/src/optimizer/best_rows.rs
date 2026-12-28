//! Finds the best row of each partition by grouping, so that nothing has to be sorted:
//!
//! ```text
//! SELECT k, x, y FROM t QUALIFY row_number() OVER (PARTITION BY k ORDER BY x DESC) = 1
//!
//! few columns:  SELECT k, x and y of the best row by x DESC FROM t GROUP BY k
//!
//! others:       query 1: SELECT the place of the best row by x DESC FROM t GROUP BY k
//!               query 0: SELECT k, x, y FROM the rows of t at the places in query 1
//! ```
//!
//! In the second way, everything but `k` and `x` is only read for the rows of the result. That needs a table where they can be found again. If the rows are from a
//! join, there's only the first way.

use super::Planner;
use crate::{Aggregate, BestRow, Bounds, Chosen, Expr, ExprKind, Facts, Origin, Plan, Query, SortKey, Type, WindowFunction, WindowValue, build::filter::ranges};

/// How many bits of other values groups keep at most, if they could also be read later. Every value costs something for each row that's better than those before,
/// and when groups are merged. But reading a column again has to go through all of its pages, if most of them have a row that's needed.
const MOST_KEPT: usize = 128;

/// What a text counts as. Its bytes are copied for every row that's better than those before.
const BITS_OF_TEXT: usize = 256;

impl Planner<'_> {
    pub(super) fn find_best_rows(&mut self, number: usize) -> bool {
        let query = &self.program.queries[number];
        let Some(best) = BestOfPartitions::of(&query.plan).filter(|_| query.first_of_each.is_none()) else { return false };
        let can_read_again = match best.input.source() {
            // There may only be filters in between.
            Plan::Scan { origin, .. } if best.input.is_about_table() => match origin {
                Origin::Table(table) => !self.sources[*table].is_slow && self.sources[*table].is_repeatable,
                Origin::Stored(_) => true,
                // It's better to wait for its result.
                Origin::Query(_) => return false,
                _ => false,
            },
            _ => false,
        };
        if !can_read_again || best.bits() <= self.options.most_kept.unwrap_or(MOST_KEPT) {
            let plan = best.kept_by_groups();
            self.set_plan(number, plan);
            return true;
        }
        let places = Query::new(best.places(), vec!["place".into()]);
        let columns = best.at_places(self.program.queries.len());
        self.add(places);
        self.set_plan(number, columns);
        true
    }
}

/// A query that only needs the first row of each partition.
struct BestOfPartitions<'a> {
    input: &'a Plan,
    partition: Vec<Expr>,
    order: Vec<SortKey>,
    kept: &'a [Expr],
    /// What comes after the window function. All of it is about the rows that are kept, and then a number that is always 1.
    above: Vec<&'a Plan>,
}

impl<'a> BestOfPartitions<'a> {
    fn of(plan: &'a Plan) -> Option<Self> {
        let operators = plan.operators();
        let at = operators.iter().position(|operator| matches!(operator, Plan::Window { .. }))?;
        let (Plan::Window { input, kept, keys, functions }, above) = (operators[at], &operators[at + 1..]) else { return None };
        let ([WindowFunction { partition: 1.., value: WindowValue::RowNumber, .. }], Some(Plan::Filter { predicate, .. })) = (&functions[..], above.first()) else { return None };
        let (_, most) = *ranges(predicate).get(&kept.len())?;
        if most != 1 {
            return None;
        }
        let (partition, order) = keys.split_at(functions[0].partition);
        // It's the first one in the table if they are the same.
        let place = SortKey { expr: Expr::place(), descending: false, nulls_first: false };
        let order = order[..functions[0].order - partition.len()].iter().cloned().chain([place]).collect();
        Some(BestOfPartitions { input, partition: partition.iter().map(|key| key.expr.clone()).collect(), order, kept, above: above.to_vec() })
    }

    /// The operators after the window function, over a plan that has the best rows. `kept` is what a column that is kept is there.
    fn after(&self, rows: Plan, kept: &dyn Fn(usize) -> Expr) -> Plan {
        let value = |number: usize| if number < self.kept.len() { kept(number) } else { Expr::constant(1, Type::Int64) };
        let any = Bounds { nullable: true, ..Bounds::ANY };
        let change = |expr: &Expr| expr.with_columns(&value);
        let [Plan::Filter { predicate, .. }, above @ ..] = &self.above[..] else { unreachable!("there's a filter") };
        // Now it doesn't have to say anything about the number.
        let predicate = Some(change(predicate).as_filter().simplified(&|_| any)).filter(|predicate| predicate.kind != ExprKind::Constant(1));
        rows.filtered(predicate).then(above, &change)
    }

    fn groups(&self, values: &[Expr]) -> Plan {
        let best = |value: &Expr| Aggregate::Best(Box::new(BestRow { value: value.clone(), order: self.order.clone(), when: None }));
        Plan::Aggregate { input: Box::new(self.input.clone()), keys: self.partition.clone(), sets: vec![], aggregates: values.iter().map(best).collect() }
    }

    /// What has to be kept of a row for each of the columns. What can fail is only calculated once it's certain that the row stays.
    fn values(&self) -> Vec<Expr> {
        let mut values: Vec<Expr> = vec![];
        for expr in self.kept.iter().flat_map(|expr| if expr.is_fallible() { expr.columns() } else { vec![expr] }) {
            if self.key_of(expr).is_none() && !values.contains(expr) {
                values.push(expr.clone());
            }
        }
        values
    }

    /// The number of the key that has the same value. Not for floats, because rows with 0 and -0 are in the same group.
    fn key_of(&self, expr: &Expr) -> Option<usize> {
        self.partition.iter().position(|key| key == expr && !key.ty.is_float())
    }

    /// How large these values are.
    fn bits(&self) -> usize {
        let facts = self.facts();
        let bits = |value: &Expr| {
            if value.ty.is_text() {
                return BITS_OF_TEXT;
            }
            let Bounds { min, max, nullable } = facts.as_ref().map_or(value.ty.limits(), |facts| value.bounds(&|number| facts.of(number)));
            (64 - (max.wrapping_sub(min) as u64).leading_zeros() as usize) + nullable as usize
        };
        // The order is there in any case.
        self.values().iter().filter(|value| self.order.iter().all(|key| key.expr != **value)).map(bits).sum()
    }

    fn facts(&self) -> Option<&Facts> {
        if let Plan::Scan { facts, .. } = self.input.source() { Some(facts) } else { None }
    }

    fn kept_by_groups(&self) -> Plan {
        let values = self.values();
        let of_groups = |expr: &Expr| match self.key_of(expr) {
            Some(key) => Expr::column(key, expr.ty),
            None => Expr::column(self.partition.len() + values.iter().position(|value| value == expr).expect("it's kept"), expr.ty),
        };
        self.after(self.groups(&values), &|number| {
            let expr = &self.kept[number];
            if expr.is_fallible() { expr.replaced(&|part| matches!(part.kind, ExprKind::Column(_)).then(|| of_groups(part))) } else { of_groups(expr) }
        })
    }

    fn places(&self) -> Plan {
        let columns = vec![Expr::column(self.partition.len(), Type::Int64)];
        Plan::Project { input: Box::new(self.groups(&[Expr::place()])), columns }
    }

    /// The rows of the table at the places that a query returns.
    fn at_places(&self, query: usize) -> Plan {
        let Plan::Scan { origin, facts } = self.input.source() else { unreachable!("it can be read again") };
        let places = Chosen { of: origin.clone(), by: Origin::Query(query), places: Facts::unknown([Type::Int64]) };
        let rows = Plan::Scan { origin: Origin::Chosen(Box::new(places)), facts: facts.clone() };
        // Below the window function, there can be columns that are calculated.
        self.after(rows, &|number| self.kept[number].clone())
    }
}
