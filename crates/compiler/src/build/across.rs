//! Conditions about several tables, such as `a.x < b.y`, and keys that were left out because the joins form a cycle.
//!
//! They are checked as soon as a row has a single match in each of these tables. Then that's one more filter, which runs after the
//! lookups. If there can be several matches, it's too early for that, and they have to wait until these are copied at the end. For tables on the right of an outer join,
//! it's enough to know that there's one match at most: the stored row that stands for no match has null everywhere.
//!
//! A key that was left out can also be a part of the key for another table. In `a.store = s.store AND b.store = t.store AND s.id = t.id AND a.week = b.week`, the rows of `b` are stored by
//! the week and the id of their store in `t`. Then `a` first looks up its own store in `s`, and that one's id and the week in `b`. See [`Progress`](crate::Progress).

use super::{Table, keys::key_rows, steps::Steps};
use crate::{Bounds, ColumnType, Comparison, Expr, ExprKind, Facts, Finished, Input, JoinedColumn, JoinedValue, Joins, KeyRows, LinkKind, Pipeline, PipelineColumn, Stage, Step, Type, Value, optimizer::joins::find};
use std::collections::BTreeSet;

impl Joins {
    /// The tables that a row of a stage has been joined with by inner joins.
    fn joined(&self, stage: &Stage, finished: &[Finished]) -> Vec<usize> {
        let children = self.children(stage, finished).into_iter();
        children.filter(|table| self.tables[*table].side == self.tables[stage.table].side).collect()
    }

    /// The tables in which every row of a stage has exactly one match, and its own one. Those that an outer join adds are in there as well, where it's one at most.
    fn single(&self, stage: &Stage, finished: &[Finished]) -> BTreeSet<usize> {
        let is_joined = |table: &usize| self.tables[*table].side == self.tables[stage.table].side || self.is_added(stage.table, *table);
        let others = self.children(stage, finished).into_iter().filter(is_joined).map(|table| find(table, finished)).filter(|other| other.most_matches <= 1);
        others.flat_map(|other| self.single(&other.stage, finished)).chain([stage.table]).collect()
    }

    /// Whether an outer join adds the rows of a table to those of another one that looks them up, so that these know their match from then on.
    fn is_added(&self, own: usize, other: usize) -> bool {
        self.link_between(own, other).map(|link| &self.links[link]).is_some_and(|link| {
            // For an `ASOF JOIN`, the left table can also be stored first, and get its matches later. Then nothing could check the condition when it was stored.
            let is_outer = matches!(link.kind, LinkKind::Left | LinkKind::Single);
            // The rest is only checked when the matches are copied.
            is_outer && link.right == other && (link.rest.is_empty() || !link.kind.adds_all())
        })
    }

    pub(super) fn tables_of(&self, expr: &Expr) -> BTreeSet<usize> {
        expr.column_numbers().into_iter().map(|column| self.owner(column)).collect()
    }

    /// Whether a condition was checked once a stage is done, by itself or by one below it.
    pub(super) fn is_checked(&self, condition: &Expr, stage: &Stage, finished: &[Finished]) -> bool {
        // Text is only put together in a query's last stage, if it's from several tables, or compared with something in another one.
        !condition.has_made() && self.tables_of(condition).is_subset(&self.single(stage, finished))
    }

    /// The tables below a stage, and its own one, that may still have other values of a key. The first one is always the stage's own
    /// if it has the key. Also returns the conditions for all that it can compare.
    fn different(&self, key: usize, stage: &Stage, finished: &[Finished]) -> (Vec<usize>, Vec<Expr>) {
        // On the right side of a link, there's nothing left to compare.
        if self.tables[stage.table].side.is_some() || self.keys[key].is_constant {
            return (vec![stage.table], vec![]);
        }
        let of = &self.keys[key].of;
        let mut tables = Vec::from_iter(of.contains_key(&stage.table).then_some(stage.table));
        for table in self.joined(stage, finished) {
            let other = &find(table, finished).stage;
            // If it was looked up by this key, its first value is the same.
            let is_same = other.keys.contains(&key);
            tables.extend(self.different(key, other, finished).0.into_iter().skip(is_same as usize));
        }
        let single = self.single(stage, finished);
        let is_early = !of.values().any(Expr::has_made);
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
    pub(super) fn checks(&self, stage: &Stage, finished: &[Finished]) -> Vec<Expr> {
        // What an earlier stage of the same table has checked.
        let before = stage.again.then(|| self.all_checks(&find(stage.table, finished).stage, finished)).unwrap_or_default();
        self.all_checks(stage, finished).into_iter().filter(|condition| !before.contains(condition)).collect()
    }

    /// The same, also those that an earlier stage of the same table has checked already.
    fn all_checks(&self, stage: &Stage, finished: &[Finished]) -> Vec<Expr> {
        let below = |condition: &Expr| self.joined(stage, finished).into_iter().any(|table| self.is_checked(condition, &find(table, finished).stage, finished));
        // A row that an outer join adds has to be found before a condition leaves it out. Otherwise, there would be no match instead.
        let outer = self.outer.iter().filter(|_| self.tables[stage.table].side.is_none());
        let others = self.others.iter().chain(outer).filter(|condition| self.is_checked(condition, stage, finished) && !below(condition));
        others.cloned().chain((0..self.keys.len()).flat_map(|key| self.different(key, stage, finished).1)).collect()
    }

    /// Whether some stage checks a condition, also the last one.
    pub(super) fn is_checked_before_the_end(&self, condition: &Expr, last: &Stage, finished: &[Finished]) -> bool {
        let mut stages = finished.iter().map(|finished| &finished.stage).chain([last]).filter(|stage| self.tables[stage.table].side.is_none());
        stages.any(|stage| self.is_checked(condition, stage, finished))
    }

    /// The conditions that are left for the end. `covered` are those that hold anyway, because of how matches are copied.
    pub(super) fn left_for_the_end(&self, last: &Stage, finished: &[Finished], covered: &[Expr]) -> Vec<Expr> {
        let others = self.others.iter().chain(&self.outer).filter(|condition| !self.is_checked_before_the_end(condition, last, finished) && !covered.contains(condition));
        // If the right side of a link comes last, everything else is below the table that it looks up.
        let last = if self.tables[last.table].side.is_some() { &find(self.rest_of(last).expect("it's an outer join"), finished).stage } else { last };
        let keys = (0..self.keys.len()).flat_map(|key| {
            let tables = self.different(key, last, finished).0;
            let others = tables.iter().skip(1);
            others.map(|other| self.is_same_key(key, tables[0], *other)).collect::<Vec<_>>()
        });
        others.chain(&self.late).cloned().chain(keys).collect()
    }

    /// The columns that something needs after the stage: the rest of the query, a condition, comparing a key, or another join.
    pub(super) fn needed_later(&self, stage: &Stage, finished: &[Finished]) -> BTreeSet<usize> {
        let first = self.tables[stage.table].first;
        let own = first..first + self.tables[stage.table].facts.columns.len();
        let mut needed = self.needed.clone();
        let is_first = self.tables[stage.table].side.is_none();
        for condition in self.others.iter().filter(|condition| is_first && !self.is_checked(condition, stage, finished)) {
            needed.append(&mut condition.column_numbers());
        }
        // Only a table that these are added to can check them.
        for condition in self.outer.iter().filter(|condition| !is_first || !self.is_checked(condition, stage, finished)) {
            needed.append(&mut condition.column_numbers());
        }
        // Outer joins only check them at the end, and others when they look up the right side.
        let pending: Vec<usize> = self.pending(stage, finished).collect();
        let is_read_again = pending.iter().any(|link| self.links[*link].left.contains(&stage.table));
        for link in self.links.iter().enumerate().filter(|(number, link)| link.kind.adds_all() || pending.contains(number)).map(|(_, link)| link) {
            needed.append(&mut self.needed_by(link, stage, is_read_again));
        }
        let mut needed: BTreeSet<usize> = needed.into_iter().filter(|column| own.contains(column)).map(|column| column - first).collect();
        // If it's read again, it can be looked up by any other key after that.
        let below = self.below(stage, finished);
        for key in self.keys_of(stage.table) {
            let of = &self.keys[key].of;
            let is_done = stage.keys.contains(&key) || !is_first || {
                let mut others = of.keys().filter(|table| self.tables[**table].side.is_none());
                self.different(key, stage, finished).0.len() == 1 && others.all(|table| below.contains(table))
            };
            if !is_done || is_read_again {
                needed.append(&mut of[&stage.table].column_numbers());
            }
        }
        needed
    }

    /// All tables that are looked up by a stage or by those below it, and its own one.
    fn below(&self, stage: &Stage, finished: &[Finished]) -> BTreeSet<usize> {
        self.children(stage, finished).into_iter().flat_map(|table| self.below(&find(table, finished).stage, finished)).chain([stage.table]).collect()
    }

    /// The value of a key in the rows of a stage, for the columns of all tables. If its table doesn't have it, it's from the first one of its only matches that does.
    fn key_of_row(&self, key: usize, stage: &Stage, finished: &[Finished]) -> Expr {
        let of = &self.keys[key].of;
        let table = if of.contains_key(&stage.table) { stage.table } else { self.different(key, stage, finished).0[0] };
        self.among_all(table, &of[&table])
    }

    /// Whether a table only has some of the keys of a stored one from its matches in others, so that these have to be looked up before.
    pub(super) fn is_after_others(&self, table: usize, stored: &Finished) -> bool {
        !stored.stage.keys.iter().all(|key| self.keys[*key].of.contains_key(&table))
    }

    /// The keys of a stage, for the columns of all tables.
    pub(super) fn own_keys(&self, stage: &Stage, finished: &[Finished]) -> Vec<Expr> {
        stage.keys.iter().map(|key| self.key_of_row(*key, stage, finished)).collect()
    }

    /// The same for a table that it looks up.
    pub(super) fn keys_to_look_up(&self, stored: &Finished, stage: &Stage, finished: &[Finished]) -> Vec<Expr> {
        stored.stage.keys.iter().map(|key| self.key_of_row(*key, stage, finished)).collect()
    }

    /// Adds everything that a stage does with its matches in several tables: lookups by a key from one of them, and filters for what it can check. If its rows are also stored by such
    /// a key, this returns that. Everything else that needs columns or lookups has to be there already. `facts` has the columns of all tables, with what's known about them in rows that
    /// have a match in all lookups.
    pub(super) fn go_across(&self, table: &mut Table, stage: &Stage, finished: &[Finished], facts: &Facts, key: Option<&[Expr]>) -> Option<KeyRows> {
        let known = |number: usize| facts.of(number);
        let conditions: Vec<Expr> = self.checks(stage, finished).iter().map(|condition| condition.simplified(&known)).collect();
        // These can run before some of the filters.
        let first = self.tables[stage.table].first;
        let mut before_filters = facts.all_bounds();
        before_filters[first..first + self.tables[stage.table].facts.columns.len()].copy_from_slice(&table.all.all_bounds()[..self.tables[stage.table].facts.columns.len()]);
        let late: Vec<(usize, Vec<Expr>)> = (0..table.lookups.len()).filter_map(|number| {
            let stored = find(table.lookups[number].table, finished);
            self.is_after_others(stage.table, stored).then(|| (number, self.keys_to_look_up(stored, stage, finished)))
        }).collect();

        // The numbers of all others depend on how many columns the table has.
        let is_own = |expr: &Expr| self.owner(first_column(expr)) == stage.table;
        let within = |expr: &Expr| expr.map_columns(&|column| column - first);
        for value in conditions.iter().flat_map(|condition| condition.inputs()).flat_map(values).filter(|value| is_own(value)) {
            table.column(&within(value));
        }
        let all_bounds = facts.all_bounds();
        for (key, known) in late.iter().map(|(_, key)| (&key[..], &before_filters)).chain(key.map(|key| (key, &all_bounds))) {
            key_rows(key, known, &mut |steps, input, bounds| {
                values(input).into_iter().filter(|value| is_own(value)).for_each(|value| _ = table.column(&within(value)));
                steps.add_bounded(bounds, |out| Step::Column { out, column: 0, rest: false })
            });
        }

        let keys = |table: &mut Table, key: &[Expr], known: &[Bounds]| {
            let mut key = key_rows(key, known, &mut |steps, input, bounds| self.across(table, stage, finished, steps, input, bounds));
            key.pipeline.columns = table.with_joined();
            key
        };
        for (number, key) in late {
            table.lookups[number].key = keys(table, &key, &before_filters);
        }
        for condition in conditions {
            let mut steps = Steps::default();
            steps.keep(&condition, &mut |steps, input| self.across(table, stage, finished, steps, input, input.bounds(&known)));
            steps.push(Step::Buffer { hash: None });
            table.filters.push(Pipeline { columns: table.with_joined(), loops: vec![steps.build(Input::Batch)], ..Pipeline::default() });
        }
        key.map(|key| keys(table, key, &all_bounds))
    }

    /// Adds the step that reads a column of any table that a stage has, or a function of one.
    fn across(&self, table: &mut Table, stage: &Stage, finished: &[Finished], steps: &mut Steps, input: &Expr, bounds: Bounds) -> Value {
        let mut position = |value: &Expr| {
            let is_own = self.owner(first_column(value)) == stage.table;
            if is_own { table.column(&value.map_columns(&|column| column - self.tables[stage.table].first)) } else { self.stored_value(table, stage, finished, value) }
        };
        let (column, rest) = match &input.kind {
            ExprKind::Compare { op, left, right } => {
                let sides = [position(left), position(right)];
                (table.joined_position(JoinedColumn { value: JoinedValue::Comparison(*op, sides), ty: input.ty.stored(), nullable: true }), false)
            }
            ExprKind::Rest(text) => (position(text), true),
            _ => (position(input), false),
        };
        steps.add_bounded(bounds, |out| Step::Column { out, column, rest })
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
        let nullable = find(owner, finished).columns[&number].nullable || self.is_optional(stage.table, owner);
        // Results of functions can be narrower than their type.
        let ty = functions.last().map_or(value.ty.stored(), |function| function.stored());
        table.joined_position(JoinedColumn { value: JoinedValue::Column { rows, table: owner, column: number, functions }, ty, nullable })
    }

    /// The position of the rows of a stored table that match.
    fn stored_rows(&self, table: &mut Table, stage: &Stage, finished: &[Finished], other: usize) -> usize {
        if let Some(lookup) = stage.lookups.iter().position(|table| *table == other) {
            return table.columns.len() + lookup;
        }
        // Another one has stored them, or an earlier stage of the same table. Its columns are there already.
        let parent = finished.iter().rfind(|finished| finished.matches.contains(&other)).expect("something looks it up");
        if parent.stage.table == stage.table {
            let number = parent.matches.iter().position(|table| *table == other).expect("it's one of these");
            return table.column(&Expr::column(self.tables[stage.table].facts.columns.len() + number, Type::Int32));
        }
        let rows = self.stored_rows(table, stage, finished, parent.stage.table);
        let value = JoinedValue::Match { rows, table: parent.stage.table, other };
        table.joined_position(JoinedColumn { value, ty: ColumnType::Int32, nullable: false })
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
    /// All columns that filters can read once everything else is there: its own ones, the matches, and what's joined.
    fn with_joined(&self) -> Vec<PipelineColumn> {
        let matches = self.lookups.iter().map(|_| PipelineColumn::plain(ColumnType::Int32, false));
        let joined = self.joined.iter().map(|column| PipelineColumn::plain(column.ty, column.nullable));
        self.columns.iter().cloned().chain(matches).chain(joined).collect()
    }

    fn joined_position(&mut self, column: JoinedColumn) -> usize {
        let number = self.joined.iter().position(|other| *other == column).unwrap_or_else(|| {
            self.joined.push(column);
            self.joined.len() - 1
        });
        self.columns.len() + self.lookups.len() + number
    }
}
