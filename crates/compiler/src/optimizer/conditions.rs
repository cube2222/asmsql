//! Moves conditions as far down as possible, so that fewer rows are read, grouped and stored.

use super::{Planner, joins::for_some_tables};
use crate::{Bounds, Expr, ExprKind, JoinTree, KeySet, Plan};

impl Planner<'_> {
    /// Leaves out the rows that nothing needs that reads the result of a query. All readers still check their conditions as well.
    pub(super) fn move_conditions(&mut self, number: usize) -> bool {
        let (query, state) = (&self.program.queries[number], &mut self.states[number]);
        let needed = &state.needs.rows;
        // If only the first rows count for each value that it carries, all others have to stay until then.
        if needed.include(&state.passed) || !state.passed.include(needed) || query.first_of_each.is_some() || query.numbered.is_some() || !query.plan.can_have_conditions() {
            return false;
        }
        let Some(condition) = needed.condition(&state.passed) else { return false };
        state.passed = needed.clone();
        // Its plan only has some of the columns.
        let condition = condition.map_columns(&|column| query.outputs.binary_search(&column).expect("it's needed"));
        // The readers check what isn't possible here.
        let Some(condition) = condition.conjuncts().into_iter().filter(|part| query.plan.can_check(part)).cloned().reduce(Expr::and) else { return false };
        let plan = query.plan.clone().with_condition(condition);
        self.set_plan(number, plan);
        true
    }

    /// Checks what `HAVING` says about keys before the rows are grouped, and the same for window functions.
    pub(super) fn move_own_conditions(&mut self, number: usize) -> bool {
        let (plan, state) = (&self.program.queries[number].plan, &mut self.states[number]);
        let late = |plan: &Plan| plan.late_conditions().into_iter().cloned().collect::<Vec<Expr>>();
        if plan.late_conditions().iter().all(|condition| state.is_as_early_as_possible.contains(condition)) {
            return false;
        }
        let new = plan.with_early_conditions();
        state.is_as_early_as_possible = late(&new);
        let is_better = new != *plan;
        if is_better {
            self.set_plan(number, new);
        }
        is_better
    }
}

impl Plan {
    /// Whether leaving out some of its rows before the end makes no difference for the others.
    fn can_have_conditions(&self) -> bool {
        !matches!(self.input(), Some(Plan::Limit { .. }))
    }

    /// Whether a condition about its columns can be checked before the end. After window functions, there's no table anymore that some functions of text need.
    fn can_check(&self, condition: &Expr) -> bool {
        match self {
            Plan::Project { input, columns } => input.can_check(&condition.about_input(columns)),
            Plan::Filter { input, .. } | Plan::Sort { input, .. } => input.can_check(condition),
            Plan::Window { .. } => !condition.needs_table() || self.is_about_partitions(condition),
            _ => true,
        }
    }

    /// Those that are checked for groups, or after window functions.
    fn late_conditions(&self) -> Vec<&Expr> {
        self.operators().into_iter().filter_map(|operator| match operator {
            Plan::Filter { input, predicate } if input.has_own_columns() => Some(predicate),
            _ => None,
        }).collect()
    }

    /// The same rows, but conditions about groups and windows are checked as early as possible.
    fn with_early_conditions(&self) -> Plan {
        let Some(input) = self.input() else { return self.clone() };
        let early = input.with_early_conditions();
        match self {
            Plan::Filter { predicate, .. } if input.has_own_columns() => early.with_condition(predicate.clone()),
            _ => early.then(&[self], &Expr::clone),
        }
    }

    /// Only the rows for which this is true as well. It's for the columns of the plan, which has no limit. What it says about the keys
    /// of groups is checked before grouping.
    pub(super) fn with_condition(self, condition: Expr) -> Plan {
        match self {
            Plan::Limit { .. } => unreachable!("a limit comes first"),
            Plan::Sort { input, keys, first_of_each } => Plan::Sort { input: Box::new(input.with_condition(condition)), keys, first_of_each },
            Plan::Project { input, columns } => {
                let condition = condition.about_input(&columns);
                let input = if condition.kind == ExprKind::Constant(1) { input } else { Box::new(input.with_condition(condition)) };
                Plan::Project { input, columns }
            }
            Plan::Filter { input, predicate } => {
                let all = [predicate.clone()].into_iter().chain(condition.without(&predicate)).reduce(Expr::and).expect("there's at least one");
                if input.has_own_columns() { input.with_condition(all) } else { input.filtered(Some(all)) }
            }
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let sets = sets_that_pass(sets, keys.len(), &condition);
                // Without keys, there's a group even if there are no rows.
                let is_in_all_sets = |number: &usize| *number < keys.len() && sets.iter().all(|set| set.contains(number));
                let is_about_keys = |part: &Expr| !part.is_fallible() && part.column_numbers().iter().all(is_in_all_sets);
                let has_group_without_rows = keys.is_empty() || sets.iter().any(|set| set.is_empty());
                let all = condition.conjuncts();
                // Some conditions only say a part of it about keys, such as `k = 1 AND n > 5 OR k = 2`.
                let before = all.iter().filter_map(|part| for_some_tables(part, &is_about_keys)).map(|part| part.with_columns(&|number| keys[number].clone())).reduce(Expr::and);
                // If something is false for all rows, it's also false for that group.
                let after = all.iter().filter(|part| !is_about_keys(part) || has_group_without_rows && part.columns().is_empty()).map(|part| (*part).clone()).reduce(Expr::and);
                let input = match before {
                    Some(before) => input.with_condition(before),
                    None => *input,
                };
                Plan::Aggregate { input: Box::new(input), keys, sets, aggregates }.filtered(after)
            }
            Plan::Window { .. } => {
                // Whole partitions can go away before.
                let all = condition.conjuncts();
                let before = all.iter().filter_map(|part| for_some_tables(part, &|part| self.is_about_partitions(part))).reduce(Expr::and);
                let after = all.into_iter().filter(|part| !self.is_about_partitions(part)).cloned().reduce(Expr::and);
                let Plan::Window { input, kept, keys, functions } = self else { unreachable!("it's a window") };
                let input = match before.map(|before| before.with_columns(&|number| kept[number].clone())) {
                    Some(before) => Box::new(input.with_condition(before)),
                    None => input,
                };
                Plan::Window { input, kept, keys, functions }.filtered(after)
            }
            Plan::Join { tree: JoinTree::Inner { on: Some(ref known), .. }, .. } => {
                let new = condition.without(known);
                self.filtered(new)
            }
            Plan::Scan { .. } | Plan::Join { .. } => self.filtered(Some(condition)),
        }
    }

    /// Whether a condition about the columns of window functions can be checked before them.
    fn is_about_partitions(&self, condition: &Expr) -> bool {
        !condition.is_fallible() && (condition.columns().is_empty() || self.about_partitions(condition).is_some())
    }

    /// An expression about the columns of window functions, in terms of their input. `None` unless it has the same value in all rows of each
    /// partition.
    pub(crate) fn about_partitions(&self, expr: &Expr) -> Option<Expr> {
        let Plan::Window { kept, keys, functions, .. } = self else { unreachable!("it's a window") };
        let partition = functions.iter().map(|function| function.partition).min().unwrap_or(0);
        let partition: Vec<Expr> = keys[..partition].iter().map(|key| key.expr.clone()).collect();
        let expr = expr.column_numbers().iter().all(|number| *number < kept.len()).then(|| expr.with_columns(&|number| kept[number].clone()))?;
        (!expr.columns().is_empty() && expr.in_terms_of(&partition).is_some()).then_some(expr)
    }
}

impl Expr {
    /// A condition about these columns, in terms of what they are calculated from. Some of them can be constants, which may decide it. Nothing is known about the
    /// others.
    fn about_input(&self, columns: &[Expr]) -> Expr {
        let any = Bounds { nullable: true, ..Bounds::ANY };
        self.with_columns(&|number| columns[number].clone()).as_filter().simplified(&|_| any)
    }

    /// What a condition says in addition to one that's true already.
    fn without(&self, known: &Expr) -> Option<Expr> {
        let known = known.conjuncts();
        self.conjuncts().into_iter().filter(|part| !known.contains(part)).cloned().reduce(Expr::and)
    }
}

/// Those that can have a group for which a condition is true. For the others, it's not true because a key is null that they don't have. One of
/// them always stays.
fn sets_that_pass(sets: Vec<KeySet>, keys: usize, condition: &Expr) -> Vec<KeySet> {
    let passes = |set: &&KeySet| !condition.needs(&|column| column < keys && !set.contains(&column), &|_| false);
    let passing: Vec<KeySet> = sets.iter().filter(passes).cloned().collect();
    if passing.is_empty() { sets.into_iter().take(1).collect() } else { passing }
}

#[cfg(test)]
mod tests {
    use crate::{Expr, Plan, Type, optimizer::tests::{program, shape}};

    #[test]
    fn conditions_go_below_groups() {
        let shape = |sql: &str, column: usize| {
            let mut program = program(sql);
            let condition = Expr::compare(crate::Comparison::Gt, Expr::column(column, Type::Int64), Expr::constant(5, Type::Int64));
            let root = &mut program.queries[program.root];
            root.plan = if root.plan.can_have_conditions() { root.plan.clone().with_condition(condition) } else { root.plan.clone() };
            self::shape(&program, program.root)
        };
        assert_eq!(shape("SELECT k, max(x) FROM a GROUP BY k", 0), "Scan Filter Aggregate Project");
        assert_eq!(shape("SELECT k, max(x) FROM a GROUP BY k", 1), "Scan Aggregate Filter Project");
        assert_eq!(shape("SELECT max(x) FROM a", 0), "Scan Aggregate Filter Project");
        // It isn't possible after a limit, so the query around it checks it.
        assert_eq!(shape("SELECT k FROM a LIMIT 5", 0), "Scan Limit Project");
        assert_eq!(shape("SELECT k, max(x) FROM a GROUP BY ROLLUP (k)", 0), "Scan Filter Aggregate Project");
        assert_eq!(shape("SELECT coalesce(k, 7), max(x) FROM a GROUP BY ROLLUP (k)", 0), "Scan Aggregate Filter Project");
    }

    #[test]
    fn sets_that_no_condition_allows() {
        let sets = |condition: &str| {
            let program = program(&format!("SELECT * FROM (SELECT k, x, count(*) AS n FROM a GROUP BY CUBE (k, x)) AS t WHERE {condition}"));
            let plan = &program.queries[program.root].plan;
            let Some(Plan::Aggregate { sets, .. }) = plan.operators().into_iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { panic!("{plan:?}") };
            (shape(&program, program.root), sets.iter().map(|set| set.iter().map(|key| ["k", "x"][*key]).collect::<String>()).collect::<Vec<_>>().join(" "))
        };
        let before = |sets: &str| ("Scan Filter Aggregate Project".to_string(), sets.to_string());
        let after = |sets: &str| ("Scan Aggregate Filter Project".to_string(), sets.to_string());
        assert_eq!(sets("k > 5"), before("kx k"));
        assert_eq!(sets("k > 5 AND x < 5"), before("kx"));
        assert_eq!(sets("k IS NOT NULL"), before("kx k"));
        assert_eq!(sets("k IS NULL"), after("kx k x "));
        assert_eq!(sets("k > 5 OR x < 5"), after("kx k x"));
        assert_eq!(sets("k IS NULL AND x > 5"), ("Scan Filter Aggregate Filter Project".into(), "kx x".into()));
        assert_eq!(sets("n > 5"), after("kx k x "));
    }
}
