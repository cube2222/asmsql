//! Decides whether `approx_count_distinct` is exact.
//!
//! Exact counts group by the value, which is fast enough for a few million rows, and far faster than anything else with many groups. But with 100M different values and
//! without groups, a [`Sketch`](crate::Sketch) only takes about a fifth of the time, and hardly any memory.

use super::Planner;
use crate::{Aggregate, Bounds, Expr, Plan};
use std::collections::HashMap;

/// How many rows there have to be at least.
const SKETCH_FROM: usize = 1 << 23;

/// If there can't be more different values than that, exact groups stay small.
const FEW_VALUES: i128 = 1 << 16;

impl Planner<'_> {
    /// For a query that would run next, because it's known by then how many rows the results of others have.
    pub(super) fn count_with_sketches(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let operators = plan.operators();
        let Some(position) = operators.iter().position(|operator| matches!(operator, Plan::Aggregate { .. })) else { return false };
        let Plan::Aggregate { input, keys, sets, aggregates } = operators[position] else { unreachable!("it's one of these") };
        let is_approximate = |aggregate: &Aggregate| matches!(aggregate, Aggregate::ApproximateCount { is_sketch: false, .. });
        // If something else needs groups, all of them have to be there anyway.
        let others = aggregates.iter().any(|aggregate| aggregate.needs_groups() && !is_approximate(aggregate));
        if !keys.is_empty() || !sets.is_empty() || others || !aggregates.iter().any(is_approximate) || self.rows_read(input) < self.options.sketch_from.unwrap_or(SKETCH_FROM) {
            return false;
        }
        let known = self.known_values(number, &mut HashMap::new());
        let has_many = |of: &Expr| {
            let Bounds { min, max, .. } = input.before_grouping(of.clone()).map_or(of.ty.limits(), |of| of.bounds(&|number| known[number]));
            of.ty.is_text() || max as i128 - min as i128 >= FEW_VALUES
        };
        let mut is_changed = false;
        let decided = aggregates.iter().map(|aggregate| match aggregate {
            Aggregate::ApproximateCount { of, is_sketch: false } if self.options.sketch_from.is_some() || has_many(of) => {
                is_changed = true;
                Aggregate::ApproximateCount { of: of.clone(), is_sketch: true }
            }
            other => other.clone(),
        });
        let decided: Vec<Aggregate> = decided.collect();
        if !is_changed || decided.iter().any(Aggregate::needs_groups) {
            return false;
        }
        let groups = Plan::Aggregate { input: input.clone(), keys: vec![], sets: vec![], aggregates: decided };
        let plan = groups.then(&operators[position + 1..], &Expr::clone);
        self.set_plan(number, plan);
        self.note(|_| format!("query {number} counts different values with a sketch, so that's approximate"));
        true
    }
}
