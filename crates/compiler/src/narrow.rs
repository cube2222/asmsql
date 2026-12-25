//! Filters a subquery by a table of the query around it.
//!
//! ```text
//! SELECT ... FROM part, lineitem WHERE p_brand = 'Brand#23' AND l_quantity < (SELECT avg(l_quantity) FROM lineitem WHERE l_partkey = p_partkey)
//!
//! part with the condition  →  its keys filter `lineitem`  →  the averages for these parts  →  the join with the other tables
//! ```
//!
//! That's only worth it if few rows of the table are left. Whoever runs the plan decides that.

use crate::{Comparison, Expr, JoinInput, JoinKind, JoinTree, Joins, Origin, Plan, Schema};
use std::collections::BTreeSet;

/// A table of a join that can filter another one, which is the result of a subquery. Both are numbered as in [`Joins::tables`].
#[derive(Clone, Debug)]
pub struct Narrowing {
    pub table: usize,
    pub subquery: usize,
    /// What has to be the same in both, first about the table.
    pub keys: Vec<(Expr, Expr)>,
}

impl Joins {
    /// All of them, given which tables are the results of subqueries.
    pub fn narrowings(&self, is_subquery: &dyn Fn(usize) -> bool) -> Vec<Narrowing> {
        let (subqueries, tables): (Vec<usize>, Vec<usize>) = (0..self.tables.len()).partition(|table| is_subquery(*table));
        let pairs = subqueries.iter().flat_map(|subquery| tables.iter().map(move |table| (*subquery, *table)));
        let narrowing = |(subquery, table): (usize, usize)| {
            if !self.can_filter(table, subquery) {
                return None;
            }
            let keys: Vec<(Expr, Expr)> = self.keys.iter().filter_map(|key| Some((key.of.get(&table)?.clone(), key.of.get(&subquery)?.clone()))).collect();
            (!keys.is_empty()).then_some(Narrowing { table, subquery, keys })
        };
        pairs.filter_map(narrowing).collect()
    }
}

impl Plan {
    /// Which columns of its tables a plan needs.
    pub fn needed_columns(&self) -> BTreeSet<usize> {
        let Plan::Project { columns, .. } = self else { unreachable!("the front end picks columns at the end") };
        self.clone().keep_columns(&(0..columns.len()).collect())
    }

    /// The same rows, but only those that have a match in another table. Each key is something about that table, and what has to be the
    /// same in the result of this plan. `None` if this can't be known before the rows are grouped or counted.
    pub fn with_matches(&self, origin: Origin, schema: Schema, keys: &[(Expr, Expr)]) -> Option<Plan> {
        let keys: Vec<(&Expr, Expr)> = keys.iter().filter_map(|(outer, own)| Some((outer, self.before_grouping(own.clone())?))).collect();
        if keys.is_empty() {
            return None;
        }
        let mut plan = self.clone();
        let condition = plan.take_filter();
        let (mut inputs, tree) = match plan.source().clone() {
            Plan::Scan { origin, schema } => (vec![JoinInput::Table { origin, schema }], JoinTree::Table(0)),
            Plan::Join { inputs, tree } => (inputs, tree),
            _ => unreachable!("it starts with tables"),
        };
        let first = inputs.iter().map(|input| input.width()).sum::<usize>();
        let on = keys.into_iter().map(|(outer, own)| Expr::compare(Comparison::Eq, own, outer.map_columns(&|column| column + first))).reduce(Expr::and);
        inputs.push(JoinInput::Table { origin, schema });
        let left = match condition {
            Some(condition) => tree.filtered(condition),
            None => tree,
        };
        let tree = JoinTree::Other { kind: JoinKind::Semi, left: Box::new(left), right: Box::new(JoinTree::Table(inputs.len() - 1)), on };
        *plan.source_mut() = Plan::Join { inputs, tree };
        Some(plan)
    }

    /// An expression about the columns of the result, in terms of the tables. `None` if it's about aggregates, or if there's a limit.
    fn before_grouping(&self, expr: Expr) -> Option<Expr> {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => Some(expr),
            Plan::Limit { .. } => None,
            Plan::Filter { input, .. } | Plan::Sort { input, .. } => input.before_grouping(expr),
            Plan::Project { input, columns } => input.before_grouping(expr.with_columns(&|number| columns[number].clone())),
            Plan::Aggregate { input, keys, .. } => {
                let is_about_keys = expr.column_numbers().iter().all(|number| *number < keys.len());
                is_about_keys.then(|| expr.with_columns(&|number| keys[number].clone())).and_then(|expr| input.before_grouping(expr))
            }
        }
    }

    /// Removes the filter right after a table.
    fn take_filter(&mut self) -> Option<Expr> {
        match self {
            Plan::Filter { input, predicate } if matches!(**input, Plan::Scan { .. }) => {
                let predicate = predicate.clone();
                *self = (**input).clone();
                Some(predicate)
            }
            Plan::Scan { .. } | Plan::Join { .. } => None,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.take_filter(),
        }
    }

    /// The rows of a table that pass some conditions, or some of these if there are more than `most`. Only with these of its columns.
    pub fn some_rows(origin: Origin, schema: Schema, conditions: &[Expr], columns: &[usize], most: Option<usize>) -> Plan {
        let columns = columns.iter().map(|number| Expr::column(*number, schema.columns[*number].ty)).collect();
        let rows = Plan::Scan { origin, schema }.filtered(conditions.iter().cloned().reduce(Expr::and));
        let input = if most.is_some() { Plan::Limit { input: Box::new(rows), offset: 0, rows: most } } else { rows };
        Plan::Project { input: Box::new(input), columns }
    }
}
