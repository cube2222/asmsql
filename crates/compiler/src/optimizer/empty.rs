//! If a table or a result has no rows, nothing has to run that would only be joined with it.

use super::Planner;
use crate::{Constants, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Plan, Type};

impl Planner<'_> {
    /// Doesn't read any table if there won't be any rows.
    pub(super) fn drop_tables(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        if !plan.can_have_rows(&|origin| self.can_have_rows(origin)) && !matches!(plan.source(), Plan::Scan { origin: Origin::Constants(rows), .. } if rows.rows == 0) {
            let (origin, facts) = Constants::nothing(plan.types_of_tables());
            let mut plan = plan.clone();
            *plan.source_mut() = Plan::Scan { origin, facts };
            self.set_plan(number, plan);
            return true;
        }
        false
    }

    /// `false` only if that's certain, also before a query has run.
    fn can_have_rows(&self, origin: &Origin) -> bool {
        let Origin::Query(number) = origin else { return true };
        let plan = &self.program.queries[*number].plan;
        // Without keys, there's a group even if there are no rows.
        let has_row = |operator: &&Plan| matches!(operator, Plan::Aggregate { keys, sets, .. } if keys.is_empty() || sets.iter().any(|set| set.is_empty()));
        plan.operators().iter().any(has_row) || plan.can_have_rows(&|origin| self.can_have_rows(origin))
    }
}

impl Plan {
    /// Of all columns that come from its tables.
    fn types_of_tables(&self) -> Vec<Type> {
        match self.source() {
            Plan::Join { inputs, .. } => inputs.iter().flat_map(JoinInput::types).collect(),
            _ => self.tables().into_iter().flat_map(|(_, facts)| facts.columns.iter().map(|column| column.ty)).collect(),
        }
    }

    /// Whether anything can be left of its tables, given that for each of them.
    fn can_have_rows(&self, of: &dyn Fn(&Origin) -> bool) -> bool {
        match self.source() {
            Plan::Scan { origin, facts } => facts.most_rows > 0 && of(origin) && !self.table_filter().is_some_and(is_never_true),
            Plan::Join { inputs, tree } => {
                let is_there = |input: usize| matches!(&inputs[input], JoinInput::Table { origin, facts, .. } if facts.most_rows > 0 && of(origin));
                tree.can_have_rows(&is_there)
            }
            _ => unreachable!("it starts with tables"),
        }
    }
}

impl JoinTree {
    fn can_have_rows(&self, of: &dyn Fn(usize) -> bool) -> bool {
        let is_possible = |on: &Option<Expr>| !on.as_ref().is_some_and(is_never_true);
        match self {
            JoinTree::Table(input) => of(*input),
            JoinTree::Inner { parts, on } => is_possible(on) && parts.iter().all(|part| part.can_have_rows(of)),
            JoinTree::Other { kind: JoinKind::Full, left, right, .. } => left.can_have_rows(of) || right.can_have_rows(of),
            JoinTree::Other { kind: JoinKind::Semi, left, right, on } => is_possible(on) && left.can_have_rows(of) && right.can_have_rows(of),
            JoinTree::Other { left, .. } => left.can_have_rows(of),
        }
    }
}

fn is_never_true(condition: &Expr) -> bool {
    condition.conjuncts().into_iter().any(|part| matches!(part.kind, ExprKind::Constant(0) | ExprKind::Null))
}
