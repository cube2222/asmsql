//! Splits off parts of a tree of joins that have to run first, because the others need their result as a table. For example, if an outer
//! join adds the columns by which another table is joined:
//!
//! ```text
//! a LEFT JOIN b ON a.x = b.x JOIN c ON coalesce(b.y, a.y) = c.y
//! (SELECT a.y, b.y FROM a LEFT JOIN b ON a.x = b.x) AS s JOIN c ON coalesce(s.b_y, s.a_y) = c.y
//! ```

use super::split::{Split, Stop};
use crate::{Column, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Plan, Schema, Type, program::operators};
use std::collections::BTreeSet;

impl Plan {
    /// The same query, where all joins are possible without the result of others.
    pub fn with_separate_joins(self) -> Plan {
        let mut plan = self;
        while let Plan::Join { inputs, tree } = plan.source() {
            let (mut split, tree) = Split::new(inputs, tree);
            // Everything else that isn't possible will fail when it runs.
            let Err(Stop::Separate(tables)) = split.run(&tree) else { break };
            let Some(separate) = plan.with_own_table(split.known_inputs(inputs), &tree, &tables) else { break };
            plan = separate;
        }
        plan
    }

    /// Makes a plan of its own for the joins of these inputs. `None` if that's all there is.
    fn with_own_table(&self, inputs: Vec<JoinInput>, tree: &JoinTree, tables: &BTreeSet<usize>) -> Option<Plan> {
        if tree.tables().len() == tables.len() && !matches!(tree, JoinTree::Inner { .. }) || tables.len() < 2 {
            return None;
        }
        let part = tree.part(tables)?;
        let is_inside = |input: usize| match inputs[input] {
            JoinInput::Table { .. } => tables.contains(&input),
            JoinInput::Present(table) => tables.contains(&table),
            JoinInput::Match => part.matches().contains(&input),
            JoinInput::Known(_) => false,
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
        let mut plan = Plan::Join { inputs: other_inputs, tree: new_tree };
        let mut is_first = true;
        for operator in above {
            plan = if is_first { operator.again(plan, &change) } else { operator.again(plan, &Expr::clone) };
            is_first &= !matches!(operator, Plan::Aggregate { .. } | Plan::Project { .. });
        }
        Some(plan)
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

fn type_of(input: &JoinInput, column: usize) -> Type {
    if let JoinInput::Table { schema, .. } = input { schema.columns[column].ty } else { Type::Boolean }
}

impl JoinTree {
    fn is_of(&self, tables: &BTreeSet<usize>) -> bool {
        self.tables().into_iter().collect::<BTreeSet<_>>() == *tables
    }

    /// The part with exactly these tables.
    fn part(&self, tables: &BTreeSet<usize>) -> Option<&JoinTree> {
        if self.is_of(tables) {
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
        // A filter above all of them stays, because it can be about other things as well.
        let is_filter = matches!(self, JoinTree::Inner { parts, .. } if parts.len() == 1);
        if self.is_of(tables) && !is_filter {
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
    fn changed(&self, input: &dyn Fn(usize) -> usize, expr: &dyn Fn(&Expr) -> Expr) -> JoinTree {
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
