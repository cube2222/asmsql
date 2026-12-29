//! If a table or a result has no rows, nothing has to run that would only be joined with it.

use super::Planner;
use crate::{Bounds, Constants, Expr, ExprKind, JoinInput, JoinKind, JoinTree, Origin, Plan, Recursion, Rounds, Type, plan::{Kept, Numbering}};
use std::{cell::{LazyCell, RefCell}, collections::HashMap};

impl Planner<'_> {
    /// Doesn't read any table if there won't be any rows.
    pub(super) fn drop_tables(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        if !plan.can_have_rows(&|origin| self.can_have_rows(origin)) && !matches!(plan.source(), Plan::Scan { origin: Origin::Constants(rows), .. } if rows.rows == 0) {
            let (origin, facts) = Constants::nothing(plan.types_of_tables());
            let mut plan = plan.clone();
            *plan.source_mut() = Plan::Scan { origin, facts };
            self.set_plan(number, plan);
            return true;
        }
        false
    }

    /// Leaves out joins with a table that has no rows. Whatever comes from there is null, and nothing has a match.
    pub(super) fn drop_empty_sides(&mut self, number: usize) -> bool {
        let plan = &self.program.queries[number].plan;
        let Plan::Join { inputs, tree } = plan.source() else { return false };
        let is_there = |input: usize| matches!(&inputs[input], JoinInput::Table { origin, facts, .. } if facts.most_rows > 0 && self.can_have_rows(origin));
        let Some(new) = tree.without_empty(&Known { is_there: &is_there, is_never_true: &plan.never_true() }) else { return false };
        let numbering = Numbering::new(inputs);
        let left = new.needed(inputs, &numbering);
        let kept = Kept::new(inputs, numbering.clone(), |input| left.contains(&input));
        let change = |expr: &Expr| expr.with_columns(&|column| {
            let ty = numbering.type_of(column);
            match (kept.column(column), &inputs[numbering.owner(column)]) {
                (Some(column), _) => Expr::column(column, ty),
                (None, JoinInput::Table { .. }) => Expr::null(ty),
                (None, JoinInput::Present(_) | JoinInput::Match) => Expr::constant(0, ty),
            }
        });
        let tables = Plan::joined(kept.inputs.clone(), new.changed(&|input| kept.input(input).expect("it's in the tree"), &change));
        let plan = plan.over_tables(tables, &change);
        self.set_plan(number, plan);
        true
    }

    /// `false` only if that's certain, also before a query has run.
    fn can_have_rows(&self, origin: &Origin) -> bool {
        self.can_have_rows_with(origin, &RefCell::default())
    }

    /// `known` says it for the queries that were seen already, because many others can read the same one.
    fn can_have_rows_with(&self, origin: &Origin, known: &RefCell<HashMap<usize, bool>>) -> bool {
        let number = match origin {
            Origin::Query(number) => number,
            // Without any in its first part, there can't be others.
            Origin::Recursion(Recursion { rounds: Rounds::First(first), .. }) => first,
            _ => return true,
        };
        if let Some(can_have_rows) = known.borrow().get(number) {
            return *can_have_rows;
        }
        let plan = &self.program.queries[*number].plan;
        // Without keys, there's a group even if there are no rows.
        let has_row = |operator: &&Plan| matches!(operator, Plan::Aggregate { keys, sets, .. } if keys.is_empty() || sets.iter().any(|set| set.is_empty()));
        let can_have_rows = plan.operators().iter().any(has_row) || plan.can_have_rows(&|origin| self.can_have_rows_with(origin, known));
        known.borrow_mut().insert(*number, can_have_rows);
        can_have_rows
    }
}

impl Plan {
    /// Of all columns that come from its tables.
    fn types_of_tables(&self) -> Vec<Type> {
        match self.source() {
            Plan::Join { inputs, .. } => inputs.iter().flat_map(JoinInput::types).collect(),
            _ => self.tables().into_iter().flat_map(|(_, facts)| facts.columns.iter().map(|column| column.ty)).collect(),
        }
    }

    /// Whether anything can be left of its tables, given that for each of them.
    fn can_have_rows(&self, of: &dyn Fn(&Origin) -> bool) -> bool {
        match self.source() {
            Plan::Scan { origin, facts } => facts.most_rows > 0 && of(origin) && !self.table_filter().is_some_and(self.never_true()),
            Plan::Join { inputs, tree } => {
                let is_there = |input: usize| matches!(&inputs[input], JoinInput::Table { origin, facts, .. } if facts.most_rows > 0 && of(origin));
                tree.can_have_rows(&Known { is_there: &is_there, is_never_true: &self.never_true() })
            }
            _ => unreachable!("it starts with tables"),
        }
    }
}

impl Plan {
    /// Tells for conditions whether they can't be true for any row of its tables, also because of what's known about their values.
    fn never_true(&self) -> impl Fn(&Expr) -> bool {
        // A plan can have no such conditions, or several.
        let known = LazyCell::new(|| self.bounds_of_tables());
        move |condition| {
            // Something in it can be null for all rows.
            let needs_more = condition.needs(&|_| false, &|_| false);
            // An outer join can make any of them null.
            needs_more || is_never_true(&condition.as_filter().simplified(&|number| Bounds { nullable: true, ..known[number] }))
        }
    }
}

/// What's known about the inputs of a join: whether they can have rows, and whether a condition about them can't be true.
struct Known<'a> {
    is_there: &'a dyn Fn(usize) -> bool,
    is_never_true: &'a dyn Fn(&Expr) -> bool,
}

impl JoinTree {
    /// The same without sides that have no rows, if there are any that others can do without. `None` if all of them have to stay.
    fn without_empty(&self, known: &Known) -> Option<JoinTree> {
        match self {
            JoinTree::Table(_) => None,
            JoinTree::Inner { parts, on } => {
                let new: Vec<Option<JoinTree>> = parts.iter().map(|part| part.without_empty(known)).collect();
                let is_changed = new.iter().any(Option::is_some);
                is_changed.then(|| JoinTree::Inner { parts: new.into_iter().zip(parts).map(|(new, part)| new.unwrap_or_else(|| part.clone())).collect(), on: on.clone() })
            }
            JoinTree::Other { kind, left, right, on } => {
                let [new_left, new_right] = [left, right].map(|side| side.without_empty(known));
                let has_matches = right.can_have_rows(known) && (kind.keeps_right() || !on.as_ref().is_some_and(known.is_never_true));
                let keeps_left = !matches!(kind, JoinKind::Semi) && !matches!(kind, JoinKind::Best(best) if !best.keeps_left);
                // If neither side stays, there are no rows at all.
                if !has_matches && keeps_left {
                    return Some(new_left.unwrap_or_else(|| (**left).clone()));
                }
                if kind.keeps_right() && !left.can_have_rows(known) {
                    return Some(new_right.unwrap_or_else(|| (**right).clone()));
                }
                if new_left.is_none() && new_right.is_none() {
                    return None;
                }
                let [left, right] = [(new_left, left), (new_right, right)].map(|(new, old)| Box::new(new.unwrap_or_else(|| (**old).clone())));
                Some(JoinTree::Other { kind: kind.clone(), left, right, on: on.clone() })
            }
        }
    }

    fn can_have_rows(&self, known: &Known) -> bool {
        let is_possible = |on: &Option<Expr>| !on.as_ref().is_some_and(known.is_never_true);
        match self {
            JoinTree::Table(input) => (known.is_there)(*input),
            JoinTree::Inner { parts, on } => is_possible(on) && parts.iter().all(|part| part.can_have_rows(known)),
            JoinTree::Other { kind: JoinKind::Best(best), left, right, on } => {
                let (left, right) = (left.can_have_rows(known), right.can_have_rows(known));
                best.keeps_left && left || best.keeps_right && right || is_possible(on) && left && right
            }
            JoinTree::Other { kind: JoinKind::Full, left, right, .. } => left.can_have_rows(known) || right.can_have_rows(known),
            JoinTree::Other { kind: JoinKind::Semi, left, right, on } => is_possible(on) && left.can_have_rows(known) && right.can_have_rows(known),
            JoinTree::Other { left, .. } => left.can_have_rows(known),
        }
    }
}

fn is_never_true(condition: &Expr) -> bool {
    condition.conjuncts().into_iter().any(|part| matches!(part.kind, ExprKind::Constant(0) | ExprKind::Null))
}
