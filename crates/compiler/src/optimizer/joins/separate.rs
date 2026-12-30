//! Splits off parts of a tree of joins that have to run first, because the others need their result as a table. For example, if an outer
//! join adds the columns by which another table is joined:
//!
//! ```text
//! a LEFT JOIN b ON a.x = b.x JOIN c ON coalesce(b.y, a.y) = c.y
//! (SELECT a.y, b.y FROM a LEFT JOIN b ON a.x = b.x) AS s JOIN c ON coalesce(s.b_y, s.a_y) = c.y
//! ```

use super::split::{Split, Stop};
use crate::{Constants, Expr, ExprKind, Facts, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, Type, optimizer::Planner, plan::{Copied, Kept, Numbering}};
use std::collections::BTreeSet;

impl Planner<'_> {
    /// Makes sure that all joins of a query are possible without the result of others. After that, it's known how its tables are connected.
    pub(in crate::optimizer) fn separate_joins(&mut self, number: usize) -> bool {
        let mut plan = self.program.queries[number].plan.clone();
        if !matches!(plan.source(), Plan::Join { .. }) || self.states[number].connections.is_some() {
            return false;
        }
        let (mut connections, mut is_better) = (None, false);
        while let Plan::Join { inputs, tree } = plan.source() {
            let (mut split, tree) = Split::new(inputs, tree);
            let tables = match split.run(&tree) {
                Ok(keys) => {
                    connections = Some(split.connections(keys));
                    break;
                }
                Err(Stop::Separate(tables)) => tables,
                // It will fail when it runs.
                Err(Stop::Failed(_)) => break,
            };
            let known = plan.over_tables(Plan::Join { inputs: inputs.clone(), tree }, &|expr| expr.with_columns(&|column| split.column(column)));
            let Some(separate) = known.with_own_table(&tables, &mut |part| self.add_separate(part)) else { break };
            (plan, is_better) = (separate, true);
        }
        self.set_plan(number, plan);
        self.states[number].connections = connections;
        is_better
    }

    /// Brings joins into the form that everything else expects: no side without a table, and no [`JoinKind::In`].
    pub(in crate::optimizer) fn prepare_joins(&mut self, number: usize) -> bool {
        if self.states[number].connections.is_some() {
            return false;
        }
        let mut plan = self.program.queries[number].plan.clone();
        let mut is_better = plan.add_rows();
        if let Some(plain) = plan.with_plain_marks() {
            (plan, is_better) = (plain, true);
        }
        if let Some(without) = plan.without_nullable_in() {
            (plan, is_better) = (without, true);
        }
        // Something may only be known not to be null as long as its table isn't the result of another query. So this can't wait.
        is_better |= plan.replace_in();
        if is_better {
            self.set_plan(number, plan);
        }
        is_better
    }

    /// Adds joins that should run on their own, and returns the number of their query. The same ones only have to run once.
    pub(in crate::optimizer) fn add_separate(&mut self, plan: Plan) -> usize {
        let known = self.program.queries.iter().position(|query| query.plan == plan && query.outputs.len() == query.names.len() && query.first_of_each.is_none() && !query.is_repeated && query.numbered.is_none());
        let part = known.unwrap_or_else(|| {
            let names = (0..Query::new(plan.clone(), vec![]).columns().len()).map(|number| number.to_string()).collect();
            self.add(Query::new(plan, names))
        });
        // Otherwise, they'd become a part of the other joins again.
        self.states[part].is_separate = true;
        part
    }
}

impl Plan {
    /// Both sides of a join need a table that can look up rows, or whose rows can be looked up. If a side doesn't have any, as in
    /// `SELECT 1 WHERE 5 IN (SELECT x FROM t)`, it still has a single row. Returns whether that was missing.
    fn add_rows(&mut self) -> bool {
        let Plan::Join { inputs, tree } = self.source_mut() else { return false };
        let before = inputs.len();
        tree.add_rows(inputs);
        inputs.len() > before
    }

    /// If something that's `IN` another table is never null, or if that's as good as false, its value is just one more condition. Returns whether there was one.
    fn replace_in(&mut self) -> bool {
        let Plan::Join { tree, .. } = self.source_mut() else { return false };
        let marks = tree.with_marks();
        std::mem::replace(tree, marks) != *tree
    }

    /// Splits joins that say whether something is `IN` another table, if that can be null: one says whether there's a match, and others
    /// whether there's a null instead. `None` if there are none.
    fn without_nullable_in(&self) -> Option<Plan> {
        let Plan::Join { inputs, tree } = self.source() else { return None };
        let (split, tree) = Split::new(inputs, tree);
        let (mut new, mut found) = (inputs.clone(), vec![]);
        let tree = tree.without_in(&mut new, &mut found);
        if found.is_empty() {
            return None;
        }
        let (width, numbering) = (Numbering::new(inputs).end().1, Numbering::new(&new));
        // The tree already has constants in place of what conditions have decided about.
        let change = |expr: &Expr, is_tree: bool| expr.with_columns(&|column| match found.iter().find(|(of, _)| *of == column) {
            Some((_, nulls)) => {
                let boolean = |number: usize| Expr::column(number, Type::Boolean);
                let Some(is_unknown) = nulls.iter().map(|null| boolean(*null)).reduce(Expr::or) else { return boolean(column) };
                let otherwise = Expr::case(is_unknown, Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean));
                Expr::case(boolean(column), Expr::constant(1, Type::Boolean), otherwise)
            }
            None if column < width && !is_tree => split.column(column),
            None => Expr::column(column, numbering.type_of(column)),
        });
        // In a condition, null is as good as false.
        let is_not_in = |condition: &Expr| {
            let ExprKind::Not(of) = &condition.kind else { return None };
            let (_, nulls) = found.iter().find(|(column, _)| of.kind == ExprKind::Column(*column))?;
            Some(nulls.iter().fold(condition.clone(), |all, null| all.and(Expr::column(*null, Type::Boolean).negated())))
        };
        let of_tree = |on: &Expr| on.conjuncts().into_iter().map(|condition| is_not_in(condition).unwrap_or_else(|| change(condition, true))).reduce(Expr::and).expect("there's at least one");
        let tree = tree.changed(&|input| input, &of_tree);
        Some(self.over_tables(Plan::Join { inputs: new, tree }, &|expr| change(expr, false)))
    }

    /// Makes a plan of its own for the joins of these inputs. `add` gets that, and returns the number of its query. `None` if that's all there is.
    pub(in crate::optimizer) fn with_own_table(&self, tables: &BTreeSet<usize>, add: &mut dyn FnMut(Plan) -> usize) -> Option<Plan> {
        let Plan::Join { inputs, tree } = self.source() else { unreachable!("it has joins") };
        if tree.tables().len() == tables.len() && !matches!(tree, JoinTree::Inner { .. }) || tables.len() < 2 {
            return None;
        }
        let part = tree.part(tables)?;
        let numbering = Numbering::new(inputs);
        let own = part.needed(inputs, &numbering);
        let [within, without] = [true, false].map(|is_own| Kept::new(inputs, numbering.clone(), |input| own.contains(&input) == is_own));

        // What the others need of it.
        let above = self.operators();
        let used_later = above.iter().scan(true, |is_first, operator| {
            let exprs = is_first.then(|| operator.own_exprs());
            *is_first &= !operator.has_own_columns();
            exprs
        });
        let mut outside = tree.clone();
        outside.replace(tables, &JoinTree::Table(usize::MAX));
        let exprs: Vec<&Expr> = used_later.flatten().chain(outside.exprs()).collect();
        let used: Vec<&Expr> = exprs.iter().flat_map(|expr| expr.columns()).collect();
        let mut needed: Vec<Expr> = vec![];
        for column in used {
            if within.column(column.column_number()).is_some() && !needed.contains(column) {
                needed.push(column.clone());
            }
        }
        if needed.is_empty() {
            // Then only the number of rows matters.
            needed.push(Expr::constant(1, Type::Int32));
        }
        let own_column = |column: usize| within.column(column).expect("it's from one of these");
        let own_tree = part.renumbered(&|input| within.input(input).expect("it's one of these"), &own_column);
        let columns = needed.iter().map(|expr| expr.map_columns(&own_column)).collect();
        let own_plan = Plan::Project { input: Box::new(Plan::Join { inputs: within.inputs, tree: own_tree }), columns };
        let facts = Facts::unknown(needed.iter().map(|expr| expr.ty));

        // Its own table is the last one.
        let mut other_inputs = without.inputs.clone();
        let (new_table, first) = Numbering::new(&other_inputs).end();
        other_inputs.push(JoinInput::Table { origin: Origin::Query(add(own_plan)), facts, keeps_order: false });
        let change = |expr: &Expr| expr.with_columns(&|column| {
            let ty = numbering.type_of(column);
            if let Some(number) = without.column(column) {
                return Expr::column(number, ty);
            }
            let at = needed.iter().position(|other| other.kind == ExprKind::Column(column)).expect("it's needed");
            let own = Expr::column(first + at, ty);
            // Without a row of the whole part, there's also none of its tables.
            if let JoinInput::Present(_) = inputs[numbering.owner(column)] { Expr::case(own.clone().is_null(), Expr::constant(0, Type::Boolean), own) } else { own }
        });
        let new_tree = outside.changed(&|input| if input == usize::MAX { new_table } else { without.input(input).expect("it's outside") }, &change);
        Some(self.over_tables(Plan::Join { inputs: other_inputs, tree: new_tree }, &change))
    }
}

impl JoinTree {
    fn is_of(&self, tables: &BTreeSet<usize>) -> bool {
        self.tables().into_iter().collect::<BTreeSet<_>>() == *tables
    }

    /// See [`Plan::add_rows`].
    fn add_rows(&mut self, inputs: &mut Vec<JoinInput>) {
        match self {
            JoinTree::Table(_) => {}
            JoinTree::Inner { parts, .. } => parts.iter_mut().for_each(|part| part.add_rows(inputs)),
            JoinTree::Other { left, right, .. } => {
                for side in [left, right] {
                    side.add_rows(inputs);
                    if side.tables().is_empty() {
                        let (origin, facts) = Constants::row();
                        inputs.push(JoinInput::Table { origin, facts, keeps_order: false });
                        // It may still have conditions.
                        let empty = std::mem::replace(&mut **side, JoinTree::Table(inputs.len() - 1));
                        **side = JoinTree::Inner { parts: vec![JoinTree::Table(inputs.len() - 1), empty], on: None };
                    }
                }
            }
        }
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
    pub(in crate::optimizer) fn replace(&mut self, tables: &BTreeSet<usize>, other: &JoinTree) {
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

    /// The same for a tree where none of them has to be told apart from false. See [`Plan::replace_in`].
    fn with_marks(&self) -> JoinTree {
        match self {
            JoinTree::Table(_) => self.clone(),
            JoinTree::Inner { parts, on } => JoinTree::Inner { parts: parts.iter().map(|part| part.with_marks()).collect(), on: on.clone() },
            JoinTree::Other { kind, left, right, on } => {
                let (left, right) = (Box::new(left.with_marks()), Box::new(right.with_marks()));
                let (kind, on) = kind.clone().as_mark(on.clone());
                JoinTree::Other { kind, left, right, on }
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
                    columns.push(Numbering::new(inputs).end().1);
                    inputs.push(JoinInput::Match);
                    tree = JoinTree::Other { kind: JoinKind::Mark(inputs.len() - 1), left: Box::new(tree), right: Box::new(right), on: Some(on) };
                }
                found.push((Numbering::new(inputs).columns_of(input).start, columns));
                tree
            }
        }
    }

    /// The same tables again, with inputs of their own. Also returns a condition that is about these instead. What was found about them
    /// is also true for the new ones.
    fn copied(&self, inputs: &mut Vec<JoinInput>, found: &mut Vec<(usize, Vec<usize>)>, condition: &Expr) -> (JoinTree, Expr) {
        let own = self.needed(inputs, &Numbering::new(inputs));
        let copied = Copied::new(inputs, (0, 0), own);
        let column = |number: usize| copied.column(number);
        let again: Vec<_> = found.iter().filter(|(of, _)| copied.has_column(*of)).map(|(of, nulls)| (column(*of), nulls.iter().map(|null| column(*null)).collect())).collect();
        found.extend(again);
        (self.renumbered(&|input| copied.input(input), &column), condition.map_columns(&column))
    }
}
