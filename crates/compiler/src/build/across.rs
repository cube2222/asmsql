//! Conditions about several tables, such as `a.x < b.y`, and keys that were left out because the joins form a cycle.
//!
//! They are checked as soon as a row has a single match in each of these tables. Then that's one more filter, which runs after the
//! lookups. If there can be several matches, it's too early for that, and they have to wait until these are copied at the end.

use super::{Table, joins::find, steps::Steps};
use crate::{Comparison, Expr, ExprKind, Finished, Input, JoinedColumn, JoinedValue, Joins, Pipeline, PipelineColumn, Schema, Stage, Step};
use std::collections::BTreeSet;

impl Joins {
    /// The tables in which every row of a stage has exactly one match, and its own one.
    fn single(&self, stage: &Stage, finished: &[Finished]) -> BTreeSet<usize> {
        let others = stage.lookups.iter().map(|table| find(*table, finished)).filter(|other| other.most_matches <= 1);
        others.flat_map(|other| self.single(&other.stage, finished)).chain([stage.table]).collect()
    }

    fn tables_of(&self, expr: &Expr) -> BTreeSet<usize> {
        expr.column_numbers().into_iter().map(|column| self.owner(column)).collect()
    }

    /// Whether a condition was checked once a stage is done, by itself or by one below it.
    fn is_checked(&self, condition: &Expr, stage: &Stage, finished: &[Finished]) -> bool {
        // Only rows that have a match everywhere may cause an error. And text is only put together in a query's last stage, if it's from
        // several tables, or compared with something in another one.
        !condition.is_fallible() && !condition.has_concat() && self.tables_of(condition).is_subset(&self.single(stage, finished))
    }

    /// The tables below a stage, and its own one, that may still have other values of a key. The first one is always the stage's own
    /// if it has the key. Also returns the conditions for all that it can compare.
    fn different(&self, key: usize, stage: &Stage, finished: &[Finished]) -> (Vec<usize>, Vec<Expr>) {
        let of = &self.keys[key].of;
        let mut tables = Vec::from_iter(of.contains_key(&stage.table).then_some(stage.table));
        for table in &stage.lookups {
            let other = &find(*table, finished).stage;
            let is_same = |below: &usize| below == table && other.keys.contains(&key);
            tables.extend(self.different(key, other, finished).0.into_iter().filter(|below| !is_same(below)));
        }
        let single = self.single(stage, finished);
        let is_early = !of.values().any(Expr::has_concat);
        let Some(at) = tables.iter().position(|table| is_early && single.contains(table)) else { return (tables, vec![]) };
        let first = tables.remove(at);
        let (compared, left): (Vec<usize>, Vec<usize>) = tables.into_iter().partition(|table| single.contains(table));
        ([&[first], &left[..]].concat(), compared.into_iter().map(|other| self.is_same_key(key, first, other)).collect())
    }

    fn is_same_key(&self, key: usize, a: usize, b: usize) -> Expr {
        let [a, b] = [a, b].map(|table| self.among_all(table, &self.keys[key].of[&table]));
        Expr::compare(Comparison::Eq, a, b)
    }

    /// The conditions that a stage checks, for the columns of all tables.
    fn checks(&self, stage: &Stage, finished: &[Finished]) -> Vec<Expr> {
        let below = |condition: &Expr| stage.lookups.iter().any(|table| self.is_checked(condition, &find(*table, finished).stage, finished));
        let others = self.others.iter().filter(|condition| self.is_checked(condition, stage, finished) && !below(condition));
        others.cloned().chain((0..self.keys.len()).flat_map(|key| self.different(key, stage, finished).1)).collect()
    }

    /// The conditions that are left for the end.
    pub(super) fn left_for_the_end(&self, last: &Stage, finished: &[Finished]) -> Vec<Expr> {
        let stages = || finished.iter().map(|finished| &finished.stage).chain([last]);
        let others = self.others.iter().filter(|condition| !stages().any(|stage| self.is_checked(condition, stage, finished)));
        let keys = (0..self.keys.len()).flat_map(|key| {
            let (tables, _) = self.different(key, last, finished);
            tables[1..].iter().map(|other| self.is_same_key(key, tables[0], *other)).collect::<Vec<_>>()
        });
        others.cloned().chain(keys).collect()
    }

    /// The columns that something needs after the stage: the rest of the query, a condition, or comparing a key.
    pub(super) fn needed_later(&self, stage: &Stage, finished: &[Finished]) -> BTreeSet<usize> {
        let first = self.tables[stage.table].first;
        let range = first..first + self.tables[stage.table].schema.columns.len();
        let later = self.others.iter().filter(|condition| !self.is_checked(condition, stage, finished));
        let of_conditions = later.flat_map(|condition| condition.column_numbers());
        let mut needed: BTreeSet<usize> = self.needed.iter().copied().chain(of_conditions).filter(|column| range.contains(column)).map(|column| column - first).collect();
        let below = self.below(stage, finished);
        for key in &self.keys_of(stage.table) - &stage.keys {
            let of = &self.keys[key].of;
            let is_done = self.different(key, stage, finished).0.len() == 1 && of.keys().all(|table| below.contains(table));
            if !is_done {
                needed.append(&mut of[&stage.table].column_numbers());
            }
        }
        needed
    }

    /// All tables that are looked up by a stage or by those below it, and its own one.
    fn below(&self, stage: &Stage, finished: &[Finished]) -> BTreeSet<usize> {
        stage.lookups.iter().flat_map(|table| self.below(&find(*table, finished).stage, finished)).chain([stage.table]).collect()
    }

    /// Adds the filters for what a stage can check. Everything else that needs columns or lookups has to be there already. `schema` has
    /// the columns of all tables, with what's known about them in rows that have a match in all lookups.
    pub(super) fn add_checks(&self, table: &mut Table, stage: &Stage, finished: &[Finished], schema: &Schema) {
        let known = |number: usize| schema.columns[number].bounds();
        let conditions: Vec<Expr> = self.checks(stage, finished).iter().map(|condition| condition.simplified(&known)).collect();
        let is_own = |expr: &Expr| self.owner(first_column(expr)) == stage.table;
        let within = |expr: &Expr| expr.map_columns(&|column| column - self.tables[stage.table].first);
        // The numbers of all others depend on how many columns the table has.
        for value in conditions.iter().flat_map(|condition| condition.inputs()).flat_map(values).filter(|value| is_own(value)) {
            table.column(&within(value));
        }
        for condition in conditions {
            let mut steps = Steps::default();
            steps.keep(&condition, &mut |steps, input| {
                let mut position = |value: &Expr| if is_own(value) { table.column(&within(value)) } else { self.stored_value(table, stage, finished, value) };
                let (column, rest) = match &input.kind {
                    ExprKind::Compare { op, left, right } => {
                        let sides = [position(left), position(right)];
                        (table.joined_position(JoinedColumn { value: JoinedValue::Comparison(*op, sides), ty: input.ty.stored(), nullable: true }), false)
                    }
                    ExprKind::Rest(text) => (position(text), true),
                    _ => (position(input), false),
                };
                steps.add_bounded(input.bounds(&known), |out| Step::Column { out, column, rest })
            });
            steps.push(Step::Buffer { hash: None });
            let others = table.lookups.iter().map(|_| PipelineColumn::plain(crate::ColumnType::Int32, false));
            let joined = table.joined.iter().map(|column| PipelineColumn::plain(column.ty, column.nullable));
            let columns = table.columns.iter().cloned().chain(others).chain(joined).collect();
            table.filters.push(Pipeline { columns, loops: vec![steps.build(Input::Batch)], ..Pipeline::default() });
        }
    }

    /// The position of a column of a stored table, or of a function of one.
    fn stored_value(&self, table: &mut Table, stage: &Stage, finished: &[Finished], value: &Expr) -> usize {
        let column = first_column(value);
        let owner = self.owner(column);
        let (mut functions, mut of) = (vec![], value);
        while let ExprKind::OfText { function, value } = &of.kind {
            functions.insert(0, function.clone());
            of = value;
        }
        let rows = self.stored_rows(table, stage, finished, owner);
        let number = column - self.tables[owner].first;
        let nullable = find(owner, finished).columns[&number].nullable;
        // Results of functions can be narrower than their type.
        let ty = functions.last().map_or(value.ty.stored(), |function| function.stored());
        table.joined_position(JoinedColumn { value: JoinedValue::Column { rows, table: owner, column: number, functions }, ty, nullable })
    }

    /// The position of the rows of a stored table that match.
    fn stored_rows(&self, table: &mut Table, stage: &Stage, finished: &[Finished], other: usize) -> usize {
        if let Some(lookup) = stage.lookups.iter().position(|table| *table == other) {
            return table.columns.len() + lookup;
        }
        // Another one has stored them.
        let parent = finished.iter().find(|finished| finished.stage.lookups.contains(&other)).expect("something looks it up");
        let rows = self.stored_rows(table, stage, finished, parent.stage.table);
        let value = JoinedValue::Match { rows, table: parent.stage.table, other };
        table.joined_position(JoinedColumn { value, ty: crate::ColumnType::Int32, nullable: false })
    }
}

/// The columns, or functions of one, that an input is about. See [`Expr::inputs`].
fn values(input: &Expr) -> Vec<&Expr> {
    match &input.kind {
        ExprKind::Compare { left, right, .. } => vec![left, right],
        ExprKind::Rest(text) => vec![text],
        _ => vec![input],
    }
}

fn first_column(value: &Expr) -> usize {
    *value.column_numbers().first().expect("it's about a column")
}

impl Table<'_> {
    fn joined_position(&mut self, column: JoinedColumn) -> usize {
        let number = self.joined.iter().position(|other| *other == column).unwrap_or_else(|| {
            self.joined.push(column);
            self.joined.len() - 1
        });
        self.columns.len() + self.lookups.len() + number
    }
}
