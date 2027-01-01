//! Lets a table return only its first rows in some order. A server often has an index for that, and otherwise, it still doesn't have to send all of them:
//!
//! ```text
//! SELECT * FROM orders WHERE status = 'open' ORDER BY placed DESC LIMIT 100
//!         →  SELECT * FROM (at least the first 100 of these rows) WHERE status = 'open' ORDER BY placed DESC LIMIT 100
//! ```
//!
//! The rest of the query stays as it is, so the rows can come in any order, and some more of them don't matter. But if a condition left out some of them here, others would be missing. So the table has to
//! be able to check all conditions [exactly](exactly).

use super::{MadeTable, Optimization, Planner};
use crate::{
    Hints, Origin, Plan, Query,
    build::filter::{column, conjuncts, exactly},
    optimizer::CanHelp,
};
use extension::{Estimate, FirstRows, OrderedBy};

impl Planner<'_> {
    /// For a query that would run next. Returns whether its table finds the first rows.
    pub(super) fn sort_there(&mut self, number: usize) -> bool {
        let Query { plan, first_of_each: None, .. } = &self.program.queries[number] else { return false };
        let Plan::Scan { origin: Origin::Table(table), .. } = plan.source() else { return false };
        let Some(table) = self.sources[*table].helper.as_deref().filter(|_| !self.options.without.contains(&Optimization::SortingThere)) else { return false };
        let Some(MadeTable { number: made, source, facts }) = plan.first_rows(table).and_then(|wanted| table.first_rows(&wanted)) else { return false };
        assert_eq!(made, self.sources.len(), "it's one more table");
        let mut plan = plan.clone();
        for (origin, known) in plan.tables_mut() {
            *origin = Origin::Table(made);
            (known.most_rows, known.estimated_rows) = (known.most_rows.min(facts.most_rows), Estimate(known.estimated_rows.0.min(facts.estimated_rows.0)));
        }
        self.sources.push(source);
        self.set_plan(number, plan);
        self.note(|_| format!("query {number} lets the table find its first rows"));
        true
    }
}

impl Plan {
    /// What a query about a single table needs, if that's only so many of the first rows.
    fn first_rows(&self, table: &dyn CanHelp) -> Option<FirstRows> {
        let Plan::Scan { facts, .. } = self.source() else { return None };
        let input = |number: usize| facts.of(number);
        let mut operators = self.operators().into_iter().peekable();
        let mut conditions = Hints::default();
        while let Some(Plan::Filter { predicate, .. }) = operators.next_if(|operator| matches!(operator, Plan::Filter { .. })) {
            for condition in conjuncts(predicate, &input).concat() {
                conditions.add_conditions(exactly(&condition, &input).filter(|hints| table.is_exact(hints))?);
            }
        }
        let (Some(Plan::Sort { keys, first_of_each: None, .. }), Some(Plan::Limit { offset, rows: Some(rows), .. })) = (operators.next(), operators.next()) else { return None };
        let order = keys.iter().map(|key| Some(OrderedBy { column: column(&key.expr)?, descending: key.descending, nulls_first: key.nulls_first })).collect::<Option<_>>()?;
        Some(FirstRows { conditions, order, rows: offset.checked_add(*rows)? })
    }
}
