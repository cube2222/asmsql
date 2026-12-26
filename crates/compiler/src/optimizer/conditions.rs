//! Moves conditions as far down as possible, so that fewer rows are read, grouped and stored.

use crate::{Expr, KeySet, Plan};

impl Plan {
    /// The same rows, but only those for which some conditions are true. They are about these of its columns. If that's not possible
    /// before a limit, it stays the same.
    pub fn with_conditions(&self, conditions: &[Expr]) -> Plan {
        let Plan::Project { input, .. } = self else { unreachable!("the front end picks columns at the end") };
        match conditions.iter().cloned().reduce(Expr::and) {
            Some(condition) if !matches!(**input, Plan::Limit { .. }) => self.clone().with_condition(condition),
            _ => self.clone(),
        }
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
            Plan::Filter { input, predicate } if input.has_own_columns() => input.with_condition(predicate.and(condition)),
            Plan::Filter { input, predicate } => input.filtered(Some(predicate.and(condition))),
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let sets = sets_that_pass(sets, keys.len(), &condition);
                // Without keys, there's a group even if there are no rows.
                let is_in_all_sets = |number: &usize| *number < keys.len() && sets.iter().all(|set| set.contains(number));
                let is_about_keys = |part: &&Expr| !keys.is_empty() && !part.is_fallible() && part.column_numbers().iter().all(is_in_all_sets);
                let (before, after): (Vec<&Expr>, Vec<&Expr>) = condition.conjuncts().into_iter().partition(is_about_keys);
                let before = before.into_iter().map(|part| part.with_columns(&|number| keys[number].clone())).reduce(Expr::and);
                let after = after.into_iter().cloned().reduce(Expr::and);
                let input = match before {
                    Some(before) => input.with_condition(before),
                    None => *input,
                };
                Plan::Aggregate { input: Box::new(input), keys, sets, aggregates }.filtered(after)
            }
            Plan::Window { .. } => {
                // Whole partitions can go away before.
                let (before, after): (Vec<Option<Expr>>, Vec<Expr>) = condition.conjuncts().into_iter().map(|part| (self.about_partitions(part).filter(|_| !part.is_fallible()), part.clone())).unzip();
                let after = after.into_iter().zip(&before).filter(|(_, before)| before.is_none()).map(|(part, _)| part).reduce(Expr::and);
                let Plan::Window { input, kept, keys, functions } = self else { unreachable!("it's a window") };
                let input = match before.into_iter().flatten().reduce(Expr::and) {
                    Some(before) => Box::new(input.with_condition(before)),
                    None => input,
                };
                Plan::Window { input, kept, keys, functions }.filtered(after)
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
            root.plan = root.plan.with_conditions(&[condition]);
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
