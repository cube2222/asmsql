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
//! join, there's only the first way, and sorting if they are large.
//!
//! Without groups, it's enough to look for the best key first. `min` and `max` can skip most of a file that says how large its values are, and so can the condition:
//!
//! ```text
//! SELECT arg_max(y, x) FROM t
//!
//! query 1: SELECT max(x) FROM t WHERE y IS NOT NULL AND x IS NOT NULL
//! query 0: SELECT arg_max(y, x) FROM t WHERE x = 5.5
//! ```

use super::{Optimization, Planner};
use crate::{Aggregate, BestRow, Bounds, Chosen, Column, Comparison, Expr, ExprKind, Facts, JoinInput, JoinTree, Origin, Plan, Query, SortKey, Type, WindowFunction, WindowValue, build::filter::ranges};

/// How many bits of other values groups keep at most, if they could also be read later. Every value costs something for each row that's better than those before,
/// and when groups are merged. But reading a column again has to go through all of its pages, if most of them have a row that's needed.
const MOST_KEPT: usize = 128;

/// The same if they can't. With larger rows, sorting takes about as long, but less memory: with many groups, every row can be one of its own until they are merged.
const MOST_KEPT_OTHERWISE: usize = 1024;

/// What a text counts as. Its bytes are copied for every row that's better than those before.
const BITS_OF_TEXT: usize = 256;

impl Planner<'_> {
    pub(super) fn find_best_rows(&mut self, number: usize) -> bool {
        let query = &self.program.queries[number];
        let Some(best) = BestOfPartitions::of(&query.plan).filter(|_| query.first_of_each.is_none()) else { return self.find_best_key(number) };
        // It's better to wait for the result of a query, because that can be read again.
        let is_of_query = matches!(best.input.source(), Plan::Scan { origin: Origin::Query(_), .. }) && best.input.is_about_table();
        if is_of_query || self.is_too_large(&best) {
            return false;
        }
        let plan = best.kept_by_groups();
        self.set_plan(number, plan);
        true
    }

    /// The second way, for a query that would run next. Before that, other rules can still filter its table by what it's joined with.
    pub(super) fn read_best_rows_later(&mut self, number: usize) -> bool {
        let query = &self.program.queries[number];
        if self.options.without.contains(&Optimization::BestRows) || !query.plan.queries().is_empty() {
            return false;
        }
        let Some(best) = BestOfPartitions::of(&query.plan).filter(|best| query.first_of_each.is_none() && self.can_read_again(best.input) && self.is_too_large(best)) else { return false };
        let places = Query::new(best.places(), vec!["place".into()]);
        let rows = best.at_places(self.program.queries.len());
        let places = self.add(places);
        self.set_plan(number, rows);
        self.note(|_| format!("query {number} only reads the best rows, at the places that query {places} finds"));
        true
    }

    /// Whether it's probably better if groups don't keep all of the best rows.
    fn is_too_large(&self, best: &BestOfPartitions) -> bool {
        best.bits() > self.options.most_kept.unwrap_or(if self.can_read_again(best.input) { MOST_KEPT } else { MOST_KEPT_OTHERWISE })
    }
}

impl Planner<'_> {
    /// Whether some rows of a table can be read once more, and there are only filters above it.
    fn can_read_again(&self, plan: &Plan) -> bool {
        match plan.source() {
            Plan::Scan { origin: Origin::Table(table), .. } => plan.is_about_table() && !self.sources[*table].is_slow && self.sources[*table].is_repeatable,
            Plan::Scan { origin: Origin::Stored(_), .. } => plan.is_about_table(),
            _ => false,
        }
    }

    /// If there's a single group, and all that it needs is one row.
    fn find_best_key(&mut self, number: usize) -> bool {
        let operators = self.program.queries[number].plan.operators();
        let Some((position, Plan::Aggregate { input, keys, sets, aggregates })) = operators.iter().enumerate().find(|(_, operator)| matches!(operator, Plan::Aggregate { .. })) else { return false };
        let rows: Vec<&BestRow> = aggregates.iter().filter_map(|aggregate| if let Aggregate::Best(best) = aggregate { Some(&**best) } else { None }).collect();
        let (Plan::Scan { origin, facts }, [BestRow { order, .. }, ..]) = (input.source(), &rows[..]) else { return false };
        // Without nulls, more of them are about the same row.
        let when = |row: &BestRow| row.when.as_ref().map(|when| when.simplified(&|number| facts.of(number))).filter(|when| when.kind != ExprKind::Constant(1));
        let is_same = rows.len() == aggregates.len() && rows.iter().all(|row| row.order == *order && when(row) == when(rows[0]));
        let (first, when) = (&order[0], when(rows[0]));
        // Null would be the best key if there's nothing else.
        let is_present = !facts.bounds(&first.expr).nullable || when.iter().flat_map(|when| when.conjuncts()).any(|condition| *condition == first.expr.clone().is_present());
        let is_simple = |expr: &Expr| expr.inputs().iter().all(|input| matches!(input.kind, ExprKind::Column(_)));
        let filter = input.table_filter();
        if !keys.is_empty() || !sets.is_empty() || !is_same || !is_present || !self.can_read_again(input) || !is_simple(&first.expr) || !filter.is_none_or(is_simple) {
            return false;
        }
        let compared = |other: Expr| {
            let compare = if first.expr.ty.is_text() { Expr::compare_texts } else { Expr::compare };
            compare(Comparison::Eq, first.expr.clone().ordered(), other.ordered())
        };
        // Whether that's what it does already.
        let is_known = |condition: &&Expr| match (&condition.kind, compared(Expr::null(first.expr.ty)).kind) {
            (ExprKind::Compare { op: Comparison::Eq, left, right }, ExprKind::Compare { left: key, .. }) => *left == key && right.columns().is_empty(),
            _ => false,
        };
        if filter.is_some_and(|filter| filter.conjuncts().iter().any(is_known)) {
            return false;
        }
        let best = if first.descending { Aggregate::Max(first.expr.clone()) } else { Aggregate::Min(first.expr.clone()) };
        let (ty, count) = (best.ty(), facts.columns.len());
        let best = Plan::Aggregate { input: Box::new((**input).clone().filtered(when.clone())), keys: vec![], sets: vec![], aggregates: vec![best] };
        let best = Query::new(Plan::Project { input: Box::new(best), columns: vec![Expr::column(0, ty)] }, vec!["best".into()]);
        let inputs = [(origin.clone(), facts.clone()), (Origin::Query(self.program.queries.len()), Facts::exact(1, vec![Column::any(ty, true)]))];
        let inputs = inputs.map(|(origin, facts)| JoinInput::Table { origin, facts, keeps_order: false });
        let conditions = filter.into_iter().cloned().chain(when).chain([compared(Expr::column(count, ty))]);
        let rows = Plan::Join { inputs: inputs.into(), tree: JoinTree::Inner { parts: vec![JoinTree::Table(0), JoinTree::Table(1)], on: conditions.reduce(Expr::and) } };
        let plan = rows.then(&operators[position..], &Expr::clone);
        self.add(best);
        self.set_plan(number, plan);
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
