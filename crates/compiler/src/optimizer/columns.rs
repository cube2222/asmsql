//! Removes the columns and aggregates that nobody needs, so that they are neither read nor calculated.

use super::Planner;
use crate::{Added, Aggregate, Expr, ExprKind, FirstOfEach, Origin, Plan, Query, Side, Type, WindowFunction, plan::columns_of_keys};
use std::collections::BTreeSet;

impl Planner<'_> {
    pub(super) fn remove_columns(&mut self, number: usize) -> bool {
        let query = &mut self.program.queries[number];
        let before = (query.outputs.len(), query.plan.count_values());
        let needed = &self.states[number].needs.columns;
        // Without a number for each row, more rules can change it.
        query.numbered = query.numbered.filter(|number| needed.contains(number));
        let kept = query.positions_of(needed);
        let needed = query.plan.keep_columns(&kept);
        query.outputs = kept.into_iter().map(|position| query.outputs[position]).collect();
        let mut is_better = (query.outputs.len(), query.plan.count_values()) != before;
        for (columns, (origin, _)) in query.plan.columns_of_tables().into_iter().zip(query.plan.tables_mut()) {
            let sides: Vec<&mut Side> = match origin {
                Origin::Union { sides, .. } => sides.iter_mut().collect(),
                Origin::Unnested(of) => {
                    let first = columns.start + of.side.columns.len();
                    let kept = of.needed_lists(|list| needed.contains(&(first + list)));
                    for (_, list) in of.lists.iter_mut().enumerate().filter(|(list, _)| of.added == Added::Lists && !kept.contains(list)) {
                        is_better |= list.kind != ExprKind::Null;
                        *list = Expr::null(list.ty);
                    }
                    vec![&mut of.side]
                }
                _ => continue,
            };
            for column in sides.into_iter().flat_map(|side| side.columns.iter_mut().zip(columns.clone())).filter(|(_, number)| !needed.contains(number)).map(|(column, _)| column) {
                is_better |= column.kind != ExprKind::Null;
                *column = Expr::null(column.ty);
            }
        }
        if is_better {
            self.states[number].connections = None;
        }
        is_better
    }
}

impl Query {
    /// Where the columns are that have to be there if some of them are needed. Its plan only makes some of them by now.
    pub(super) fn positions_of(&self, needed: &BTreeSet<usize>) -> BTreeSet<usize> {
        let count = self.names.len();
        let first_carried = self.first_of_each.map_or(count, |FirstOfEach { columns, .. }| count - columns);
        let is_needed = |column: usize| needed.contains(&column) || column >= first_carried || self.is_repeated && column == count - 1;
        (0..self.outputs.len()).filter(|position| is_needed(self.outputs[*position])).collect()
    }
}

impl Plan {
    /// How many aggregates, functions and columns its operators have.
    fn count_values(&self) -> usize {
        let own = |operator: &&Plan| match operator {
            Plan::Aggregate { aggregates, .. } => aggregates.len(),
            Plan::Window { kept, functions, .. } => kept.len() + functions.len(),
            Plan::Project { columns, .. } => columns.len(),
            _ => 0,
        };
        self.operators().iter().map(own).sum()
    }

    /// Which columns of its tables it needs.
    pub fn needed_columns(&self) -> BTreeSet<usize> {
        let above = self.operators().into_iter().rev().fold(BTreeSet::new(), |needed, operator| operator.needed_of_input(needed));
        self.source().needed_of_input(above)
    }

    /// The columns of its input that an operator needs, if these of its own are needed. The last one in a plan needs all of its input for the result.
    fn needed_of_input(&self, mut needed: BTreeSet<usize>) -> BTreeSet<usize> {
        let numbers = |exprs: &mut dyn Iterator<Item = &Expr>| exprs.flat_map(|expr| expr.column_numbers()).collect();
        match self {
            Plan::Project { columns, .. } => numbers(&mut columns.iter()),
            Plan::Aggregate { keys, sets, aggregates, .. } => {
                let first = columns_of_keys(keys, sets);
                let aggregates = aggregates.iter().enumerate().filter(|(number, _)| needed.contains(&(first + number))).flat_map(|(_, aggregate)| aggregate.exprs());
                numbers(&mut keys.iter().chain(aggregates))
            }
            Plan::Window { kept, keys, functions, .. } => {
                let kept_ones = kept.iter().enumerate().filter(|(number, _)| needed.contains(number)).map(|(_, expr)| expr);
                let functions: Vec<&WindowFunction> = functions.iter().enumerate().filter(|(number, _)| needed.contains(&(kept.len() + number))).map(|(_, function)| function).collect();
                let keys = if functions.is_empty() { &[] } else { &keys[..] };
                numbers(&mut kept_ones.chain(keys.iter().map(|key| &key.expr)).chain(functions.into_iter().flat_map(WindowFunction::exprs)))
            }
            _ => {
                needed.extend(self.own_exprs().iter().flat_map(|expr| expr.column_numbers()));
                needed
            }
        }
    }

    /// Removes the columns of the result that aren't among these, and all aggregates that aren't needed anymore. Returns which columns
    /// of the tables still are.
    pub(super) fn keep_columns(&mut self, outputs: &BTreeSet<usize>) -> BTreeSet<usize> {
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
                let predicate = renumbered(predicate);
                // If window functions were in between, there can be another filter or a join right below by now.
                *self = (**input).clone().filtered(Some(predicate));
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
        let query = program.queries.iter().find(|query| matches!(query.plan.input(), Some(Plan::Limit { .. }))).unwrap();
        assert_eq!(query.outputs, [1]);
        let Some(Plan::Aggregate { aggregates, .. }) = query.plan.operators().into_iter().find(|operator| matches!(operator, Plan::Aggregate { .. })) else { panic!("{query:?}") };
        assert_eq!(aggregates.len(), 1);
    }
}
