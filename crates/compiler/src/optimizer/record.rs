//! Says what the planner decided, for the record of a statement. Nothing of this happens unless somebody wants to see it.

use super::{For, Planner, Then, narrow::{Attempt, Place}};
use crate::{Added, JoinKind, JoinTree, Origin, Plan};

impl Planner<'_> {
    /// Everything that was decided since the last time.
    pub fn take_notes(&mut self) -> Vec<String> {
        std::mem::take(&mut self.notes)
    }

    pub(super) fn note(&mut self, text: impl FnOnce(&Self) -> String) {
        if self.options.takes_notes {
            let text = text(self);
            self.notes.push(text);
        }
    }

    /// What a part does, and what for.
    pub(super) fn describe_part(&self, number: usize, plan: &Plan, of: &For, then: &Then) -> String {
        format!("part {number}, {}: {}", self.purpose(of, then), self.describe(plan))
    }

    pub(super) fn purpose(&self, of: &For, then: &Then) -> String {
        match (of, then) {
            (For::Result, _) => "the result".to_string(),
            (For::Constant(_), _) => "a constant".into(),
            (For::Query(query), _) => format!("query {query}"),
            (For::Attempt(Attempt { reader, place: Place::Keys(_), .. }), Then::Store { unless: Some(most), .. }) => format!("all keys of the periods that query {reader} reads, if there are fewer than {most}"),
            (For::Attempt(Attempt { reader, place: Place::Length, .. }), _) => format!("how long the periods are that query {reader} reads"),
            (For::Attempt(attempt), Then::Store { unless: Some(most), .. }) => format!("filters for what query {} reads, if there are fewer than {most} rows", attempt.reader),
            (For::Attempt(attempt), _) => format!("filters for what query {} reads", attempt.reader),
            (For::Rounds(recursion), _) => format!("all rounds of query {recursion}"),
            (For::Check, _) => "whether anything could need a recursion without an end".into(),
        }
    }

    pub(super) fn describe(&self, plan: &Plan) -> String {
        let tables: Vec<String> = plan.tables().into_iter().map(|(origin, _)| self.name_of(origin)).collect();
        let source = match plan.source() {
            Plan::Join { tree, .. } => {
                let numbers = plan.numbers_of_tables();
                describe_tree(tree, &|input| tables[numbers.iter().position(|number| *number == input).expect("it's a table")].clone())
            }
            _ => tables[0].clone(),
        };
        let above = plan.operators().into_iter().filter_map(|operator| match operator {
            Plan::Filter { .. } => Some("filter".to_string()),
            Plan::Aggregate { keys, sets, .. } if keys.is_empty() && sets.is_empty() => Some("total".into()),
            Plan::Aggregate { keys, sets, .. } if sets.is_empty() => Some(format!("group by {}", keys.len())),
            Plan::Aggregate { sets, .. } => Some(format!("group by {} sets", sets.len())),
            Plan::Window { functions, .. } => Some(format!("{} window functions", functions.len())),
            Plan::Sort { .. } => Some("sort".into()),
            Plan::Limit { rows: Some(rows), .. } => Some(format!("limit {rows}")),
            _ => None,
        });
        [source].into_iter().chain(above).collect::<Vec<_>>().join(" → ")
    }

    pub(super) fn name_of(&self, origin: &Origin) -> String {
        match origin {
            Origin::Table(number) => self.sources[*number].name.clone(),
            Origin::Query(number) => format!("query {number}"),
            Origin::Stored(part) => format!("part {part}"),
            Origin::Union { sides, .. } => format!("({})", sides.iter().map(|side| self.name_of(&side.origin)).collect::<Vec<_>>().join(" ∪ ")),
            Origin::Unnested(of) if of.added == Added::Lists => format!("values of lists in {}", self.name_of(&of.side.origin)),
            Origin::Unnested(of) => format!("a series for each row of {}", self.name_of(&of.side.origin)),
            Origin::Chosen(chosen) => format!("the rows of {} at the places in {}", self.name_of(&chosen.of), self.name_of(&chosen.by)),
            Origin::Constants(rows) => format!("{} constant rows", rows.rows),
            Origin::Progression(of) => format!("a series with {} rows", of.rows),
            Origin::Joined => "joined rows".into(),
            Origin::Recursion(recursion) => format!("all rounds of query {}", recursion.next),
            Origin::LastRound(_) => "the last round".into(),
        }
    }
}

fn describe_tree(tree: &JoinTree, name: &dyn Fn(usize) -> String) -> String {
    match tree {
        JoinTree::Table(input) => name(*input),
        JoinTree::Inner { parts, .. } => match &parts.iter().map(|part| describe_tree(part, name)).collect::<Vec<_>>()[..] {
            [only] => only.clone(),
            all => format!("({})", all.join(" ⋈ ")),
        },
        JoinTree::Other { kind, left, right, .. } => {
            let word = match kind {
                JoinKind::Left => "left",
                JoinKind::Full => "full",
                JoinKind::Single => "single",
                JoinKind::Semi => "semi",
                JoinKind::Anti => "anti",
                JoinKind::Mark(_) | JoinKind::In(..) => "mark",
                JoinKind::Best(_) => "best",
            };
            format!("({} {word} {})", describe_tree(left, name), describe_tree(right, name))
        }
    }
}
