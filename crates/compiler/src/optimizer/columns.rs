//! Removes the columns and aggregates that nobody needs, so that they are neither read nor calculated.

use crate::{Expr, FirstOfEach, Plan, Program, Type, WindowFunction, Aggregate, plan::columns_of_keys};
use std::collections::BTreeSet;

impl Program {
    /// Goes backwards from what's needed in the end.
    pub(super) fn remove_unused(&mut self) {
        let mut used: Vec<Option<BTreeSet<usize>>> = vec![None; self.queries.len()];
        let mut uses = vec![0; self.queries.len()];
        for number in self.first.iter().map(|first| first.query).chain([self.root]) {
            used[number] = Some((0..self.queries[number].names.len()).collect());
        }
        for number in (0..self.queries.len()).rev() {
            let query = &mut self.queries[number];
            // Nothing asks for the others.
            let Some(mut outputs) = used[number].take() else { continue };
            if let Some(FirstOfEach { columns, .. }) = query.first_of_each {
                outputs.extend(query.names.len() - columns..query.names.len());
            }
            if query.is_repeated {
                outputs.insert(query.names.len() - 1);
            }
            let columns = query.plan.keep_columns(&outputs);
            query.outputs = outputs.into_iter().collect();
            query.uses = uses[number];
            for (number, range) in query.plan.queries() {
                uses[number] += 1;
                used[number].get_or_insert_default().extend(columns.range(range.clone()).map(|column| column - range.start));
            }
        }
    }
}

impl Plan {
    /// Removes the columns of the result that aren't among these, and all aggregates that aren't needed anymore. Returns which columns
    /// of the tables still are.
    pub(crate) fn keep_columns(&mut self, outputs: &BTreeSet<usize>) -> BTreeSet<usize> {
        let Plan::Project { input, columns } = self else { unreachable!("the front end picks columns at the end") };
        let mut number = 0;
        columns.retain(|_| {
            number += 1;
            outputs.contains(&(number - 1))
        });
        let numbers = |exprs: &[Expr]| exprs.iter().flat_map(|expr| expr.column_numbers()).collect();
        let (renumbered, needed) = input.keep_needed(numbers(columns));
        columns.iter_mut().for_each(|column| *column = renumbered(column));
        if columns.is_empty() {
            // Then only the number of rows matters, but a row can't be empty.
            columns.push(Expr::constant(1, Type::Int32));
        }
        needed
    }

    /// The same for an operator below that, given the columns that the ones above it need. Also returns how to change their
    /// expressions, because the columns can have other numbers now.
    #[allow(clippy::type_complexity)]
    fn keep_needed(&mut self, mut needed: BTreeSet<usize>) -> (Box<dyn Fn(&Expr) -> Expr>, BTreeSet<usize>) {
        match self {
            Plan::Scan { .. } => (Box::new(Expr::clone), needed),
            Plan::Join { tree, .. } => {
                needed.extend(tree.exprs().iter().flat_map(|expr| expr.column_numbers()));
                (Box::new(Expr::clone), needed)
            }
            Plan::Limit { input, .. } => input.keep_needed(needed),
            Plan::Filter { input, predicate } => {
                needed.extend(predicate.column_numbers());
                let (renumbered, needed) = input.keep_needed(needed);
                *predicate = renumbered(predicate);
                (renumbered, needed)
            }
            Plan::Sort { input, keys, .. } => {
                needed.extend(keys.iter().flat_map(|key| key.expr.column_numbers()));
                let (renumbered, needed) = input.keep_needed(needed);
                keys.iter_mut().for_each(|key| key.expr = renumbered(&key.expr));
                (renumbered, needed)
            }
            Plan::Aggregate { input, keys, sets, aggregates } => {
                let first = columns_of_keys(keys, sets);
                let kept: Vec<usize> = (0..first + aggregates.len()).filter(|number| *number < first || needed.contains(number)).collect();
                *aggregates = kept[first..].iter().map(|number| aggregates[number - first].clone()).collect();
                let of_input = keys.iter().chain(aggregates.iter().flat_map(Aggregate::exprs)).flat_map(|expr| expr.column_numbers()).collect();
                let (renumbered, needed) = input.keep_needed(of_input);
                keys.iter_mut().for_each(|key| *key = renumbered(key));
                aggregates.iter_mut().for_each(|aggregate| *aggregate = aggregate.map(&*renumbered));
                let number = move |before: usize| kept.binary_search(&before).expect("it's needed");
                (Box::new(move |expr| expr.map_columns(&number)), needed)
            }
            Plan::Window { input, kept, .. } if needed.range(kept.len()..).next().is_none() => {
                // Without any function, nothing has to be sorted.
                let (kept, input) = (kept.clone(), (**input).clone());
                *self = input;
                let (renumbered, needed) = self.keep_needed(needed.iter().flat_map(|number| kept[*number].column_numbers()).collect());
                (Box::new(move |expr| renumbered(&expr.with_columns(&|number| kept[number].clone()))), needed)
            }
            Plan::Window { input, kept, keys, functions } => {
                let count = kept.len();
                let left: Vec<usize> = needed.into_iter().collect();
                let (of_input, of_functions) = left.split_at(left.partition_point(|number| *number < count));
                *kept = of_input.iter().map(|number| kept[*number].clone()).collect();
                *functions = of_functions.iter().map(|number| functions[number - count].clone()).collect();
                let exprs = kept.iter().chain(keys.iter().map(|key| &key.expr)).chain(functions.iter().flat_map(WindowFunction::exprs));
                let (renumbered, needed) = input.keep_needed(exprs.flat_map(|expr| expr.column_numbers()).collect());
                kept.iter_mut().for_each(|expr| *expr = renumbered(expr));
                keys.iter_mut().for_each(|key| key.expr = renumbered(&key.expr));
                functions.iter_mut().for_each(|function| *function = function.map(&*renumbered));
                let number = move |before: usize| left.binary_search(&before).expect("it's needed");
                (Box::new(move |expr| expr.map_columns(&number)), needed)
            }
            Plan::Project { .. } => unreachable!("it's at the end"),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{Plan, optimizer::tests::program};

    #[test]
    fn unused_columns_are_removed() {
        let program = program("SELECT n FROM (SELECT k, count(*) AS n, max(x) AS most FROM a GROUP BY k LIMIT 5) AS t WHERE n > 5");
        let query = program.queries.iter().find(|query| query.uses == 1).unwrap();
        assert_eq!(query.outputs, [1]);
        let Some(Plan::Aggregate { aggregates, .. }) = query.plan.operators().into_iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { panic!("{query:?}") };
        assert_eq!(aggregates.len(), 1);
    }
}
