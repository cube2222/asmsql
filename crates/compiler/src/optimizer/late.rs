//! Calculates what can fail only for the rows of the result:
//!
//! ```text
//! SELECT 'a' || (x + 1) FROM t ORDER BY y LIMIT 10
//!
//! before: the texts of all rows  →  sorted by y  →  the first 10
//! after:  x of all rows  →  sorted by y  →  the first 10  →  their texts
//! ```
//!
//! An error in a row that isn't in the result doesn't count. Numbers are calculated after sorting in any case, but there are three things that can fail before that:
//!
//! - **Text that's [made](Expr::is_made)** is like a column of the table. Here, it gets a query of its own, over the rows that are left. That also goes for [UUIDs](super::uuid_keys)
//!   that are put together from their halves, which can't fail, but would be made for all rows.
//! - **Rows that `OFFSET` skips** are made like all others if nothing is sorted, or if all rows have the same key. So whatever can fail gets a query of its own as well.
//! - **What a side of a `UNION ALL` calculates** is like a column for the query. Here, the sides return the columns for that and their number instead:
//!
//! ```text
//! SELECT z FROM (SELECT y, x + 1 AS z FROM a UNION ALL SELECT y, v * 2 FROM b) ORDER BY y LIMIT 10
//!
//! before: y and x + 1 of a, y and v * 2 of b  →  sorted  →  the first 10  →  z
//! after:  y, x and 0 of a, y, v and 1 of b  →  sorted  →  the first 10  →  CASE side WHEN 0 THEN x + 1 ELSE v * 2 END
//! ```
//!
//! That happens right before a query runs. Then all rules had their chance to change it, and it's known which calculations can fail.

use super::Planner;
use crate::{Aggregate, Bounds, Column, Comparison, Expr, ExprKind, Facts, Origin, Plan, Query, Side, SortKey, Type, build::filter, plan::type_of_missing_keys, facts_of_sides};
use std::collections::BTreeSet;

impl Planner<'_> {
    /// Does that for a query that would run next.
    pub(super) fn calculate_late(&mut self, number: usize) -> bool {
        let query = &self.program.queries[number];
        if !query.plan.queries().is_empty() || query.is_repeated {
            return false;
        }
        let carried = query.first_of_each.map(|first| first.columns);
        let changed = query.plan.with_late_sides(carried);
        let changed = changed.as_ref().unwrap_or(&query.plan).with_late_window(carried).or(changed);
        let Some((rows, columns)) = changed.as_ref().unwrap_or(&query.plan).with_late_columns(carried) else {
            let Some(plan) = changed else { return false };
            self.set_plan(number, plan);
            self.note(|planner| format!("query {number} calculates what can fail only for the rows that are left: {}", planner.describe(&planner.program.queries[number].plan)));
            return true;
        };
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
    /// The same query, where the sides of a `UNION ALL` don't calculate what can fail. `None` if there's nothing like that, if all rows are needed, or if they are
    /// needed to know which ones are left. If only the first rows of each group are, `carried` is how many of the last columns say which group a row belongs to.
    fn with_late_sides(&self, carried: Option<usize>) -> Option<Plan> {
        let Plan::Scan { origin: Origin::Union { sides, compared: None }, facts } = self.source() else { return None };
        let operators = self.operators();
        if !self.leaves_out_rows(carried) || operators.iter().any(|operator| matches!(operator, Plan::Aggregate { .. })) {
            return None;
        }
        // After these, there are other columns.
        let end = operators.iter().position(|operator| operator.has_own_columns()).expect("the front end picks columns at the end");
        let mut early: Vec<&Expr> = operators[..end].iter().flat_map(|operator| operator.own_exprs()).collect();
        match operators[end] {
            Plan::Window { keys, functions, .. } => early.extend(keys.iter().map(|key| &key.expr).chain(functions.iter().flat_map(|function| function.exprs()))),
            Plan::Project { columns, .. } => early.extend(&columns[columns.len() - carried.unwrap_or(0)..]),
            _ => return None,
        }
        let early: BTreeSet<usize> = early.into_iter().flat_map(|expr| expr.column_numbers()).collect();
        let can_fail = |number: usize| sides.iter().any(|side| side.columns[number].is_fallible() && side.columns[number].can_fail(&|column| side.facts.of(column)));
        let (late, simple): (Vec<usize>, Vec<usize>) = (0..facts.columns.len()).partition(|number| !early.contains(number) && can_fail(*number));
        if late.is_empty() {
            return None;
        }
        // The sides share columns for what they need, if the types are the same.
        let mut shared: Vec<Type> = vec![];
        let mut needed: Vec<Vec<(usize, &Expr)>> = vec![];
        for side in sides {
            let mut own: Vec<(usize, &Expr)> = vec![];
            for column in late.iter().flat_map(|number| side.columns[*number].columns()) {
                if own.iter().any(|(_, other)| *other == column) {
                    continue;
                }
                let is_free = |at: &usize| shared[*at] == column.ty && !own.iter().any(|(other, _)| other == at);
                let at = (0..shared.len()).find(is_free).unwrap_or(shared.len());
                if at == shared.len() {
                    shared.push(column.ty);
                }
                own.push((at, column));
            }
            needed.push(own);
        }
        let which = Expr::column(simple.len() + shared.len(), Type::Int32);
        let new_sides: Vec<Side> = sides.iter().zip(&needed).enumerate().map(|(number, (side, own))| {
            let shared = shared.iter().enumerate().map(|(at, ty)| own.iter().find(|(other, _)| *other == at).map_or(Expr::null(*ty), |(_, column)| (*column).clone()));
            let columns = simple.iter().map(|number| side.columns[*number].clone()).chain(shared).chain([Expr::constant(number as i64, Type::Int32)]);
            Side { columns: columns.collect(), ..side.clone() }
        }).collect();
        // What a late column is in each of the sides, over the new columns.
        let of_side = |number: usize, side: usize| sides[side].columns[number].with_columns(&|column| {
            let (at, column) = needed[side].iter().find(|(_, other)| other.column_number() == column).expect("everything that it needs is there");
            Expr::column(simple.len() + at, column.ty)
        });
        let value = |number: usize| {
            let Some(at) = late.iter().position(|late| *late == number) else {
                return Expr::column(simple.iter().position(|simple| *simple == number).expect("it's one of the two"), facts.columns[number].ty);
            };
            let is_side = |side: usize| Expr::compare(Comparison::Eq, which.clone(), Expr::constant(side as i64, Type::Int32));
            let cases: Vec<(Expr, Expr)> = (0..sides.len() - 1).map(|side| (is_side(side), of_side(late[at], side))).collect();
            let last = of_side(late[at], sides.len() - 1);
            let one_by_one = || cases.iter().cloned().rev().fold(last.clone(), |rest, (condition, value)| Expr::case_if_needed(condition, value, rest));
            Expr::choice(&cases, &last).unwrap_or_else(one_by_one)
        };
        let types = simple.iter().map(|number| facts.columns[*number].ty).chain(shared.iter().copied()).chain([Type::Int32]);
        let new_facts = facts_of_sides(&Facts { columns: types.map(|ty| Column::any(ty, true)).collect(), ..*facts }, &new_sides);
        let values: Vec<Expr> = (0..facts.columns.len()).map(value).collect();
        let source = Plan::Scan { origin: Origin::Union { sides: new_sides, compared: None }, facts: new_facts };
        Some(source.then(&operators, &|expr| expr.with_columns(&|number| values[number].clone())))
    }

    /// Whether it doesn't need all rows that it has before that.
    fn leaves_out_rows(&self, carried: Option<usize>) -> bool {
        let operators = self.operators();
        let window = operators.iter().position(|operator| matches!(operator, Plan::Window { .. })).unwrap_or(operators.len());
        let is_left_out = |(at, operator): (usize, &&Plan)| matches!(operator, Plan::Limit { .. }) || at > window && matches!(operator, Plan::Filter { .. });
        carried.is_some() || operators.iter().enumerate().any(is_left_out)
    }

    /// Splits off what can fail too early. Returns the plan for the rows that are left, and what the columns are over its result. `None` if there's nothing like
    /// that, or if all rows are needed.
    fn with_late_columns(&self, carried: Option<usize>) -> Option<(Plan, Vec<Expr>)> {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        if !self.leaves_out_rows(carried) || !columns.iter().any(|column| column.is_fallible() || !column.find(Expr::is_of_halves).is_empty()) {
            return None;
        }
        let (_, bounds) = input.known();
        let (offset, below) = if let Plan::Limit { input: below, offset, .. } = &**input { (*offset, &**below) } else { (0, &**input) };
        let is_over_table = |plan: &Plan| !plan.operators().iter().any(|operator| operator.has_own_columns());
        let is_constant = |key: &SortKey| matches!(key.expr.simplified(&|number| bounds[number]).kind, ExprKind::Constant(_) | ExprKind::Text(_) | ExprKind::Null);
        let is_over_window = |plan: &Plan| matches!(plan.operators()[..], [.., Plan::Window { .. }] | [.., Plan::Window { .. }, Plan::Filter { .. }]);
        match below {
            // If all rows have the same keys, nothing is sorted.
            Plan::Sort { keys, .. } if offset == 0 || !is_over_table(below) || !keys.iter().all(is_constant) => {
                let keys: Vec<&Expr> = keys.iter().map(|key| &key.expr).collect();
                input.split_columns(columns, carried.unwrap_or(0), &keys, &|column| column.fails_early(&keys, &bounds))
            }
            // Without an order, the first rows don't need any after them. But all of those before them are made as well.
            _ if is_over_table(below) && offset > 0 => input.split_columns(columns, 0, &[], &|column| column.is_fallible() && column.can_fail(&|number| bounds[number])),
            // After window functions, nothing can be made anymore, so what needs that was kept by them before.
            _ if is_over_window(below) => input.split_columns(columns, 0, &[], &|column| column.fails_early(&[], &bounds) || column.needs_table()),
            _ => None,
        }
    }

    /// The same for the columns for which `fails` is true. What's in `known` is calculated before in any case.
    fn split_columns(&self, columns: &[Expr], carried: usize, known: &[&Expr], fails: &dyn Fn(&Expr) -> bool) -> Option<(Plan, Vec<Expr>)> {
        let (own, last) = columns.split_at(columns.len() - carried);
        if !own.iter().any(fails) {
            return None;
        }
        let mut needed: Vec<Expr> = vec![];
        for column in own {
            let parts = if fails(column) { column.find(|part| known.contains(&part) || matches!(part.kind, ExprKind::Column(_))) } else { vec![column] };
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

    /// The same query with window functions, if they don't leave out rows until after that. What they keep is calculated before them, so they keep the columns for
    /// what can fail instead.
    fn with_late_window(&self, carried: Option<usize>) -> Option<Plan> {
        let operators = self.operators();
        let at = operators.iter().position(|operator| matches!(operator, Plan::Window { .. })).filter(|_| self.leaves_out_rows(carried))?;
        let (Plan::Window { input, kept, keys, functions }, above) = (operators[at], &operators[at + 1..]) else { unreachable!("that's the window") };
        let (_, bounds) = input.known();
        let known: Vec<&Expr> = keys.iter().map(|key| &key.expr).chain(functions.iter().flat_map(|function| function.exprs())).collect();
        let is_filtered = |number: usize| above.iter().filter(|operator| !matches!(operator, Plan::Project { .. })).flat_map(|operator| operator.own_exprs()).any(|expr| expr.column_numbers().contains(&number));
        let fails = |expr: &Expr| !known.contains(&expr) && expr.is_fallible() && expr.can_fail(&|number| bounds[number]);
        let (late, simple): (Vec<usize>, Vec<usize>) = (0..kept.len()).partition(|number| fails(&kept[*number]) && !is_filtered(*number));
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
        Some(window.then(above, &change))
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
                    // It can be a bit more than there are rows.
                    Aggregate::ApproximateCount { .. } => Bounds::new(0, i64::MAX),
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
            Plan::Filter { input, predicate } => {
                let (rows, below) = input.known();
                let conditions = filter::conjuncts(predicate, &|number| below[number]).concat();
                (rows, filter::narrow(&conditions, below))
            }
            Plan::Sort { input, .. } | Plan::Limit { input, .. } => input.known(),
            Plan::Project { .. } => unreachable!("nothing comes after it"),
        }
    }
}

impl Expr {
    /// Whether some of it is text that's made before it's known which rows are left, although that can fail or is a UUID. It doesn't count if that has to be there anyway.
    fn fails_early(&self, known: &[&Expr], bounds: &[Bounds]) -> bool {
        !known.contains(&self) && if self.is_made() { self.is_of_halves() || self.is_fallible() && self.can_fail(&|number| bounds[number]) } else { self.parts().into_iter().any(|part| part.fails_early(known, bounds)) }
    }
}

#[cfg(test)]
mod tests {
    use crate::{ExprKind, Origin, Plan, Source, optimizer::tests::{parts, plans}};

    #[test]
    fn what_can_fail_comes_after_the_limit() {
        let parts = |sql: &str| parts(sql, Source::default());
        assert_eq!(parts("SELECT 'a' || (x + 1) FROM a ORDER BY k LIMIT 10"), ["Scan Sort Limit Project", "Stored Project"]);
        assert_eq!(parts("SELECT x FROM a QUALIFY row_number() OVER (ORDER BY k) = 1"), ["Scan Window Filter Project"]);
        assert_eq!(parts("SELECT 'a' || (x + 1) FROM a QUALIFY row_number() OVER (ORDER BY k) = 1"), ["Scan Window Filter Project", "Stored Project"]);
        assert_eq!(parts("SELECT CAST('1' || x AS INTEGER) FROM a QUALIFY row_number() OVER (ORDER BY k) = 1"), ["Scan Window Filter Project", "Stored Project"]);
        // These can't fail, or are calculated after sorting in any case.
        assert_eq!(parts("SELECT 'a' || x FROM a ORDER BY k LIMIT 10"), ["Scan Sort Limit Project"]);
        assert_eq!(parts("SELECT x + 1 FROM a ORDER BY k LIMIT 10"), ["Scan Sort Limit Project"]);
        assert_eq!(parts("SELECT k, 'a' || (count(*) + 1) FROM a GROUP BY k ORDER BY k LIMIT 10"), ["Scan Aggregate Sort Limit Project"]);
        // `OFFSET` skips rows that are made like all others.
        assert_eq!(parts("SELECT x + 1 FROM a LIMIT 10 OFFSET 5"), ["Scan Limit Project", "Stored Project"]);
        assert_eq!(parts("SELECT x + 1 FROM a WHERE k > 5 OFFSET 5"), ["Scan Filter Limit Project", "Stored Project"]);
        assert_eq!(parts("SELECT x + 1 FROM a WHERE k = 5 ORDER BY k LIMIT 10 OFFSET 5"), ["Scan Filter Sort Limit Project", "Stored Project"]);
        assert_eq!(parts("SELECT x + 1 FROM a ORDER BY k LIMIT 10 OFFSET 5"), ["Scan Sort Limit Project"]);
        assert_eq!(parts("SELECT x FROM a LIMIT 10 OFFSET 5"), ["Scan Limit Project"]);
        assert_eq!(parts("SELECT x + 1 FROM a LIMIT 10"), ["Scan Limit Project"]);
        // All rows need them.
        assert_eq!(parts("SELECT 'a' || (x + 1) FROM a ORDER BY k"), ["Scan Sort Project"]);
        assert_eq!(parts("SELECT 'a' || (x + 1) AS s FROM a ORDER BY s LIMIT 10"), ["Scan Sort Limit Project"]);
        assert_eq!(parts("SELECT 'a' || (x + 1), row_number() OVER (ORDER BY k) FROM a"), ["Scan Window Project"]);
    }

    /// What the sides of a `UNION ALL` return.
    #[test]
    fn sides_leave_calculations_to_the_query() {
        let sides = |query: &str| {
            let sql = format!("SELECT {query}").replace("both", "(SELECT k, x + 1 AS z FROM a UNION ALL SELECT x, k * 5 FROM a) AS both");
            let plans = plans(&sql, Source::default());
            let Plan::Scan { origin: Origin::Union { sides, .. }, .. } = plans[0].source() else { panic!("{sql}") };
            (plans.len(), sides.iter().map(|side| side.columns.iter().filter(|column| column.is_fallible()).count()).collect::<Vec<_>>(), sides[0].columns.iter().filter(|column| column.kind != ExprKind::Null).count())
        };
        // The key, a column that both of them share, and their number.
        assert_eq!(sides("z FROM both ORDER BY k LIMIT 10"), (1, vec![0, 0], 3));
        assert_eq!(sides("z || '!' FROM both ORDER BY k LIMIT 10"), (2, vec![0, 0], 3));
        assert_eq!(sides("z FROM both LIMIT 10 OFFSET 5"), (2, vec![0, 0], 2));
        assert_eq!(sides("z FROM both QUALIFY row_number() OVER (ORDER BY k) = 1"), (1, vec![0, 0], 3));
        // All rows need these.
        assert_eq!(sides("z FROM both ORDER BY z LIMIT 10"), (1, vec![1, 1], 1));
        assert_eq!(sides("z FROM both ORDER BY k"), (1, vec![1, 1], 2));
        assert_eq!(sides("sum(z) FROM both LIMIT 10"), (1, vec![1, 1], 1));
        assert_eq!(sides("k FROM both WHERE z > 5 LIMIT 10 OFFSET 5"), (1, vec![1, 1], 2));
    }
}
