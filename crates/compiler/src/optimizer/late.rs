//! Calculates what can fail only for the rows of the result:
//!
//! ```text
//! SELECT 'a' || (x + 1) FROM t ORDER BY y LIMIT 10
//!
//! before: the texts of all rows  →  sorted by y  →  the first 10
//! after:  x of all rows  →  sorted by y  →  the first 10  →  their texts
//! ```
//!
//! An error in a row that isn't in the result doesn't count. Numbers are calculated after sorting in any case, but text that's [made](Expr::is_made) is like a
//! column of the table, so it's there before that. If it can fail, it gets a query of its own here, over the rows that are left.
//!
//! That happens right before a query runs. Then all rules had their chance to change it, and it's known which calculations can fail.

use super::Planner;
use crate::{Aggregate, Bounds, Column, Expr, ExprKind, Facts, Origin, Plan, Query, Type, plan::type_of_missing_keys};

impl Planner<'_> {
    /// Does that for a query that would run next.
    pub(super) fn calculate_late(&mut self, number: usize) -> bool {
        let query = &self.program.queries[number];
        if !query.plan.queries().is_empty() || query.is_repeated {
            return false;
        }
        let carried = query.first_of_each.map(|first| first.columns);
        let Some((rows, columns)) = query.plan.with_late_columns(carried) else { return false };
        let first_of_each = self.program.queries[number].first_of_each.take();
        let names = (0..Query::new(rows.clone(), vec![]).columns().len()).map(|number| number.to_string()).collect();
        let rows = Query { first_of_each, ..Query::new(rows, names) };
        let facts = Facts::unknown(rows.types());
        let rows = self.add(rows);
        // Otherwise, both would run together again.
        self.states[rows].is_separate = true;
        self.set_plan(number, Plan::Project { input: Box::new(Plan::Scan { origin: Origin::Query(rows), facts }), columns });
        self.note(|planner| format!("query {number} calculates what can fail after query {rows}, only for the rows that are left: {}", planner.describe(&planner.program.queries[number].plan)));
        true
    }
}

impl Plan {
    /// Splits off what can fail too early. Returns the plan for the rows that are left, and what the columns are over its result. `None` if there's nothing like
    /// that, or if all rows are needed. If only the first rows of each group are, `carried` is how many of the last columns say which group a row belongs to.
    fn with_late_columns(&self, carried: Option<usize>) -> Option<(Plan, Vec<Expr>)> {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        if !columns.iter().chain(self.kept_by_windows()).any(Expr::repeats_conditions) {
            return None;
        }
        let (has_limit, below) = if let Plan::Limit { input: below, .. } = &**input { (true, &**below) } else { (carried.is_some(), &**input) };
        match below {
            Plan::Sort { keys, .. } if has_limit => {
                let keys: Vec<&Expr> = keys.iter().map(|key| &key.expr).collect();
                input.split_columns(columns, carried.unwrap_or(0), &keys)
            }
            Plan::Filter { input: window, .. } if matches!(**window, Plan::Window { .. }) => input.split_window(columns),
            Plan::Window { .. } if has_limit => input.split_window(columns),
            // Without an order, the first rows don't need any after them.
            _ => None,
        }
    }

    fn kept_by_windows(&self) -> &[Expr] {
        match self {
            Plan::Window { kept, .. } => kept,
            _ => self.input().map_or(&[], Plan::kept_by_windows),
        }
    }

    /// The same for these columns over the plan. What's in `known` is calculated before in any case.
    fn split_columns(&self, columns: &[Expr], carried: usize, known: &[&Expr]) -> Option<(Plan, Vec<Expr>)> {
        let (_, bounds) = self.known();
        let (own, last) = columns.split_at(columns.len() - carried);
        if !own.iter().any(|column| column.fails_early(known, &bounds)) {
            return None;
        }
        let mut needed: Vec<Expr> = vec![];
        for column in own {
            let parts = if column.fails_early(known, &bounds) { column.find(|part| known.contains(&part) || matches!(part.kind, ExprKind::Column(_))) } else { vec![column] };
            for part in parts {
                if !needed.contains(part) {
                    needed.push(part.clone());
                }
            }
        }
        needed.extend(last.iter().cloned());
        if needed.is_empty() {
            // Then only the number of rows matters, but a row can't be empty.
            needed.push(Expr::constant(1, Type::Int32));
        }
        let columns = columns.iter().map(|column| column.in_terms_of(&needed).expect("everything that it needs is there")).collect();
        Some((Plan::Project { input: Box::new(self.clone()), columns: needed }, columns))
    }

    /// The same for window functions, maybe with a filter and a limit. What they keep is calculated before them, so they keep the columns for it instead.
    fn split_window(&self, columns: &[Expr]) -> Option<(Plan, Vec<Expr>)> {
        let operators = self.operators();
        let at = operators.iter().position(|operator| matches!(operator, Plan::Window { .. })).expect("there's a window");
        let (Plan::Window { input, kept, keys, functions }, above) = (operators[at], &operators[at + 1..]) else { unreachable!("that's the window") };
        let (_, bounds) = input.known();
        let known: Vec<&Expr> = keys.iter().map(|key| &key.expr).chain(functions.iter().flat_map(|function| function.exprs())).collect();
        let is_filtered = |number: usize| above.iter().flat_map(|operator| operator.own_exprs()).any(|expr| expr.column_numbers().contains(&number));
        let (late, simple): (Vec<usize>, Vec<usize>) = (0..kept.len()).partition(|number| kept[*number].fails_early(&known, &bounds) && !is_filtered(*number));
        if late.is_empty() {
            return None;
        }
        let mut new: Vec<Expr> = simple.into_iter().map(|number| kept[number].clone()).collect();
        for column in late.into_iter().flat_map(|number| kept[number].columns()) {
            if !new.contains(column) {
                new.push(column.clone());
            }
        }
        let change = |expr: &Expr| expr.with_columns(&|number| match number.checked_sub(kept.len()) {
            Some(function) => Expr::column(new.len() + function, functions[function].ty()),
            None => kept[number].in_terms_of(&new).expect("everything that it needs is there"),
        });
        let window = Plan::Window { input: input.clone(), kept: new.clone(), keys: keys.clone(), functions: functions.clone() };
        window.then(above, &change).split_columns(&columns.iter().map(change).collect::<Vec<_>>(), 0, &[])
    }

    /// How many rows it can have at most, and what's known about its columns before it runs.
    fn known(&self) -> (usize, Vec<Bounds>) {
        let of = |below: &[Bounds], expr: &Expr| expr.clone().ordered().bounds(&|number| below[number]);
        let any = |ty: Type| Column::any(ty, true).bounds;
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => {
                // With an outer join, a row can also have none of a table.
                let rows = self.tables().iter().fold(1, |rows: usize, (_, facts)| rows.saturating_mul(facts.most_rows.saturating_add(1)));
                (rows.min(i64::MAX as usize), self.bounds_of_tables())
            }
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let (rows, below) = input.known();
                let aggregate = |aggregate: &Aggregate| match aggregate {
                    Aggregate::Min(value) | Aggregate::Max(value) => of(&below, value),
                    count if count.is_count() => Bounds::new(0, rows as i64),
                    other => any(other.ty()),
                };
                let missing = (!sets.is_empty()).then(|| any(type_of_missing_keys(keys.len())));
                (rows, keys.iter().map(|key| of(&below, key)).chain(missing).chain(aggregates.iter().map(aggregate)).collect())
            }
            Plan::Window { input, kept, functions, .. } => {
                let (rows, below) = input.known();
                (rows, kept.iter().map(|expr| of(&below, expr)).chain(functions.iter().map(|function| any(function.ty()))).collect())
            }
            Plan::Filter { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } => input.known(),
            Plan::Project { .. } => unreachable!("nothing comes after it"),
        }
    }
}

impl Expr {
    /// Whether some of it is text that's made before it's known which rows are left, although that can fail. It doesn't count if that has to be there anyway.
    fn fails_early(&self, known: &[&Expr], bounds: &[Bounds]) -> bool {
        !known.contains(&self) && if self.is_made() { self.is_fallible() && self.can_fail(&|number| bounds[number]) } else { self.parts().into_iter().any(|part| part.fails_early(known, bounds)) }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Source, optimizer::tests::parts};

    #[test]
    fn what_can_fail_comes_after_the_limit() {
        let parts = |sql: &str| parts(sql, Source::default());
        assert_eq!(parts("SELECT 'a' || (x + 1) FROM a ORDER BY k LIMIT 10"), ["Scan Sort Limit Project", "Stored Project"]);
        assert_eq!(parts("SELECT x FROM a QUALIFY row_number() OVER (ORDER BY k) = 1"), ["Scan Window Filter Project"]);
        assert_eq!(parts("SELECT 'a' || (x + 1) FROM a QUALIFY row_number() OVER (ORDER BY k) = 1"), ["Scan Window Filter Project", "Stored Project"]);
        // These can't fail, or are calculated after sorting in any case.
        assert_eq!(parts("SELECT 'a' || x FROM a ORDER BY k LIMIT 10"), ["Scan Sort Limit Project"]);
        assert_eq!(parts("SELECT x + 1 FROM a ORDER BY k LIMIT 10"), ["Scan Sort Limit Project"]);
        assert_eq!(parts("SELECT k, 'a' || (count(*) + 1) FROM a GROUP BY k ORDER BY k LIMIT 10"), ["Scan Aggregate Sort Limit Project"]);
        // All rows need them.
        assert_eq!(parts("SELECT 'a' || (x + 1) FROM a ORDER BY k"), ["Scan Sort Project"]);
        assert_eq!(parts("SELECT 'a' || (x + 1) AS s FROM a ORDER BY s LIMIT 10"), ["Scan Sort Limit Project"]);
        assert_eq!(parts("SELECT 'a' || (x + 1), row_number() OVER (ORDER BY k) FROM a"), ["Scan Window Project"]);
    }
}
