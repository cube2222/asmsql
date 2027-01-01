//! Runs a query together with the one whose result it reads, so that nothing has to be stored in between.

use super::Planner;
use crate::{Aggregate, Bounds, Expr, ExprKind, Origin, Plan, SortKey, WindowFunction, WindowValue, build::MOST_SORT_KEYS, plan::{are_in_table_order, with_sorted_texts}};

impl Planner<'_> {
    pub(super) fn merge(&mut self, number: usize) -> bool {
        let Plan::Scan { origin: Origin::Query(inner), .. } = *self.program.queries[number].plan.source() else { return false };
        // What several ones read is only calculated once.
        if self.uses(inner) > 1 || self.is_fixed(inner) || self.states[inner].is_separate {
            return false;
        }
        let other = &self.program.queries[inner];
        if other.first_of_each.is_some() || other.is_repeated || other.numbered.is_some() {
            return false;
        }
        let Some(plan) = self.program.queries[number].plan.over(&other.plan, &other.all_columns()) else { return false };
        // Conditions of this one are repeated within text of the other one.
        if plan.exprs().iter().any(|expr| expr.is_too_large()) {
            return false;
        }
        let can_fail = other.can_fail_without_reason;
        self.set_plan(number, plan);
        let query = &mut self.program.queries[number];
        query.can_fail_without_reason = query.can_fail_without_reason.or(can_fail);
        true
    }
}

impl Plan {
    /// The same query, but instead of reading the result of another one, both of them together. `None` if that has to be stored in
    /// between. `columns` are the ones of that result.
    ///
    /// A plan has the form `[Filter] [Aggregate [Filter]]... [Window [Filter] | Sort] [Limit] Project` over its tables, and so does the result.
    pub(super) fn over(&self, inner: &Plan, columns: &[Expr]) -> Option<Plan> {
        let Plan::Project { input, .. } = inner else { unreachable!("the front end picks columns at the end") };
        let of_inner = |expr: &Expr| expr.with_columns(&|number| columns[number].clone());
        let mut below = (**input).clone();
        let mut above = self.operators();
        let only_picks = |operator: &Plan| matches!(operator, Plan::Limit { .. } | Plan::Project { .. });
        let (mut limit, mut sort, mut for_windows) = (None, None, None);
        if let Plan::Limit { offset, rows, .. } = below {
            // Which rows these are is decided before anything else.
            if !above.iter().all(|operator| only_picks(operator)) {
                return None;
            }
            limit = Some((offset, rows));
            below = below.into_input().expect("it's not a table");
        }
        if let Plan::Sort { ref keys, .. } = below {
            let keeps_order = above.iter().all(|operator| only_picks(operator) || matches!(operator, Plan::Filter { .. }));
            // As in PostgreSQL and DuckDB, `array_agg(x)` and others get the values in this order, so the rows have to be stored like that.
            if limit.is_none() && above.iter().any(|operator| matches!(operator, Plan::Aggregate { aggregates, .. } if aggregates.iter().any(Aggregate::needs_order_of_table))) {
                return None;
            }
            // So do window functions without an order of their own, as in `row_number() OVER ()`. For them, it's enough to sort by these keys as well.
            if let Some(Plan::Window { keys: own, functions, .. }) = above.iter().find(|operator| !matches!(operator, Plan::Filter { .. }))
                && are_in_table_order(functions, own.len())
            {
                if own.len() + keys.len() > MOST_SORT_KEYS {
                    return None;
                }
                for_windows = Some(keys.clone());
            }
            sort = (keeps_order || limit.is_some()).then(|| keys.clone());
            below = below.into_input().expect("it's not a table");
        }
        if below.operators().iter().any(|operator| matches!(operator, Plan::Window { .. })) {
            return if limit.is_none() { below.window_with(&above, columns) } else { None };
        }
        // Values that are sorted have to come from a table.
        let sorts_values = |operator: &&Plan| matches!(operator, Plan::Aggregate { aggregates, sets, .. } if with_sorted_texts(aggregates, sets).iter().any(Aggregate::sorts_values));
        if above.iter().any(sorts_values) && below.operators().iter().any(|operator| matches!(operator, Plan::Aggregate { .. })) {
            return None;
        }
        let mut plan = below;
        if let Some(Plan::Filter { predicate, .. }) = above.first() {
            // Some of its columns can be constants, which may decide it.
            let any = Bounds::UNKNOWN;
            let condition = of_inner(predicate).as_filter().simplified(&|_| any);
            plan = if condition.kind == ExprKind::Constant(1) { plan } else { plan.with_condition(condition) };
            above.remove(0);
        }
        if let Some(keys) = sort {
            plan = Plan::Sort { input: Box::new(plan), keys, first_of_each: None };
        }
        if let Some((mut offset, mut rows)) = limit {
            if let Some(Plan::Limit { offset: skipped, rows: most, .. }) = above.first() {
                rows = rows.map(|rows| rows.saturating_sub(*skipped)).into_iter().chain(*most).min();
                offset = offset.saturating_add(*skipped);
                above.remove(0);
            }
            plan = Plan::Limit { input: Box::new(plan), offset, rows };
        }
        let mut plan = plan.then(&above, &of_inner);
        if let Some(keys) = for_windows {
            plan.sort_windows_by(keys);
        }
        Some(plan)
    }

    /// Gives an order to window functions that have none.
    fn sort_windows_by(&mut self, order: Vec<SortKey>) {
        let (keys, functions) = match self {
            Plan::Window { keys, functions, .. } => (keys, functions),
            Plan::Filter { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => return input.sort_windows_by(order),
            _ => unreachable!("there are window functions, and only these things come after them"),
        };
        let partition = keys.len();
        keys.extend(order.into_iter().filter(|key| keys.iter().all(|own| own.expr != key.expr)).collect::<Vec<_>>());
        // A frame is still about the whole partition if nothing else was said, and not only about the rows up to this one.
        let has_no_frame = |function: &&mut WindowFunction| matches!(function.value, WindowValue::RowNumber | WindowValue::Ntile(_) | WindowValue::Before { .. });
        functions.iter_mut().filter(has_no_frame).filter(|function| function.partition == partition).for_each(|function| function.order = keys.len());
    }

    /// Window functions, which may have a filter, together with what comes after them. `columns` are the ones of the query that they are in.
    fn window_with(self, above: &[&Plan], columns: &[Expr]) -> Option<Plan> {
        let of_window = |expr: &Expr| expr.with_columns(&|number| columns[number].clone());
        let (plan, above) = match above {
            [Plan::Filter { predicate, .. }, above @ ..] => (self.with_condition(of_window(predicate)), above),
            above => (self, above),
        };
        let (limit, outputs) = match above {
            [Plan::Project { columns, .. }] => (None, columns),
            [limit @ Plan::Limit { .. }, Plan::Project { columns, .. }] => (Some(limit), columns),
            _ => return None,
        };
        let mut outputs: Vec<Expr> = outputs.iter().map(of_window).collect();
        let (mut condition, window) = match plan {
            Plan::Filter { input, predicate } => (Some(predicate), *input),
            window => (None, window),
        };
        let Plan::Window { input, kept, keys, functions } = window else { unreachable!("it's a window, maybe with a filter") };
        // Whatever isn't about the functions is calculated from their input, because some functions of text need batches of a table for that.
        let mut others: Vec<Expr> = vec![];
        for expr in outputs.iter().chain(&condition) {
            for part in expr.find(|part| part.column_numbers().iter().all(|number| *number < kept.len())) {
                if !part.columns().is_empty() && !others.contains(part) {
                    others.push(part.clone());
                }
            }
        }
        let separate = |expr: &Expr| expr.replaced(&|part| match others.iter().position(|other| other == part) {
            Some(number) => Some(Expr::column(number, part.ty)),
            None => if let ExprKind::Column(number) = part.kind { Some(Expr::column(others.len() + number - kept.len(), part.ty)) } else { None },
        });
        for expr in outputs.iter_mut().chain(&mut condition) {
            *expr = separate(expr);
            if expr.needs_table() {
                return None;
            }
        }
        let kept = others.iter().map(|expr| expr.with_columns(&|number| kept[number].clone())).collect();
        let window = Plan::Window { input, kept, keys, functions }.filtered(condition);
        let input = match limit {
            Some(limit) => window.then(&[limit], &Expr::clone),
            None => window,
        };
        Some(Plan::Project { input: Box::new(input), columns: outputs })
    }
}

#[cfg(test)]
mod tests {
    use crate::optimizer::tests::{program, shape};

    #[test]
    fn queries_are_merged() {
        let root = |sql: &str| {
            let program = program(sql);
            shape(&program, program.root)
        };
        assert_eq!(root("SELECT max(n) FROM (SELECT count(*) AS n FROM a GROUP BY k) AS t"), "Scan Aggregate Aggregate Project");
        assert_eq!(root("SELECT n FROM (SELECT count(*) AS n FROM a GROUP BY k) AS t WHERE n > 5"), "Scan Aggregate Filter Project");
        assert_eq!(root("SELECT x FROM (SELECT x FROM a ORDER BY k LIMIT 10) AS t LIMIT 5"), "Scan Sort Limit Project");
        // Which rows the limit leaves is decided before the filter.
        assert_eq!(root("SELECT x FROM (SELECT x FROM a ORDER BY k LIMIT 10) AS t WHERE x > 5"), "Query Filter Project");
        assert_eq!(root("SELECT max(x) FROM (SELECT x FROM a LIMIT 10) AS t"), "Query Aggregate Project");
        // Both read the same result.
        assert_eq!(root("WITH t AS (SELECT k, count(*) AS n FROM a GROUP BY k) SELECT p.k FROM t AS p JOIN t AS q USING (k)"), "Join Project");
    }
}
