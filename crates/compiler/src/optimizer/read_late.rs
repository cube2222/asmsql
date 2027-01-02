//! Reads most columns only for the rows that a `LIMIT` leaves:
//!
//! ```text
//! SELECT * FROM t WHERE a LIKE '%x%' ORDER BY b LIMIT 10
//!
//! query 1: SELECT the place of the row FROM t WHERE a LIKE '%x%' ORDER BY b LIMIT 10
//! query 0: SELECT * FROM the rows of t at the places in query 1 ORDER BY b
//! ```
//!
//! Otherwise, all columns have to be fetched from the disk or from a server before it's known which rows are needed. Within a file in memory, each of them is only read in the rows that are left
//! anyway, so there it makes no large difference. It needs a table that [can say](Later) how much it has, and where rows can be found again.

use super::{Optimization, Planner};
use crate::{Chosen, Expr, Facts, Origin, Plan, Query, Type};
use std::{collections::BTreeSet, fmt};

/// A table where single rows can be read later.
pub trait Later: fmt::Debug + Send + Sync {
    /// Whether it's probably faster to read these columns only once it's known which rows are needed, if that's so many.
    fn is_worth_it(&self, columns: &BTreeSet<usize>, rows: usize) -> bool;
}

impl Planner<'_> {
    /// For a query that would run next.
    pub(super) fn read_late(&mut self, number: usize) -> bool {
        let Query { plan, first_of_each: None, is_repeated: false, .. } = &self.program.queries[number] else { return false };
        let Plan::Scan { origin: origin @ Origin::Table(table), facts } = plan.source() else { return false };
        let Some(later) = self.sources[*table].later.as_deref().filter(|_| !self.options.without.contains(&Optimization::ReadingLate)) else { return false };
        let operators = plan.operators();
        let (filters, rest) = operators.split_at(operators.iter().take_while(|operator| matches!(operator, Plan::Filter { .. })).count());
        let [sort @ Plan::Sort { first_of_each: None, .. }, limit @ Plan::Limit { rows: Some(rows), offset, .. }, project @ Plan::Project { .. }] = rest else { return false };
        let columns_of = |operators: &[&Plan]| -> BTreeSet<usize> { operators.iter().flat_map(|operator| operator.own_exprs()).flat_map(|expr| expr.column_numbers()).collect() };
        let early = columns_of(&[filters, &[*sort]].concat());
        let late = columns_of(&[project]).difference(&early).copied().collect();
        if !later.is_worth_it(&late, rows.saturating_add(*offset)) {
            return false;
        }
        let all = || Plan::Scan { origin: origin.clone(), facts: facts.clone() };
        let first = all().then(&[filters, &[*sort, *limit]].concat(), &Expr::clone);
        let places = Query::new(Plan::Project { input: Box::new(first), columns: vec![Expr::place()] }, vec!["place".into()]);
        let chosen = Chosen { of: origin.clone(), by: Origin::Query(self.program.queries.len()), places: Facts::unknown([Type::Int64]) };
        let rows = Plan::Scan { origin: Origin::Chosen(Box::new(chosen)), facts: facts.clone() };
        let rows = rows.then(&[*sort, *project], &Expr::clone);
        let places = self.add(places);
        self.set_plan(number, rows);
        self.note(|_| format!("query {number} only reads the first rows, at the places that query {places} finds"));
        true
    }
}
