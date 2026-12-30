//! Decides whether `approx_count_distinct` and `approx_quantile` are exact.
//!
//! Exact counts group by the value, which is fast enough for a few million rows, and far faster than anything else with many groups. But with 100M different values and
//! without groups, a [`Sketch`](crate::Sketch) only takes about a fifth of the time, and hardly any memory. Exact quantiles need all values in memory. Without groups, a random
//! sample of them is enough.

use super::Planner;
use crate::{Aggregate, Bounds, Expr, Plan, Precision};
use std::collections::HashMap;

/// How many rows there have to be at least.
const SKETCH_FROM: usize = 1 << 23;

/// The same for quantiles. Finding them exactly is about as fast as in a sample, but all values are 1 GB by then.
const SAMPLE_FROM: usize = 1 << 27;

/// If there can't be more different values than that, exact groups stay small.
const FEW_VALUES: i128 = 1 << 16;

impl Planner<'_> {
    /// For a query that would run next, because it's known by then how many rows the results of others have.
    pub(super) fn count_with_sketches(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let operators = plan.operators();
        let Some(position) = operators.iter().position(|operator| matches!(operator, Plan::Aggregate { .. })) else { return false };
        let Plan::Aggregate { input, keys, sets, aggregates } = operators[position] else { unreachable!("it's one of these") };
        let open = |aggregate: &Aggregate| match aggregate {
            Aggregate::ApproximateCount { precision, .. } | Aggregate::Ranked { precision, .. } => Some(*precision).filter(|precision| precision.is_open()),
            _ => None,
        };
        // If something else needs groups, all of them have to be there anyway.
        let others = aggregates.iter().any(|aggregate| aggregate.needs_groups() && open(aggregate).is_none());
        if !keys.is_empty() || !sets.is_empty() || others || !aggregates.iter().any(|aggregate| open(aggregate).is_some()) {
            return false;
        }
        let rows = self.rows_read(input);
        let has_enough = |from: usize| rows >= self.options.sketch_from.unwrap_or(from);
        let known = self.known_values(number, &mut HashMap::new());
        let has_many = |of: &Expr| {
            let Bounds { min, max, .. } = input.before_grouping(of.clone()).map_or(of.ty.values(), |of| of.bounds(&|number| known[number]));
            of.ty.is_text() || max as i128 - min as i128 >= FEW_VALUES
        };
        // Counting needs groups for all of them or for none.
        let is_worth_it = |aggregate: &Aggregate| match aggregate {
            Aggregate::ApproximateCount { of, .. } => has_enough(SKETCH_FROM) && (self.options.sketch_from.is_some() || has_many(of)),
            _ => has_enough(SAMPLE_FROM),
        };
        if !aggregates.iter().any(|aggregate| open(aggregate).is_some_and(|precision| precision == Precision::Rough || is_worth_it(aggregate))) {
            return false;
        }
        let precision = Precision::Sketched;
        let decided = aggregates.iter().map(|aggregate| match aggregate {
            Aggregate::ApproximateCount { of, .. } => Aggregate::ApproximateCount { of: of.clone(), precision },
            Aggregate::Ranked { of, rank, .. } => Aggregate::Ranked { of: of.clone(), rank: *rank, precision },
            other => other.clone(),
        });
        let groups = Plan::Aggregate { input: input.clone(), keys: vec![], sets: vec![], aggregates: decided.collect() };
        let plan = groups.then(&operators[position + 1..], &Expr::clone);
        self.set_plan(number, plan);
        self.note(|_| format!("query {number} counts different values with a sketch, and finds quantiles in a sample, so that's approximate"));
        true
    }
}
