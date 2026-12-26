//! Filters a subquery by a table of the query around it.
//!
//! ```text
//! SELECT ... FROM part, lineitem WHERE p_brand = 'Brand#23' AND l_quantity < (SELECT avg(l_quantity) FROM lineitem WHERE l_partkey = p_partkey)
//!
//! part with the condition  →  its keys filter `lineitem`  →  the averages for these parts  →  the join with the other tables
//! ```
//!
//! That's only worth it if few rows of the table are left. Whoever runs the plan decides that.

use crate::{Comparison, Expr, JoinInput, JoinKind, JoinTree, Joins, Origin, Plan, Schema, Type};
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
            let keys = self.keys.iter().filter_map(|key| Some((key.of.get(&table)?.clone(), key.of.get(&subquery)?.clone())));
            // The subquery itself may rule out the rows for which one fails.
            let keys: Vec<(Expr, Expr)> = keys.filter(|(_, of_subquery)| !of_subquery.is_fallible()).collect();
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
    /// same in the result of this plan. `is_null_same` says whether null has a match in null. Returns `None` if this can't be known before the
    /// rows are grouped or counted.
    pub fn with_matches(&self, origin: Origin, schema: Schema, keys: &[(Expr, Expr)], is_null_same: bool) -> Option<Plan> {
        let own = |own: &Expr| self.before_grouping(own.clone()).filter(|own| !own.columns().is_empty());
        let keys: Vec<(&Expr, Expr)> = keys.iter().filter_map(|(outer, key)| Some((outer, own(key)?))).collect();
        if keys.is_empty() {
            return None;
        }
        let mut plan = self.clone();
        let condition = plan.take_filter();
        let (mut inputs, tree) = match plan.source().clone() {
            Plan::Scan { origin, schema } => (vec![JoinInput::Table { origin, schema, keeps_order: false }], JoinTree::Table(0)),
            Plan::Join { inputs, tree } => (inputs, tree),
            _ => unreachable!("it starts with tables"),
        };
        let first = inputs.iter().map(|input| input.width()).sum::<usize>();
        let same = |(outer, own): (&Expr, Expr)| {
            let [own, outer] = [own, outer.map_columns(&|column| column + first)].map(Expr::ordered);
            let are_null = own.clone().is_null().and(outer.clone().is_null());
            let same = if own.ty.is_text() { Expr::compare_texts(Comparison::Eq, own, outer) } else { Expr::compare(Comparison::Eq, own, outer) };
            if is_null_same { same.or(are_null) } else { same }
        };
        let on = keys.into_iter().map(same).reduce(Expr::and);
        inputs.push(JoinInput::Table { origin, schema, keeps_order: false });
        let left = match condition {
            Some(condition) => tree.filtered(condition),
            None => tree,
        };
        let tree = JoinTree::Other { kind: JoinKind::Semi, left: Box::new(left), right: Box::new(JoinTree::Table(inputs.len() - 1)), on };
        *plan.source_mut() = Plan::Join { inputs, tree };
        Some(plan)
    }

    /// An expression about the columns of the result, in terms of the tables. `None` if it's about aggregates or window functions, or if there's a
    /// limit.
    fn before_grouping(&self, expr: Expr) -> Option<Expr> {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => Some(expr),
            Plan::Limit { .. } => None,
            Plan::Filter { input, .. } | Plan::Sort { input, .. } => input.before_grouping(expr),
            Plan::Project { input, columns } => input.before_grouping(expr.with_columns(&|number| columns[number].clone())),
            Plan::Aggregate { input, keys, sets, .. } => {
                let is_about_keys = expr.column_numbers().iter().all(|number| *number < keys.len() && sets.iter().all(|set| set.contains(number)));
                is_about_keys.then(|| expr.with_columns(&|number| keys[number].clone())).and_then(|expr| input.before_grouping(expr))
            }
            Plan::Window { input, .. } => self.about_partitions(&expr).and_then(|expr| input.before_grouping(expr)),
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
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } | Plan::Window { input, .. } | Plan::Sort { input, .. } | Plan::Limit { input, .. } | Plan::Project { input, .. } => input.take_filter(),
        }
    }

    /// The rows of a table that pass some conditions, or some of these if there are more than `most`. Only with these of its columns.
    pub fn some_rows(origin: Origin, schema: Schema, conditions: &[Expr], columns: &[usize], most: Option<usize>) -> Plan {
        let mut columns: Vec<Expr> = columns.iter().map(|number| Expr::column(*number, schema.columns[*number].ty)).collect();
        if columns.is_empty() {
            // Then only the number of rows matters, but a row can't be empty.
            columns.push(Expr::constant(1, Type::Int32));
        }
        let rows = Plan::Scan { origin, schema }.filtered(conditions.iter().cloned().reduce(Expr::and));
        let input = if most.is_some() { Plan::Limit { input: Box::new(rows), offset: 0, rows: most } } else { rows };
        Plan::Project { input: Box::new(input), columns }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Column, Known, Program, Statement};

    /// All tables have the numbers `k` and `x`. Also returns the names of the tables.
    fn program(sql: &str) -> (Program, Vec<String>) {
        let statement = Statement::new(sql).unwrap();
        let columns = ["k", "x"].map(|name| Column::new(name, Type::Int64, true)).to_vec();
        let schemas = vec![Schema { most_rows: 100, estimated_rows: 100, columns, unsupported: vec![] }; statement.tables().len()];
        (statement.program(&schemas, &Known::default()).unwrap(), statement.tables().to_vec())
    }

    #[test]
    fn tables_that_can_filter_a_subquery() {
        let found = |rest: &str| {
            let (program, names) = program(&format!("SELECT a.x, (SELECT max(x) FROM b WHERE b.k = a.k) {rest}"));
            let plan = &program.queries[program.root].plan;
            let tables = plan.tables();
            let narrowings = Joins::new(plan, !0, true).unwrap().unwrap().narrowings(&|table| matches!(tables[table].0, Origin::Query(_)));
            let mut found: Vec<&str> = narrowings.iter().map(|narrowing| if let Origin::Table(number) = tables[narrowing.table].0 { &names[*number][..] } else { panic!("{narrowing:?}") }).collect();
            found.sort();
            found.join(" ")
        };
        assert_eq!(found("FROM a"), "a");
        assert_eq!(found("FROM a JOIN c ON a.k = c.k"), "a c");
        assert_eq!(found("FROM a JOIN c ON a.x = c.x"), "a");
        assert_eq!(found("FROM a WHERE EXISTS (SELECT * FROM c WHERE c.k = a.k)"), "a c");
        // Rows of `a` without a match in these still need the subquery.
        assert_eq!(found("FROM a LEFT JOIN c ON a.k = c.k"), "a");
        assert_eq!(found("FROM a WHERE NOT EXISTS (SELECT * FROM c WHERE c.k = a.k)"), "a");
        assert_eq!(found(", EXISTS (SELECT * FROM c WHERE c.k = a.k) FROM a"), "a");
    }

    #[test]
    fn where_matches_are_looked_up() {
        let schema = Schema::unknown([("0".to_string(), Type::Int64)].into_iter());
        let filtered = |sql: &str, column: usize| {
            let (mut program, _) = program(sql);
            let key = Expr::column(0, Type::Int64);
            program.queries.swap_remove(program.root).plan.with_matches(Origin::Known((0, 0)), schema.clone(), &[(key, Expr::column(column, Type::Int64))], false)
        };
        let plan = filtered("SELECT k, max(x) FROM b WHERE x > 5 GROUP BY k", 0).unwrap();
        let Plan::Join { inputs, tree: JoinTree::Other { kind: JoinKind::Semi, left, right, on: Some(on) } } = plan.source() else { panic!("{plan:?}") };
        assert_eq!((inputs.len(), &**right), (2, &JoinTree::Table(1)));
        assert_eq!(*on, Expr::compare(Comparison::Eq, Expr::column(0, Type::Int64), Expr::column(2, Type::Int64)));
        let condition = Expr::compare(Comparison::Gt, Expr::column(1, Type::Int64), Expr::constant(5, Type::Int64));
        assert_eq!(**left, JoinTree::Table(0).filtered(condition));
        // The filter isn't there a second time.
        assert!(matches!(&plan, Plan::Project { input, .. } if matches!(&**input, Plan::Aggregate { input, .. } if matches!(**input, Plan::Join { .. }))), "{plan:?}");

        assert!(filtered("SELECT x + 1, k FROM b", 1).is_some());
        // Which rows count for these has to be decided first.
        assert_eq!(filtered("SELECT k, max(x) FROM b GROUP BY k", 1), None);
        assert_eq!(filtered("SELECT k FROM b ORDER BY x LIMIT 5", 0), None);
        // Only if all sets have the key. Otherwise, some groups are also about rows without a match.
        assert!(filtered("SELECT k, x, count(*) FROM b GROUP BY GROUPING SETS ((k, x), (k))", 0).is_some());
        assert_eq!(filtered("SELECT k, x, count(*) FROM b GROUP BY GROUPING SETS ((k, x), (k))", 1), None);
        assert_eq!(filtered("SELECT k, count(*) FROM b GROUP BY ROLLUP (k)", 0), None);
    }
}
