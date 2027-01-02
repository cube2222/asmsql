//! What to do if a recursion turns out to have no end. That's only an error if the result really needs its rows:
//!
//! ```text
//! SELECT count(*) FROM r JOIN (SELECT x FROM t WHERE x > 10) AS e ON true     nothing needs them if `e` has no rows
//! SELECT CASE WHEN x > 5 THEN (SELECT count(*) FROM r) END FROM t             only rows where `x` is larger than 5 need them
//! ```
//!
//! At first, only the recursion can't run. Once that goes for everything else that's left, there are three ways around it, and all of them are certain:
//!
//! - **Any row:** `x IN (SELECT 6 FROM r)` only asks whether `r` has any rows, so the ones that are there by now are enough.
//! - **No match:** if the tables that are joined with it have no row that could get a match, [`Planner::drop_empty_sides`] leaves it out.
//! - **Only a value:** an aggregate without keys always has a single row. So that's there without the recursion, and only its values fail, for every row that needs them.
//!   Other subqueries run again for only these rows, as after any other error.
//!
//! None of this happens before a recursion has turned out to be endless, so it costs nothing for all others.

use super::{Decision, Finished, For, Part, Planner, Running, Then, duplicates::Join, joins::simplified};
use crate::{
    ColumnType, Constants, Error, Expr, ExprKind, First, JoinInput, JoinKind, JoinTree, Origin, Plan, Query, Recursion, Result, Rounds, Type, Wanted, plan::{Kept, Numbering, conditions_of}, plan::become_exact,
};
use std::{cell::RefCell, collections::BTreeSet};

/// Looks for rows of the tables that are joined with something that can't run.
#[derive(Debug)]
pub struct Check {
    /// The query that has a row if they do.
    query: usize,
    /// The one that joins them, with the plan that it had.
    reader: usize,
    plan: Plan,
    /// The inputs of its join that make no difference if there's none.
    unneeded: Vec<usize>,
}

impl Check {
    pub fn query(&self) -> usize {
        self.query
    }
}

impl Planner<'_> {
    /// Once nothing can run anymore: whether there's something new to try without the recursions that have no end. If not, that's the error.
    pub(super) fn avoid_endless(&mut self) -> Result<bool> {
        // A recursion that still runs can change what's needed.
        if !self.running.is_empty() || !self.states.iter().any(|state| state.is_endless) {
            return Ok(false);
        }
        // Everything that needs one without an end. What a query reads comes before it.
        let mut blocked: Vec<usize> = vec![];
        for number in self.order() {
            if self.states[number].is_endless || self.program.queries[number].plan.queries().iter().any(|inner| blocked.contains(inner)) {
                blocked.push(number);
            }
        }
        let complete = || blocked.iter().copied().filter(|number| self.is_complete(*number));
        if let Some((number, plan)) = complete().find_map(|number| Some((number, self.with_any_rows(number)?))) {
            self.decided(|planner| Decision::WithoutEndless { query: planner.name_of_query(number), why: "only existence counts" });
            self.set_plan(number, plan);
            return Ok(true);
        }
        if let Some((reader, (rows, unneeded))) = complete().find_map(|number| Some((number, self.unchecked(number)?))) {
            self.states[reader].checked.push(rows.clone());
            let query = self.add(Query::new(rows, vec!["1".into()]));
            self.check = Some(Check { query, reader, plan: self.program.queries[reader].plan.clone(), unneeded });
            return Ok(true);
        }
        if let Some((number, plan)) = complete().find_map(|number| Some((number, self.program.queries[number].plan.without_aggregating()?))) {
            self.decided(|planner| Decision::WithoutEndless { query: planner.name_of_query(number), why: "always one row" });
            self.has_endless = true;
            self.set_plan(number, plan);
            return Ok(true);
        }
        let own = |number: &usize| self.program.queries[*number].can_fail_without_reason.filter(|subquery| !self.known.failed.contains(subquery));
        if let Some(subquery) = blocked.iter().find_map(own) {
            self.run_where_needed(subquery);
            return Ok(true);
        }
        let first = self.program.first.iter().find(|first| blocked.contains(&first.query) && self.is_complete(first.query)).copied();
        self.fail_where_needed(first.ok_or(Error::Endless)?);
        Ok(true)
    }

    pub(super) fn find_check(&self, Check { query, .. }: &Check) -> Option<(Part, Running)> {
        self.find(*query, For::Check, Then::Store { types: vec![Type::Int32], columns: vec![0], unless: None, adds_to: None, grows: false }, None, &RefCell::default())
    }

    /// Without any rows, the others don't have to run.
    pub(super) fn finish_check(&mut self, has_rows: bool) {
        let Check { reader, mut plan, unneeded, .. } = self.check.take().expect("it was running");
        if has_rows || self.program.queries[reader].plan != plan {
            return;
        }
        self.decided(|planner| Decision::WithoutEndless { query: planner.name_of_query(reader), why: "no matches" });
        let Plan::Join { inputs, .. } = plan.source_mut() else { unreachable!("it has a join") };
        for input in unneeded {
            let JoinInput::Table { origin, facts, .. } = &mut inputs[input] else { unreachable!("it's a table") };
            (*origin, *facts) = Constants::nothing(facts.columns.iter().map(|column| column.ty));
        }
        self.set_plan(reader, plan);
        let _ = self.drop_tables(reader) || self.drop_empty_sides(reader);
    }

    /// Gives a subquery a value that fails, but only for rows that need it.
    pub(super) fn fail_where_needed(&mut self, First { query, subquery, wanted }: First) {
        let ty = if wanted == Wanted::Exists { Type::Boolean } else { self.program.queries[query].types()[0] };
        self.known.values.insert(subquery, Expr::failing(ty));
        self.program.first.retain(|first| first.subquery != subquery);
        (self.is_outdated, self.has_endless) = (true, true);
    }

    /// The same query with the rows so far of recursions that have no end, wherever all that matters is whether there are any.
    fn with_any_rows(&self, number: usize) -> Option<Plan> {
        let mut plan = self.program.queries[number].plan.clone();
        let Plan::Join { inputs, tree } = plan.source_mut() else { return None };
        let numbering = Numbering::new(inputs);
        let used: BTreeSet<usize> = tree.exprs().into_iter().flat_map(Expr::column_numbers).collect();
        let mut is_changed = false;
        for input in tree.only_there() {
            let JoinInput::Table { origin, facts, .. } = &mut inputs[input] else { continue };
            let Origin::Query(query) = *origin else { continue };
            let Some(Recursion { rounds: Rounds::SoFar { all, .. }, .. }) = self.recursion(query).filter(|_| self.states[query].is_endless) else { continue };
            let Finished { stored, columns, .. } = &self.results[&all];
            if stored.facts.most_rows > 0 && used.range(numbering.columns_of(input)).next().is_none() {
                *origin = Origin::Stored(all);
                become_exact(facts, &stored.facts, columns);
                is_changed = true;
            }
        }
        is_changed.then_some(plan)
    }

    /// Rows that weren't looked for yet, and what's unneeded if there are none.
    fn unchecked(&self, number: usize) -> Option<(Plan, Vec<usize>)> {
        let plan = &self.program.queries[number].plan;
        let Plan::Join { inputs, tree } = plan.source() else { return None };
        // With `v.x > 5` as a condition, `r LEFT JOIN v` has no rows without a match. That can also be a condition for groups.
        let tree = plan.conditions_for_keys().into_iter().fold(tree.clone(), JoinTree::filtered);
        let tree = &simplified(&tree, inputs).tree;
        // All others need something that can't run, or are different in each round.
        let is_there = |origin: &Origin| matches!(origin, Origin::Table(_) | Origin::Stored(_) | Origin::Constants(_) | Origin::Progression(_));
        let is_free = |input: usize| matches!(&inputs[input], JoinInput::Table { origin, .. } if origin.parts().into_iter().all(is_there));
        let (join, mut found) = (Join { inputs, tree, numbering: Numbering::new(inputs), used: BTreeSet::new() }, vec![]);
        tree.find_rows(&is_free, &join, &mut found);
        let on_its_own = |(tree, unneeded): (JoinTree, Vec<usize>)| {
            if tree.tables().is_empty() {
                let (origin, facts) = Constants::row();
                let rows = Plan::Scan { origin, facts }.filtered(tree.into_condition());
                return (Plan::Project { input: Box::new(rows), columns: vec![Expr::constant(1, Type::Int32)] }.with_at_most(1), unneeded);
            }
            let own = tree.needed(inputs, &join.numbering);
            let mut kept = Kept::new(inputs, join.numbering.clone(), |input| own.contains(&input));
            let tree = tree.renumbered(&|input| kept.input(input).expect("it's one of these"), &|column| kept.column(column).expect("it's from one of these"));
            kept.inputs.iter_mut().for_each(|input| if let JoinInput::Table { keeps_order, .. } = input { *keeps_order = false });
            let rows = Plan::Project { input: Box::new(Plan::joined(kept.inputs, tree)), columns: vec![Expr::constant(1, Type::Int32)] };
            (rows.with_at_most(1), unneeded)
        };
        found.into_iter().map(on_its_own).find(|(rows, _)| !self.states[number].checked.contains(rows))
    }
}

impl Expr {
    /// A value that can't be calculated. It has to look as if it could be anything, because rows that can't pass a condition may go away without calculating it.
    fn failing(ty: Type) -> Expr {
        let ExprKind::Parsed { error, .. } = Expr::parsed(Expr::text(b"no end"), Type::Int32).kind else { unreachable!("it's a cast") };
        let failing = |ty: Type| {
            let value = if ty.stored() == ColumnType::Text { Expr { ty, ..Expr::text(b"") } } else { Expr::constant(0, ty) };
            Expr { ty, kind: ExprKind::Parsed { value: Box::new(value), error: error.clone() } }
        };
        Expr::case(failing(Type::Boolean), Expr::null(ty), failing(ty))
    }
}

impl Plan {
    /// What has to be true for a row of its tables, or its group is left out.
    fn conditions_for_keys(&self) -> Vec<Expr> {
        let before = |operator: &Plan| {
            let Plan::Filter { input, predicate } = operator else { return vec![] };
            predicate.conjuncts().into_iter().filter_map(|condition| input.before_grouping(condition.clone())).collect()
        };
        self.operators().into_iter().flat_map(before).collect()
    }

    /// The same with [failing](Expr::failing) values for the first aggregates, if they are about all rows. So it doesn't need any table.
    fn without_aggregating(&self) -> Option<Plan> {
        let above = self.operators();
        let position = above.iter().position(|operator| matches!(operator, Plan::Aggregate { .. }))?;
        let Plan::Aggregate { keys, sets, aggregates, .. } = above[position] else { unreachable!("it's one of these") };
        let (origin, facts) = Constants::row();
        let values = |number: usize| Expr::failing(aggregates[number].ty());
        (keys.is_empty() && sets.is_empty()).then(|| Plan::Scan { origin, facts }.then(&above[position + 1..], &|expr| expr.with_columns(&values)))
    }
}

impl JoinTree {
    /// The tables that only decide whether something else has a match. How often they do that makes no difference, and nothing outside of the join sees their columns.
    fn only_there(&self) -> Vec<usize> {
        fn matched(tree: &JoinTree) -> Vec<usize> {
            match tree {
                JoinTree::Table(input) => vec![*input],
                JoinTree::Inner { parts, .. } => parts.iter().flat_map(matched).collect(),
                JoinTree::Other { kind, .. } if kind.keeps_right() => vec![],
                JoinTree::Other { left, .. } => [matched(left), tree.only_there()].concat(),
            }
        }
        match self {
            JoinTree::Table(_) => vec![],
            JoinTree::Inner { parts, .. } => parts.iter().flat_map(JoinTree::only_there).collect(),
            JoinTree::Other { kind: JoinKind::Semi | JoinKind::Anti | JoinKind::Mark(_) | JoinKind::In(..), left, right, .. } => [left.only_there(), matched(right)].concat(),
            JoinTree::Other { left, right, .. } => [left.only_there(), right.only_there()].concat(),
        }
    }

    /// What's left of it without the tables that can't run. Every row of the whole tree is in here as well, apart from the columns that are missing. So if there's none, that has none either.
    fn reduced(&self, can_run: &dyn Fn(usize) -> bool, join: &Join) -> Option<JoinTree> {
        let is_complete = |tree: &JoinTree| tree.tables().into_iter().all(can_run);
        let are_about = |conditions: &[Expr], parts: &[JoinTree]| {
            let columns: BTreeSet<usize> = parts.iter().flat_map(|part| join.columns_of(part)).collect();
            conditions.iter().map(|condition| condition.column_numbers().is_subset(&columns)).collect::<Vec<bool>>()
        };
        match self {
            _ if is_complete(self) => Some(self.clone()),
            JoinTree::Table(_) => None,
            JoinTree::Other { kind, .. } if kind.keeps_right() => None,
            JoinTree::Inner { parts, on } => {
                let (parts, constants): (Vec<JoinTree>, Vec<JoinTree>) = parts.iter().filter_map(|part| part.reduced(can_run, join)).partition(|part| !part.tables().is_empty());
                let on = conditions_of(on);
                let on = are_about(&on, &parts).into_iter().zip(on).filter_map(|(is_kept, condition)| is_kept.then_some(condition));
                let on = on.chain(constants.into_iter().filter_map(JoinTree::into_condition)).reduce(Expr::and);
                // Without any tables, something like `10 = 11` can be left.
                (!parts.is_empty() || on.is_some()).then_some(JoinTree::Inner { parts, on })
            }
            JoinTree::Other { kind: JoinKind::Semi, left, right, on } => JoinTree::pairs(left, right, on).reduced(can_run, join),
            // Without all of the right side, it isn't known which rows have a match. But no row comes from there alone.
            JoinTree::Other { kind, left, right, on } => {
                let left = left.reduced(can_run, join)?;
                if left.tables().is_empty() {
                    return Some(left);
                }
                let mut conditions = conditions_of(on);
                conditions.extend(kind.values().into_iter().cloned());
                let is_kept = is_complete(right) && !are_about(&conditions, &[left.clone(), (**right).clone()]).contains(&false);
                Some(if is_kept { JoinTree::Other { kind: kind.clone(), left: Box::new(left), right: right.clone(), on: on.clone() } } else { left })
            }
        }
    }

    /// Both sides of a join with all of their matches.
    fn pairs(left: &JoinTree, right: &JoinTree, on: &Option<Expr>) -> JoinTree {
        JoinTree::Inner { parts: vec![left.clone(), right.clone()], on: on.clone() }
    }

    /// Everything that could turn out to have no rows without the tables that can't run, and the tables that are unneeded in that case.
    fn find_rows(&self, can_run: &dyn Fn(usize) -> bool, join: &Join, found: &mut Vec<(JoinTree, Vec<usize>)>) {
        if self.tables().into_iter().all(can_run) {
            return;
        }
        let mut add = |tree: &JoinTree, unneeded: &JoinTree| found.extend(tree.reduced(can_run, join).map(|rows| (rows, unneeded.tables())));
        add(self, self);
        match self {
            JoinTree::Table(_) => {}
            JoinTree::Inner { parts, .. } => parts.iter().for_each(|part| part.find_rows(can_run, join, found)),
            JoinTree::Other { kind, left, right, on } => {
                // A full join also returns the rows of the right side that have no match.
                if !kind.keeps_right() {
                    add(&JoinTree::pairs(left, right, on), right);
                }
                [left, right].into_iter().for_each(|side| side.find_rows(can_run, join, found));
            }
        }
    }
}
