//! Splits off parts of a tree of joins that have to run first, because the others need their result as a table. For example, if an outer
//! join adds the columns by which another table is joined:
//!
//! ```text
//! a LEFT JOIN b ON a.x = b.x JOIN c ON coalesce(b.y, a.y) = c.y
//! (SELECT a.y, b.y FROM a LEFT JOIN b ON a.x = b.x) AS s JOIN c ON coalesce(s.b_y, s.a_y) = c.y
//! ```

use super::split::{Split, Stop};
use crate::{Column, Constants, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Plan, Schema, Type, program::operators};
use std::collections::BTreeSet;

impl Plan {
    /// The same query, where all joins are possible without the result of others.
    pub fn with_separate_joins(self) -> Plan {
        let mut plan = self.with_rows().without_nullable_in();
        while let Plan::Join { inputs, tree } = plan.source() {
            let (mut split, tree) = Split::new(inputs, tree);
            // Everything else that isn't possible will fail when it runs.
            let Err(Stop::Separate(tables)) = split.run(&tree) else { break };
            let known = plan.over_tables(Plan::Join { inputs: inputs.clone(), tree }, &|expr| expr.with_columns(&|column| split.column(column)));
            let Some(separate) = known.with_own_table(&tables) else { break };
            plan = separate;
        }
        plan
    }

    /// Both sides of a join need a table that can look up rows, or whose rows can be looked up. If a side doesn't have any, as in
    /// `SELECT 1 WHERE 5 IN (SELECT x FROM t)`, it still has a single row.
    fn with_rows(mut self) -> Plan {
        if let Plan::Join { inputs, tree } = self.source_mut() {
            tree.add_rows(inputs);
        }
        self
    }

    /// Splits joins that say whether something is `IN` another table, if that can be null: one says whether there's a match, and others
    /// whether there's a null instead.
    fn without_nullable_in(self) -> Plan {
        let Plan::Join { inputs, tree } = self.source() else { return self };
        let (split, tree) = Split::new(inputs, tree);
        let (mut new, mut found) = (inputs.clone(), vec![]);
        let width = inputs.iter().map(|input| input.width()).sum::<usize>();
        let tree = tree.without_in(&mut new, &mut found);
        if found.is_empty() {
            return self;
        }
        // The tree already has constants in place of what conditions have decided about.
        let change = |expr: &Expr, is_tree: bool| expr.with_columns(&|column| match found.iter().find(|(of, _)| *of == column) {
            Some((_, nulls)) => {
                let boolean = |number: usize| Expr::column(number, Type::Boolean);
                let Some(is_unknown) = nulls.iter().map(|null| boolean(*null)).reduce(Expr::or) else { return boolean(column) };
                let otherwise = Expr::case(is_unknown, Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean));
                Expr::case(boolean(column), Expr::constant(1, Type::Boolean), otherwise)
            }
            None if column < width && !is_tree => split.column(column),
            None => Expr::column(column, column_type(&new, column)),
        });
        // In a condition, null is as good as false.
        let is_not_in = |condition: &Expr| {
            let ExprKind::Not(of) = &condition.kind else { return None };
            let (_, nulls) = found.iter().find(|(column, _)| of.kind == ExprKind::Column(*column))?;
            Some(nulls.iter().fold(condition.clone(), |all, null| all.and(Expr::column(*null, Type::Boolean).negated())))
        };
        let of_tree = |on: &Expr| on.conjuncts().into_iter().map(|condition| is_not_in(condition).unwrap_or_else(|| change(condition, true))).reduce(Expr::and).expect("there's at least one");
        let tree = tree.changed(&|input| input, &of_tree);
        self.over_tables(Plan::Join { inputs: new.clone(), tree }, &|expr| change(expr, false))
    }

    /// Makes a plan of its own for the joins of these inputs. `None` if that's all there is.
    fn with_own_table(&self, tables: &BTreeSet<usize>) -> Option<Plan> {
        let Plan::Join { inputs, tree } = self.source() else { unreachable!("it has joins") };
        if tree.tables().len() == tables.len() && !matches!(tree, JoinTree::Inner { .. }) || tables.len() < 2 {
            return None;
        }
        let part = tree.part(tables)?;
        let is_inside = |input: usize| match inputs[input] {
            JoinInput::Table { .. } => tables.contains(&input),
            JoinInput::Present(table) => tables.contains(&table),
            JoinInput::Match => part.matches().contains(&input),
        };
        let mut next = 0;
        let columns: Vec<(usize, usize)> = inputs.iter().enumerate().flat_map(|(number, input)| (0..input.width()).map(move |column| (number, column))).collect();
        let first: Vec<usize> = inputs.iter().map(|input| {
            next += input.width();
            next - input.width()
        }).collect();

        // What the others need of it.
        let above = operators(self);
        let used_later = above.iter().scan(true, |is_first, operator| {
            let exprs = is_first.then(|| own_exprs(operator));
            *is_first &= !matches!(operator, Plan::Aggregate { .. } | Plan::Project { .. });
            exprs
        });
        let mut outside = tree.clone();
        outside.replace(tables, &JoinTree::Table(usize::MAX));
        let exprs: Vec<&Expr> = used_later.flatten().chain(outside.exprs()).collect();
        let used: Vec<&Expr> = exprs.iter().flat_map(|expr| expr.columns()).collect();
        let mut needed: Vec<Expr> = vec![];
        for column in used {
            if is_inside(columns[column.column_number()].0) && !needed.contains(column) {
                needed.push(column.clone());
            }
        }
        if needed.is_empty() {
            // Then only the number of rows matters.
            needed.push(Expr::constant(1, Type::Int32));
        }

        // The numbers of all inputs, in the part and outside of it. Its own table is the last one outside.
        let new_numbers = |is_wanted: &dyn Fn(usize) -> bool| -> Vec<Option<usize>> {
            let mut numbers = 0..;
            (0..inputs.len()).map(|input| if is_wanted(input) { numbers.next() } else { None }).collect()
        };
        let (within, without) = (new_numbers(&is_inside), new_numbers(&|input| !is_inside(input)));
        let kept = |numbers: &[Option<usize>]| -> Vec<JoinInput> {
            let input = |(input, number): (&JoinInput, &Option<usize>)| number.map(|_| match input {
                JoinInput::Present(table) => JoinInput::Present(numbers[*table].expect("it goes where its table does")),
                input => input.clone(),
            });
            inputs.iter().zip(numbers).filter_map(input).collect()
        };
        let starts = |inputs: &[JoinInput]| -> Vec<usize> { inputs.iter().scan(0, |next, input| Some(std::mem::replace(next, *next + input.width()))).collect() };
        let (own_inputs, mut other_inputs) = (kept(&within), kept(&without));
        let own_starts = starts(&own_inputs);
        let own_column = |column: usize| {
            let (input, number) = columns[column];
            own_starts[within[input].expect("it's one of these")] + number
        };
        let own_tree = part.changed(&|input| within[input].expect("it's one of these"), &|expr| expr.map_columns(&own_column));
        let own_plan = Plan::Project {
            input: Box::new(Plan::Join { inputs: own_inputs, tree: own_tree }),
            columns: needed.iter().map(|expr| expr.map_columns(&own_column)).collect(),
        };
        let schema = Schema {
            most_rows: usize::MAX,
            estimated_rows: usize::MAX,
            columns: needed.iter().map(|expr| Column::new("", expr.ty, true)).collect(),
            unsupported: vec![],
        };
        other_inputs.push(JoinInput::Table { origin: Origin::Plan(Box::new(own_plan)), schema });
        let other_starts = starts(&other_inputs);
        let new_table = other_inputs.len() - 1;
        let change = |expr: &Expr| expr.with_columns(&|column| {
            let (input, number) = columns[column];
            if let Some(input) = without[input] {
                return Expr::column(other_starts[input] + number, type_of(&inputs[columns[column].0], number));
            }
            let at = needed.iter().position(|other| other.kind == ExprKind::Column(first[input] + number)).expect("it's needed");
            let own = Expr::column(other_starts[new_table] + at, needed[at].ty);
            // Without a row of the whole part, there's also none of its tables.
            if let JoinInput::Present(_) = inputs[input] { Expr::case(own.clone().is_null(), Expr::constant(0, Type::Boolean), own) } else { own }
        });
        let new_tree = outside.changed(&|input| if input == usize::MAX { new_table } else { without[input].expect("it's outside") }, &change);
        Some(self.over_tables(Plan::Join { inputs: other_inputs, tree: new_tree }, &change))
    }

    /// The same query over other tables. `change` is for all expressions that are about them.
    pub(super) fn over_tables(&self, tables: Plan, change: &dyn Fn(&Expr) -> Expr) -> Plan {
        let (mut plan, mut is_first) = (tables, true);
        for operator in operators(self) {
            plan = if is_first { operator.again(plan, change) } else { operator.again(plan, &Expr::clone) };
            is_first &= !matches!(operator, Plan::Aggregate { .. } | Plan::Project { .. });
        }
        plan
    }
}

/// The expressions of just this operator.
fn own_exprs(operator: &Plan) -> Vec<&Expr> {
    match operator {
        Plan::Scan { .. } | Plan::Join { .. } | Plan::Limit { .. } => vec![],
        Plan::Filter { predicate, .. } => vec![predicate],
        Plan::Aggregate { keys, aggregates, .. } => keys.iter().chain(aggregates.iter().filter_map(|aggregate| aggregate.value())).collect(),
        Plan::Sort { keys, .. } => keys.iter().map(|key| &key.expr).collect(),
        Plan::Project { columns, .. } => columns.iter().collect(),
    }
}

/// Of one of the columns that all inputs have together.
fn column_type(inputs: &[JoinInput], mut column: usize) -> Type {
    for input in inputs {
        if column < input.width() {
            return type_of(input, column);
        }
        column -= input.width();
    }
    unreachable!("there's no such column")
}

fn type_of(input: &JoinInput, column: usize) -> Type {
    if let JoinInput::Table { schema, .. } = input { schema.columns[column].ty } else { Type::Boolean }
}

impl JoinTree {
    fn is_of(&self, tables: &BTreeSet<usize>) -> bool {
        self.tables().into_iter().collect::<BTreeSet<_>>() == *tables
    }

    /// Whether it only filters the rows of another part. Such a filter can also be about other tables.
    fn is_filter(&self) -> bool {
        matches!(self, JoinTree::Inner { parts, .. } if parts.len() == 1)
    }

    /// See [`Plan::with_rows`].
    fn add_rows(&mut self, inputs: &mut Vec<JoinInput>) {
        match self {
            JoinTree::Table(_) => {}
            JoinTree::Inner { parts, .. } => parts.iter_mut().for_each(|part| part.add_rows(inputs)),
            JoinTree::Other { left, right, .. } => {
                for side in [left, right] {
                    side.add_rows(inputs);
                    if side.tables().is_empty() {
                        let (origin, schema) = Constants::row();
                        inputs.push(JoinInput::Table { origin, schema });
                        // It may still have conditions.
                        let empty = std::mem::replace(&mut **side, JoinTree::Table(inputs.len() - 1));
                        **side = JoinTree::Inner { parts: vec![JoinTree::Table(inputs.len() - 1), empty], on: None };
                    }
                }
            }
        }
    }

    /// The part with exactly these tables, without filters above all of them.
    fn part(&self, tables: &BTreeSet<usize>) -> Option<&JoinTree> {
        if self.is_of(tables) && !self.is_filter() {
            return Some(self);
        }
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, .. } => parts.iter().find_map(|part| part.part(tables)),
            JoinTree::Other { left, right, .. } => left.part(tables).or_else(|| right.part(tables)),
        }
    }

    /// Puts something else in place of that part.
    fn replace(&mut self, tables: &BTreeSet<usize>, other: &JoinTree) {
        if self.is_of(tables) && !self.is_filter() {
            *self = other.clone();
            return;
        }
        match self {
            JoinTree::Table(_) => {}
            JoinTree::Inner { parts, .. } => parts.iter_mut().for_each(|part| part.replace(tables, other)),
            JoinTree::Other { left, right, .. } => {
                left.replace(tables, other);
                right.replace(tables, other);
            }
        }
    }

    /// The same without any [`JoinKind::In`]. Adds inputs for that, and the column of each one with those that say whether it's null.
    fn without_in(self, inputs: &mut Vec<JoinInput>, found: &mut Vec<(usize, Vec<usize>)>) -> JoinTree {
        match self {
            JoinTree::Table(_) => self,
            JoinTree::Inner { parts, on } => JoinTree::Inner { parts: parts.into_iter().map(|part| part.without_in(inputs, found)).collect(), on },
            JoinTree::Other { kind, left, right, on } => {
                let (left, right) = (Box::new(left.without_in(inputs, found)), Box::new(right.without_in(inputs, found)));
                let JoinKind::In(input, value) = kind else { return JoinTree::Other { kind, left, right, on } };
                // Comparing something with null is null, and so are most other things.
                let nulls = match &value.kind {
                    ExprKind::Compare { left, right, .. } => vec![(**left).clone().is_null(), (**right).clone().is_null()],
                    _ => vec![value.clone().is_null()],
                };
                let with = |condition: Expr| Some(on.iter().cloned().chain([condition]).reduce(Expr::and).expect("there's one"));
                let mut tree = JoinTree::Other { kind: JoinKind::Mark(input), left, right: right.clone(), on: with(value) };
                let mut columns = vec![];
                for null in nulls.into_iter().filter(|null| !matches!(null.kind, ExprKind::Constant(0))) {
                    let (right, on) = right.copied(inputs, found, &with(null).expect("it's the condition"));
                    columns.push(inputs.iter().map(|input| input.width()).sum());
                    inputs.push(JoinInput::Match);
                    tree = JoinTree::Other { kind: JoinKind::Mark(inputs.len() - 1), left: Box::new(tree), right: Box::new(right), on: Some(on) };
                }
                found.push((inputs[..input].iter().map(|input| input.width()).sum(), columns));
                tree
            }
        }
    }

    /// The same tables again, with inputs of their own. Also returns a condition that is about these instead. What was found about them
    /// is also true for the new ones.
    fn copied(&self, inputs: &mut Vec<JoinInput>, found: &mut Vec<(usize, Vec<usize>)>, condition: &Expr) -> (JoinTree, Expr) {
        let (tables, matches) = (self.tables(), self.matches());
        let is_own = |input: usize| tables.contains(&input) || matches.contains(&input) || matches!(inputs[input], JoinInput::Present(table) if tables.contains(&table));
        let own: Vec<usize> = (0..inputs.len()).filter(|input| is_own(*input)).collect();
        let first = |inputs: &[JoinInput], number: usize| inputs[..number].iter().map(|input| input.width()).sum::<usize>();
        let before = inputs.len();
        let new = |input: usize| own.iter().position(|other| *other == input).map(|at| before + at);
        let mut columns = vec![];
        for input in &own {
            let copy = match &inputs[*input] {
                JoinInput::Present(table) => JoinInput::Present(new(*table).expect("it goes where its table does")),
                copy => copy.clone(),
            };
            let (from, to) = (first(inputs, *input), first(inputs, inputs.len()));
            columns.extend((0..copy.width()).map(|column| (from + column, to + column)));
            inputs.push(copy);
        }
        let column = |number: usize| columns.iter().find(|(from, _)| *from == number).map_or(number, |(_, to)| *to);
        let is_copied = |number: usize| columns.iter().any(|(from, _)| *from == number);
        let again: Vec<_> = found.iter().filter(|(of, _)| is_copied(*of)).map(|(of, nulls)| (column(*of), nulls.iter().map(|null| column(*null)).collect())).collect();
        found.extend(again);
        let change = |expr: &Expr| expr.map_columns(&column);
        (self.changed(&|input| new(input).expect("it's one of these"), &change), change(condition))
    }

    /// The inputs for what its joins say about matches.
    fn matches(&self) -> BTreeSet<usize> {
        match self {
            JoinTree::Table(_) => BTreeSet::new(),
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(|part| part.matches()).collect(),
            JoinTree::Other { kind, left, right, .. } => {
                let own = if let JoinKind::Mark(input) | JoinKind::In(input, _) = kind { Some(*input) } else { None };
                left.matches().into_iter().chain(right.matches()).chain(own).collect()
            }
        }
    }

    /// The same tree with other numbers of inputs, and other expressions.
    pub(super) fn changed(&self, input: &dyn Fn(usize) -> usize, expr: &dyn Fn(&Expr) -> Expr) -> JoinTree {
        let part = |part: &JoinTree| part.changed(input, expr);
        match self {
            JoinTree::Table(number) => JoinTree::Table(input(*number)),
            JoinTree::Inner { parts, on } => JoinTree::Inner { parts: parts.iter().map(part).collect(), on: on.as_ref().map(expr) },
            JoinTree::Other { kind, left, right, on } => {
                let kind = match kind {
                    JoinKind::Mark(number) => JoinKind::Mark(input(*number)),
                    JoinKind::In(number, value) => JoinKind::In(input(*number), expr(value)),
                    kind => kind.clone(),
                };
                JoinTree::Other { kind, left: Box::new(part(left)), right: Box::new(part(right)), on: on.as_ref().map(expr) }
            }
        }
    }
}
