//! Moves conditions as far down as possible, so that fewer rows are read, grouped and stored.

use super::Planner;
use crate::{Expr, JoinTree, KeySet, Plan};

impl Planner<'_> {
    /// Leaves out the rows that the only reader of a query doesn't need. That one still checks its conditions as well.
    pub(super) fn move_conditions(&mut self, number: usize) -> bool {
        let (query, state) = (&mut self.program.queries[number], &mut self.states[number]);
        // If only the first rows count for each value that it carries, all others have to stay until then.
        let [conditions] = &state.needs.rows[..] else { return false };
        let new: Vec<Expr> = conditions.iter().filter(|condition| !state.passed.contains(condition)).cloned().collect();
        if new.is_empty() || query.first_of_each.is_some() || !query.plan.can_have_conditions() {
            return false;
        }
        // Its plan only has some of the columns.
        let position = |column: usize| query.outputs.binary_search(&column).expect("it's needed");
        let condition = new.iter().map(|condition| condition.map_columns(&position)).reduce(Expr::and).expect("there are some");
        let plan = query.plan.clone().with_condition(condition);
        state.passed.extend(new);
        self.set_plan(number, plan);
        true
    }
}

impl Plan {
    /// Whether leaving out some of its rows before the end makes no difference for the others.
    fn can_have_conditions(&self) -> bool {
        !matches!(self.input(), Some(Plan::Limit { .. }))
    }

    /// Only the rows for which this is true as well. It's for the columns of the plan, which has no limit. What it says about the keys
    /// of groups is checked before grouping.
    pub(super) fn with_condition(self, condition: Expr) -> Plan {
        match self {
            Plan::Limit { .. } => unreachable!("a limit comes first"),
            Plan::Sort { input, keys, first_of_each } => Plan::Sort { input: Box::new(input.with_condition(condition)), keys, first_of_each },
            Plan::Project { input, columns } => {
                let condition = condition.with_columns(&|number| columns[number].clone());
                Plan::Project { input: Box::new(input.with_condition(condition)), columns }
            }
            Plan::Filter { input, predicate } => {
                let all = [predicate.clone()].into_iter().chain(condition.without(&predicate)).reduce(Expr::and).expect("there's at least one");
                if input.has_own_columns() { input.with_condition(all) } else { input.filtered(Some(all)) }
            }
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let sets = sets_that_pass(sets, keys.len(), &condition);
                // Without keys, there's a group even if there are no rows.
                let is_in_all_sets = |number: &usize| *number < keys.len() && sets.iter().all(|set| set.contains(number));
                let is_about_keys = |part: &&&Expr| !part.is_fallible() && part.column_numbers().iter().all(is_in_all_sets);
                let has_group_without_rows = keys.is_empty() || sets.iter().any(|set| set.is_empty());
                let all = condition.conjuncts();
                let before: Vec<&Expr> = all.iter().filter(is_about_keys).copied().collect();
                // If something is false for all rows, it's also false for that group.
                let after = all.iter().filter(|part| !is_about_keys(part) || has_group_without_rows && part.columns().is_empty()).copied();
                let before = before.into_iter().map(|part| part.with_columns(&|number| keys[number].clone())).reduce(Expr::and);
                let after = after.cloned().reduce(Expr::and);
                let input = match before {
                    Some(before) => input.with_condition(before),
                    None => *input,
                };
                Plan::Aggregate { input: Box::new(input), keys, sets, aggregates }.filtered(after)
            }
            Plan::Window { .. } => {
                // Whole partitions can go away before.
                let is_for_all = |part: &Expr| part.columns().is_empty().then(|| part.clone());
                let before = |part: &Expr| self.about_partitions(part).or_else(|| is_for_all(part)).filter(|_| !part.is_fallible());
                let (before, after): (Vec<Option<Expr>>, Vec<Expr>) = condition.conjuncts().into_iter().map(|part| (before(part), part.clone())).unzip();
                let after = after.into_iter().zip(&before).filter(|(_, before)| before.is_none()).map(|(part, _)| part).reduce(Expr::and);
                let Plan::Window { input, kept, keys, functions } = self else { unreachable!("it's a window") };
                let input = match before.into_iter().flatten().reduce(Expr::and) {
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
