//! Groups and sorts UUIDs as two numbers with 64 bits:
//!
//! ```text
//! SELECT id, count(*) FROM t GROUP BY id ORDER BY id
//!
//! before: groups with the address of an id, which is copied  →  sorted by 8 of its bytes, and then by the others
//! after:  groups with both of its halves                     →  sorted by these  →  they become an id again
//! ```
//!
//! So no hash table and no sort has to look at bytes that are somewhere else. The values of a dictionary can still be [found by their codes](crate::ByCode).
//!
//! That happens right before a query runs, because everything before that, such as a server that makes the groups, only knows the column. Joins still look for the bytes: there,
//! conditions for files and servers come from the keys.

use super::Planner;
use crate::{Expr, ExprKind, Plan, RowFunction, SortKey, TextFunction, Type};

impl Planner<'_> {
    /// Does that for a query that would run next.
    pub(super) fn split_uuids(&mut self, number: usize) -> bool {
        let query = &self.program.queries[number];
        if query.first_of_each.is_some() || query.numbered.is_some() {
            return false;
        }
        let Some(plan) = query.plan.with_halves_as_keys().or_else(|| query.plan.sorted_by_halves()) else { return false };
        self.set_plan(number, plan);
        self.note(|planner| format!("query {number} has halves of UUIDs as its keys: {}", planner.describe(&planner.program.queries[number].plan)));
        true
    }
}

impl Plan {
    fn with_halves_as_keys(&self) -> Option<Plan> {
        let operators = self.operators();
        let is_possible = |operator: &&Plan| matches!(operator, Plan::Aggregate { keys, sets, .. } if sets.is_empty() && keys.iter().any(Expr::has_halves));
        let at = operators.iter().position(is_possible)?;
        let (Plan::Aggregate { input, keys, aggregates, .. }, above) = (operators[at], &operators[at + 1..]) else { unreachable!("it was just found") };
        let (mut new, mut columns) = (vec![], vec![]);
        for key in keys {
            let first = new.len();
            if key.has_halves() {
                new.extend(key.halves());
                columns.push(Expr::of_row(RowFunction::Uuid, vec![Expr::column(first, Type::Int64), Expr::column(first + 1, Type::Int64)]));
            } else {
                new.push(key.clone());
                columns.push(Expr::column(first, key.ty));
            }
        }
        columns.extend(aggregates.iter().enumerate().map(|(number, aggregate)| Expr::column(new.len() + number, aggregate.ty())));
        let groups = Plan::Aggregate { input: input.clone(), keys: new, sets: vec![], aggregates: aggregates.clone() };
        Some(groups.then(above, &|expr| expr.with_columns(&|number| columns[number].clone())))
    }

    /// If all rows are in the result, a column that's also in there stays the key, because its bytes have to come along anyway.
    fn sorted_by_halves(&self) -> Option<Plan> {
        let operators = self.operators();
        let at = operators.iter().position(|operator| matches!(operator, Plan::Sort { .. }))?;
        let (Plan::Sort { input, keys, first_of_each }, above) = (operators[at], &operators[at + 1..]) else { unreachable!("it was just found") };
        let has_limit = above.iter().any(|operator| matches!(operator, Plan::Limit { rows: Some(_), .. }));
        let is_returned = |key: &Expr| above.iter().flat_map(|operator| operator.own_exprs()).any(|expr| !expr.find(|part| part == key).is_empty());
        let splits = |key: &SortKey| key.expr.has_halves() && (has_limit || !is_returned(&key.expr));
        if first_of_each.is_some() || !keys.iter().any(splits) {
            return None;
        }
        let mut new = vec![];
        for key in keys {
            if splits(key) { new.extend(key.expr.halves().into_iter().map(|half| SortKey { expr: half, ..key.clone() })) } else { new.push(key.clone()) }
        }
        let ids: Vec<&Expr> = keys.iter().filter(|key| splits(key)).map(|key| &key.expr).collect();
        Some(Plan::Sort { input: input.clone(), keys: new, first_of_each: None }.then(above, &|expr| expr.with_ids_of_halves(&ids)))
    }
}

impl Expr {
    /// Whether it's a UUID, and not a constant.
    fn has_halves(&self) -> bool {
        self.ty == Type::Uuid && !matches!(self.kind, ExprKind::Text(_) | ExprKind::Null)
    }

    fn halves(&self) -> [Expr; 2] {
        [TextFunction::Prefix(64), TextFunction::SecondHalf].map(|half| Expr::of_text(half, self.clone()))
    }

    /// The same, where these are put together from their halves.
    fn with_ids_of_halves(&self, ids: &[&Expr]) -> Expr {
        if ids.contains(&self) { Expr::of_row(RowFunction::Uuid, self.halves().into()) } else { self.map_parts(|part| part.with_ids_of_halves(ids)) }
    }

    /// Whether it's a UUID that's put together from numbers.
    pub(super) fn is_of_halves(&self) -> bool {
        matches!(self.kind, ExprKind::OfRow { function: RowFunction::Uuid, .. })
    }
}
