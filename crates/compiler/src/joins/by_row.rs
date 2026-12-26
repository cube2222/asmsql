//! Groups by the rows of a stored table instead of by its columns:
//!
//! ```text
//! SELECT c.name, c.city, sum(o.price) FROM orders AS o JOIN customers AS c ON o.customer = c.id GROUP BY c.name, c.city
//!
//! groups: SELECT row of c, sum(o.price) ... GROUP BY row of c
//! then:   the name and the city from that row, for each group
//! ```
//!
//! So the strings aren't hashed and compared for every order, groups are smaller, and the columns are only read once for each of them. What
//! comes after the groups can often do without them as well: if only the best ten are needed, that's how many rows still get their columns.
//!
//! Several rows can have the same values. Then all of them count as one of them, see [`GroupedRows::are_different`]. If an outer join finds no
//! match, that's the row that stands for this, which has null everywhere.

use super::{ColumnOf, Finished, Joins, Stage, find, split::plan_over};
use crate::{Aggregate, Column, Expr, ExprKind, Plan, Schema, Type, program::operators};
use std::collections::BTreeSet;

/// A query that is grouped like this, in two parts.
#[derive(Debug)]
pub struct ByRow {
    pub tables: Vec<GroupedRows>,
    /// Up to the groups, and whatever comes after them that needs none of the columns that are left out. The first columns of its result are the
    /// numbers of the rows, in the order of the tables.
    pub(crate) groups: Plan,
    /// The rest, over that result. After its columns come the ones from the tables.
    then: Plan,
    /// For each of the latter, the table and its number there.
    pub(crate) fetched: Vec<(usize, usize)>,
}

/// A table whose rows take the place of some of its columns.
#[derive(Clone, Debug, PartialEq)]
pub struct GroupedRows {
    pub table: usize,
    /// These columns, by their numbers in the table.
    pub columns: Vec<usize>,
    /// Whether no two rows have the same values in all of them. If that isn't known, someone has to find out which ones do.
    pub are_different: bool,
}

/// Finding the rows with the same values takes about as long as grouping them. So there have to be at least this many times as many rows to
/// group. That's from a grid on Graviton5, with 10M rows and tables of 1,000 to 1M, so other CPUs may need another number.
const ENOUGH_ROWS: f64 = 2.0;

impl Joins {
    /// All tables whose rows can take the place of some keys, given the last stage.
    pub fn grouped_rows(&self, last: &Stage, finished: &[Finished]) -> Vec<GroupedRows> {
        let above = operators(&self.rest);
        let [Plan::Aggregate { keys, sets, .. }, ..] = &above[..] else { return vec![] };
        // With several sets, some keys are null for another reason.
        if !sets.is_empty() {
            return vec![];
        }
        let mut all: Vec<GroupedRows> = vec![];
        for key in keys {
            let ExprKind::Column(number) = key.kind else { continue };
            let ColumnOf::Table(table) = self.columns[number] else { continue };
            let column = number - self.tables[table].first;
            // Two floats can be the same although they look different.
            if table == last.table || key.ty.is_float() || !is_stored(finished, table, column) {
                continue;
            }
            match all.iter_mut().find(|rows| rows.table == table) {
                Some(rows) => rows.columns.push(column),
                None => all.push(GroupedRows { table, columns: vec![column], are_different: false }),
            }
        }
        // Whether a part of the key by which rows are looked up is among the keys of the groups. If only inner joins connect the tables, it's the
        // same in all of them.
        let is_grouped = |key: &usize| {
            let is_key = |(table, value): (&usize, &Expr)| matches!(value.kind, ExprKind::Column(column) if keys.contains(&Expr::column(self.tables[*table].first + column, value.ty)));
            self.keys[*key].of.iter().any(is_key)
        };
        for GroupedRows { table, are_different, .. } in &mut all {
            let Finished { stage, most_matches, .. } = find(*table, finished);
            *are_different = self.links.is_empty() && *most_matches <= 1 && stage.keys.iter().all(is_grouped);
        }
        all
    }

    /// Those for which it's worth it, if there are about this many rows to group.
    pub fn worth_grouping(&self, all: Vec<GroupedRows>, rows: f64, finished: &[Finished]) -> Vec<GroupedRows> {
        let has_text = |of: &GroupedRows| of.columns.iter().any(|column| self.tables[of.table].schema.columns[*column].ty.is_text());
        let is_worth_it = |of: &GroupedRows| has_text(of) && (of.are_different || rows >= ENOUGH_ROWS * find(of.table, finished).rows as f64);
        all.into_iter().filter(is_worth_it).collect()
    }

    /// Splits the query.
    pub fn by_row(&self, tables: Vec<GroupedRows>, finished: &[Finished]) -> ByRow {
        let above = operators(&self.rest);
        let [Plan::Aggregate { keys, aggregates, .. }, above @ ..] = &above[..] else { unreachable!("it has groups") };
        let owner = |number: usize| if let ColumnOf::Table(table) = self.columns[number] { Some((table, number - self.tables[table].first)) } else { None };
        // What's the same in all rows of a group then.
        let is_known = |table: usize, column: usize| tables.iter().any(|rows| rows.table == table && (rows.are_different || rows.columns.contains(&column)));
        let is_same = |number: &usize| owner(*number).is_some_and(|(table, column)| is_known(table, column) && is_stored(finished, table, column));
        let is_left_out = |key: &Expr| {
            let columns = key.column_numbers();
            !columns.is_empty() && !key.is_fallible() && columns.iter().all(is_same)
        };
        let rows = tables.iter().map(|rows| Expr::column(self.columns.iter().position(|of| *of == ColumnOf::Row(rows.table)).expect("tables with keys have that"), Type::Int32));
        let (left_out, others): (Vec<&Expr>, Vec<&Expr>) = keys.iter().partition(|key| is_left_out(key));
        let new_keys: Vec<Expr> = rows.chain(others.iter().copied().cloned()).collect();
        let types: Vec<Type> = new_keys.iter().map(|key| key.ty).chain(aggregates.iter().map(Aggregate::ty)).collect();
        let fetched: Vec<Expr> = left_out.iter().flat_map(|key| key.columns()).fold(vec![], |mut all, column| {
            if !all.contains(column) {
                all.push(column.clone());
            }
            all
        });
        let place = |number: usize| -> Expr {
            let at = fetched.iter().position(|column| column.column_number() == number).expect("it's one of them");
            Expr::column(types.len() + at, fetched[at].ty)
        };
        // A column of the groups as they were before.
        let column = |number: usize| -> Expr {
            let moved = |number: usize| Expr::column(number, types[number]);
            match keys.get(number) {
                None => moved(new_keys.len() + number - keys.len()),
                Some(key) if is_left_out(key) => key.with_columns(&place),
                Some(key) => moved(tables.len() + others.iter().position(|other| *other == key).expect("it's still a key")),
            }
        };
        let new = |expr: &Expr| expr.with_columns(&column);

        let needs_fetched = |operator: &Plan| operator.own_exprs().into_iter().any(|expr| new(expr).column_numbers().iter().any(|number| *number >= types.len()));
        let is_possible = |operator: &&&Plan| matches!(operator, Plan::Filter { .. } | Plan::Sort { .. } | Plan::Limit { .. }) && !needs_fetched(operator);
        let first = above.iter().take_while(is_possible).count();
        let groups = Plan::Aggregate { input: Box::new(self.rest.source().clone()), keys: new_keys.clone(), sets: vec![], aggregates: aggregates.clone() };
        let groups = above[..first].iter().fold(groups, |plan, operator| operator.again(plan, &new));
        let columns = types.iter().enumerate().map(|(number, ty)| Expr::column(number, *ty)).collect();
        let (mut then, mut is_about_groups) = (self.rest.source().clone(), true);
        for operator in &above[first..] {
            then = if is_about_groups { operator.again(then, &new) } else { operator.again(then, &Expr::clone) };
            is_about_groups &= !operator.has_own_columns();
        }
        let fetched = fetched.iter().map(|column| owner(column.column_number()).expect("it's from a table")).collect();
        ByRow { tables, groups: Plan::Project { input: Box::new(groups), columns }, then, fetched }
    }

    /// The numbers of rows that a query can be grouped by, for all tables with columns that are keys.
    pub(super) fn with_rows(mut self) -> Joins {
        let owner = |key: &Expr| if let ExprKind::Column(number) = key.kind && let ColumnOf::Table(table) = self.columns[number] { Some(table) } else { None };
        let tables: BTreeSet<usize> = match operators(&self.rest)[..] {
            [Plan::Aggregate { keys, .. }, ..] => keys.iter().filter_map(owner).collect(),
            _ => BTreeSet::new(),
        };
        self.columns.extend(tables.into_iter().map(ColumnOf::Row));
        self
    }
}

/// Whether the values of a column are there. They aren't if all of them are known to be the same, and then it costs nothing to have it as a key.
fn is_stored(finished: &[Finished], table: usize, column: usize) -> bool {
    find(table, finished).columns.contains_key(&column)
}

impl ByRow {
    /// The columns of the groups. More is known about them once these are finished.
    pub fn columns(&self) -> Vec<Column> {
        let Plan::Project { columns, .. } = &self.groups else { unreachable!("it picks columns at the end") };
        columns.iter().map(|column| Column::new("", column.ty, true)).collect()
    }

    /// The second part, over a table with the groups and the columns from the tables.
    pub(crate) fn then_over(&self, schema: Schema) -> Plan {
        plan_over(&self.then, schema, std::iter::empty())
    }
}
