//! Joins the tables of a subquery directly, instead of storing its rows first:
//!
//! ```text
//! WITH t AS (SELECT a.x, b.y FROM a JOIN b ON a.k = b.k) SELECT ... FROM t JOIN c ON t.x = c.x
//!
//! before: the rows of query 1, which joins a and b, joined with c
//! after:  a, b and c in a single join
//! ```
//!
//! Then the best order can be any one of these tables, and only rows that are needed in the end are looked up. If the result is used several times, that
//! has to be weighed against calculating it only once.

use super::Planner;
use crate::{Expr, JoinInput, JoinTree, Origin, Plan, Side, Type, plan::Numbering};
use std::collections::BTreeSet;

/// Joins with more tables than this don't take in others that are used several times. Otherwise, each level of nested subqueries could double how many there
/// are.
const MOST_TABLES: usize = 12;

impl Planner<'_> {
    /// Does that for all results that only this query reads.
    pub(super) fn join_directly(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let Plan::Join { .. } = plan.source() else { return false };
        let inner: Vec<usize> = plan.queries().into_iter().filter(|inner| self.uses(*inner) == 1 && self.can_be_joined(*inner)).collect();
        inner.into_iter().fold(false, |is_better, inner| self.join_tables_of(inner, number) | is_better)
    }

    /// The same for a result that several others read, if each of them only needs few of its rows.
    pub(super) fn join_each_time(&mut self, number: usize) -> bool {
        if !self.can_be_joined(number) || self.uses(number) < 2 || !self.all_need_few_rows(number) {
            return false;
        }
        self.order().into_iter().fold(false, |is_better, reader| self.join_tables_of(number, reader) | is_better)
    }

    /// Whether others could read the tables of a query, instead of its result.
    fn can_be_joined(&self, number: usize) -> bool {
        let query = &self.program.queries[number];
        // It isn't certain that a join only calculates the columns of a side for rows that it needs.
        let can_fail = query.plan.tables().iter().any(|(origin, _)| matches!(origin, Origin::Union { sides, .. } if sides.iter().any(Side::can_fail)));
        !can_fail && query.first_of_each.is_none() && !query.is_repeated && query.numbered.is_none() && !self.states[number].is_separate && !self.is_fixed(number) && query.plan.is_about_rows()
    }

    /// Puts the tables of a query into the joins of another one, wherever that reads its result.
    fn join_tables_of(&mut self, number: usize, reader: usize) -> bool {
        let (query, plan) = (&self.program.queries[number], &self.program.queries[reader].plan);
        let mut new = None;
        loop {
            let Plan::Join { inputs, .. } = new.as_ref().unwrap_or(plan).source() else { break };
            let is_it = |input: &JoinInput| if let JoinInput::Table { origin, keeps_order, .. } = input { (*origin == Origin::Query(number)).then_some(*keeps_order) } else { None };
            let Some((input, keeps_order)) = inputs.iter().enumerate().find_map(|(input, of)| Some((input, is_it(of)?))) else { break };
            let Some(joined) = new.as_ref().unwrap_or(plan).with_tables_of(input, &query.plan, &query.all_columns(), keeps_order) else { break };
            new = Some(joined);
        }
        let (Some(plan), can_fail) = (new, query.can_fail_without_reason) else { return false };
        self.set_plan(reader, plan);
        let reader = &mut self.program.queries[reader];
        reader.can_fail_without_reason = reader.can_fail_without_reason.or(can_fail);
        true
    }

    /// Whether everything that reads the result of a query joins it with a filtered table, so that only some of the rows are needed each time. If one of them
    /// needs all rows, they have to be calculated in any case.
    fn all_need_few_rows(&self, number: usize) -> bool {
        self.order().into_iter().all(|reader| {
            let plan = &self.program.queries[reader].plan;
            let tables = plan.tables();
            let read: Vec<usize> = (0..tables.len()).filter(|table| tables[*table].0.queries().contains(&number)).collect();
            if read.is_empty() {
                return true;
            }
            if tables.len() + read.len() * self.program.queries[number].plan.tables().len() > MOST_TABLES {
                return false;
            }
            let Some(connections) = &self.states[reader].connections else { return false };
            let is_filtered = |table: usize| matches!(tables[table].0, Origin::Table(_)) && !connections.tables[table].filter.is_empty();
            read.into_iter().all(|read| *tables[read].0 == Origin::Query(number) && (0..tables.len()).any(|table| is_filtered(table) && connections.can_narrow(table, read)))
        })
    }
}

impl Plan {
    /// Whether it only joins and filters tables, and calculates something for each row.
    pub(super) fn is_about_rows(&self) -> bool {
        match self {
            Plan::Scan { .. } | Plan::Join { .. } => true,
            Plan::Filter { input, .. } | Plan::Project { input, .. } => input.is_about_rows(),
            _ => false,
        }
    }

    /// The same join with the tables of another plan in place of an input, which has been the result of that. `columns` are the ones of this result. `None` if
    /// that's not possible.
    fn with_tables_of(&self, input: usize, inner: &Plan, columns: &[Expr], keeps_order: bool) -> Option<Plan> {
        let Plan::Join { inputs, tree } = self.source() else { unreachable!("it's a join") };
        let (mut own_inputs, own_tree) = match inner.source().clone() {
            Plan::Scan { origin, facts } => (vec![JoinInput::Table { origin, facts, keeps_order }], JoinTree::Table(0)),
            Plan::Join { .. } if keeps_order => return None,
            Plan::Join { inputs, tree } => (inputs, tree),
            _ => unreachable!("it starts with tables"),
        };
        let own_tree = match inner.table_filter() {
            Some(filter) => own_tree.filtered(filter.clone()),
            None => own_tree,
        };
        // A table that has a row whenever there's one of the result.
        let always = own_tree.table_of_all_rows()?;
        let before = Numbering::new(inputs);
        let removed = before.columns_of(input);
        let (first_input, first_column) = (inputs.len() - 1, before.end().1 - removed.len());
        let own = Numbering::new(&own_inputs);
        let own_end = own.end().1;
        let is_optional = tree.can_miss(input);
        // The column that says whether something has a match is never null.
        let of_tables: Vec<bool> = (0..own_end).map(|column| matches!(own_inputs[own.owner(column)], JoinInput::Table { .. })).collect();
        let needs_presence = |value: &Expr| is_optional && !value.is_null_without(&|column| of_tables[column]);
        let presence = columns.iter().any(needs_presence).then(|| {
            own_inputs.push(JoinInput::Present(always));
            Expr::column(first_column + own_end, Type::Boolean)
        });
        let value = |number: usize, is_optional: bool| {
            let own = columns[number].map_columns(&|column| first_column + column);
            if is_optional && needs_presence(&columns[number]) { Expr::case(presence.clone().expect("one needs it"), own, Expr::null(columns[number].ty)) } else { own }
        };

        let new_input = |other: usize| if other == input { first_input + always } else { other - (other > input) as usize };
        // Where there may be no row, values are null then.
        let change = |expr: &Expr, is_optional: bool| expr.with_columns(&|column| {
            if removed.contains(&column) {
                return value(column - removed.start, is_optional);
            }
            Expr::column(if column < removed.start { column } else { column - removed.len() }, before.type_of(column))
        });
        let others = inputs.iter().enumerate().filter(|(number, _)| *number != input).map(|(_, other)| other.with_table(new_input));
        let new_inputs = others.chain(own_inputs.iter().map(|own| own.with_table(|table| first_input + table))).collect();
        let mut new_tree = tree.changed_around(input, &|other| if other == input { usize::MAX } else { new_input(other) }, &change);
        let own_tree = own_tree.renumbered(&|own| first_input + own, &|column| first_column + column);
        new_tree.replace(&BTreeSet::from([usize::MAX]), &own_tree);
        Some(self.over_tables(Plan::Join { inputs: new_inputs, tree: new_tree }, &|expr| change(expr, is_optional)))
    }
}

impl JoinTree {
    /// A table that every row of the result has a row of. `None` if there's none.
    fn table_of_all_rows(&self) -> Option<usize> {
        match self {
            JoinTree::Table(input) => Some(*input),
            JoinTree::Inner { parts, .. } => parts.iter().find_map(JoinTree::table_of_all_rows),
            JoinTree::Other { kind, .. } if kind.keeps_right() => None,
            JoinTree::Other { left, .. } => left.table_of_all_rows(),
        }
    }

    /// Like [`Self::changed`], but `expr` also gets to know whether there can be rows without one of a table where a condition is checked.
    fn changed_around(&self, table: usize, input: &dyn Fn(usize) -> usize, expr: &dyn Fn(&Expr, bool) -> Expr) -> JoinTree {
        let part = |part: &JoinTree| part.changed_around(table, input, expr);
        match self {
            JoinTree::Table(_) => self.changed(input, &Expr::clone),
            JoinTree::Inner { parts, on } => {
                let is_optional = parts.iter().any(|part| part.can_miss(table));
                JoinTree::Inner { parts: parts.iter().map(part).collect(), on: on.as_ref().map(|on| expr(on, is_optional)) }
            }
            JoinTree::Other { kind, left, right, on } => {
                let is_optional = left.can_miss(table) || right.can_miss(table);
                let (left, right) = (Box::new(part(left)), Box::new(part(right)));
                // Only its own condition and inputs are left to change.
                let own = JoinTree::Other { kind: kind.clone(), left: Box::default(), right: Box::default(), on: on.clone() };
                let JoinTree::Other { kind, on, .. } = own.changed(input, &|on| expr(on, is_optional)) else { unreachable!("it's still the same kind") };
                JoinTree::Other { kind, left, right, on }
            }
        }
    }

    /// Whether there can be rows without a row of a table, as far as something after the joins is about that.
    pub(super) fn can_miss(&self, table: usize) -> bool {
        match self {
            JoinTree::Table(_) => false,
            JoinTree::Inner { parts, .. } => parts.iter().any(|part| part.can_miss(table)),
            JoinTree::Other { kind, left, right, .. } => {
                let is_right = right.tables().contains(&table);
                let is_added = kind.can_miss_right() && is_right || kind.keeps_right() && !is_right;
                is_added && (is_right || left.tables().contains(&table)) || left.can_miss(table) || right.can_miss(table)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{JoinInput, Plan, optimizer::tests::program};

    /// How many tables the statement joins at once, and how many queries there are.
    fn tables(sql: &str) -> (usize, usize) {
        let program = program(sql);
        let Plan::Join { inputs, .. } = program.queries[program.root].plan.source() else { panic!("{program:?}") };
        let mut needed = vec![program.root];
        let mut next = 0;
        while let Some(query) = needed.get(next).copied() {
            needed.extend(program.queries[query].plan.queries().into_iter().filter(|query| !needed.contains(query)).collect::<std::collections::BTreeSet<_>>());
            next += 1;
        }
        (inputs.iter().filter(|input| matches!(input, JoinInput::Table { .. })).count(), needed.len())
    }

    #[test]
    fn tables_of_subqueries_are_joined_directly() {
        let with = |select: &str| tables(&format!("WITH t AS (SELECT a.k, b.x FROM a JOIN b ON a.k = b.k WHERE a.x > 5) {select}"));
        assert_eq!(with("SELECT count(*) FROM t JOIN c ON t.x = c.x"), (3, 1));
        assert_eq!(with("SELECT count(*) FROM c LEFT JOIN t ON t.x = c.x"), (3, 1));
        // It's only calculated once.
        assert_eq!(with("SELECT count(*) FROM t JOIN t AS u ON t.x = u.x"), (2, 2));
        assert_eq!(with("SELECT count(*) FROM t JOIN t AS u ON t.x = u.x JOIN c ON c.k = t.k WHERE c.x = 1"), (3, 2));
        // Only a few of the rows are needed each time.
        assert_eq!(with("SELECT count(*) FROM t JOIN c ON c.x = t.x JOIN t AS u ON u.k = c.k WHERE c.x = 1"), (5, 1));
    }
}
