//! What's needed of the result of a query. It's put together from everything that reads it.

use super::{Planner, joins::without_common};
use crate::{Expr, ExprKind, Facts, Origin, Plan, plan::Numbering};
use std::{collections::BTreeSet, ops::Range};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Needs {
    /// The columns that anything uses.
    pub columns: BTreeSet<usize>,
    pub rows: Rows,
    /// Whether it matters for anything how often a row comes.
    pub duplicates: bool,
}

impl Needs {
    pub fn add(&mut self, columns: BTreeSet<usize>, conditions: Vec<Expr>, duplicates: bool) {
        self.columns.extend(columns);
        self.rows.add(conditions);
        self.duplicates |= duplicates;
    }
}

/// Some of the rows of a query: those for which everything in one of these lists is true. Without any list, there are none, and an empty list stands for
/// all of them.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rows(Vec<Vec<Expr>>);

/// With more lists than this, checking them for every row could take longer than what's saved.
const MOST_LISTS: usize = 8;

impl Rows {
    pub fn all() -> Self {
        Rows(vec![vec![]])
    }

    /// Also those for which these conditions are true.
    pub fn add(&mut self, conditions: Vec<Expr>) {
        let new = Rows(vec![conditions]);
        if !self.include(&new) {
            self.0.retain(|list| !new.include_list(list));
            self.0.extend(new.0);
        }
    }

    pub fn is_all(&self) -> bool {
        self.0.iter().any(|list| list.is_empty())
    }

    /// Whether these are certainly also all of the other ones.
    pub fn include(&self, other: &Rows) -> bool {
        other.0.iter().all(|list| self.include_list(list))
    }

    fn include_list(&self, list: &[Expr]) -> bool {
        self.0.iter().any(|own| own.iter().all(|condition| list.contains(condition)))
    }

    /// What's true for these rows, but not for all of the other ones. `None` if that's nothing, or too much to check it.
    pub fn condition(&self, other: &Rows) -> Option<Expr> {
        if self.0.len() > MOST_LISTS || self.is_all() {
            return None;
        }
        let is_known = |condition: &Expr| other.0.iter().all(|list| list.contains(condition));
        let and = |list: &Vec<Expr>| list.iter().filter(|condition| !is_known(condition)).cloned().reduce(Expr::and);
        // If nothing is left of one of them, it's true for all of them.
        let any = self.0.iter().map(and).collect::<Option<Vec<Expr>>>()?.into_iter().reduce(Expr::or)?;
        without_common(&any).into_iter().reduce(Expr::and)
    }
}

/// What a query needs of one of its tables. If that's made of several ones, of one of these.
pub struct NeedsOfTable<'a> {
    pub origin: &'a Origin,
    pub facts: &'a Facts,
    pub columns: BTreeSet<usize>,
    /// What's true for all rows that it needs.
    pub conditions: Vec<Expr>,
    /// Whether all that matters is if there's a match in it.
    pub only_matched: bool,
}

impl Planner<'_> {
    /// What a query needs of others, by their numbers.
    pub(super) fn needs_of_inputs(&self, number: usize) -> Vec<(usize, BTreeSet<usize>, Vec<Expr>, bool)> {
        if let Some(recursion) = self.recursion(number) {
            return self.needs_of_rounds(number, recursion);
        }
        let plan = &self.program.queries[number].plan;
        if plan.queries().is_empty() {
            return vec![];
        }
        let has_duplicates = self.has_duplicates(number);
        let of_query = |NeedsOfTable { origin, columns, conditions, only_matched, .. }| match *origin {
            Origin::Query(number) => Some((number, columns, conditions.into_iter().filter(is_ready).collect(), has_duplicates && !only_matched)),
            _ => None,
        };
        plan.needs_of_tables(self.conditions_of_tables(number)).into_iter().filter_map(of_query).collect()
    }

    /// What's true for all rows of each of its tables that a query needs.
    pub(super) fn conditions_of_tables(&self, number: usize) -> Vec<Vec<Expr>> {
        let plan = &self.program.queries[number].plan;
        match &self.states[number].connections {
            Some(connections) => connections.tables.iter().map(|table| table.filter.clone()).collect(),
            // If that's a join, it isn't known yet, or it isn't possible at all.
            None => plan.tables().iter().map(|_| plan.table_filter().map_or(vec![], |filter| filter.conjuncts().into_iter().cloned().collect())).collect(),
        }
    }
}

fn add<'a>(origin: &'a Origin, facts: &'a Facts, columns: BTreeSet<usize>, conditions: Vec<Expr>, only_matched: bool, all: &mut Vec<NeedsOfTable<'a>>) {
    let sides = match origin {
        Origin::Union { sides, .. } => sides,
        Origin::Chosen(chosen) => {
            add(&chosen.by, &chosen.places, BTreeSet::from([0]), vec![], false, all);
            return add(&chosen.of, facts, columns, conditions, only_matched, all);
        }
        Origin::Unnested(of) => {
            // Conditions about the values say nothing about the rows. But all lists are needed, because they decide how often each row comes.
            let rows = of.side.columns.len();
            let is_about_rows = |condition: &Expr| condition.column_numbers().iter().all(|column| *column < rows);
            let of_side = |condition: Expr| condition.with_columns(&|column| of.side.columns[column].clone());
            let conditions = conditions.into_iter().filter(is_about_rows).map(of_side).chain(of.side.filter.iter().flat_map(|filter| filter.conjuncts()).cloned());
            let own = columns.iter().filter(|column| **column < rows).map(|column| &of.side.columns[*column]).chain(&of.lists).chain(&of.side.filter).flat_map(|expr| expr.column_numbers()).collect();
            return add(&of.side.origin, &of.side.facts, own, conditions.collect(), only_matched, all);
        }
        _ => return all.push(NeedsOfTable { origin, facts, columns, conditions, only_matched }),
    };
    for side in sides {
        let own = columns.iter().map(|column| &side.columns[*column]).chain(&side.filter).flat_map(|expr| expr.column_numbers()).collect();
        let of_side = conditions.iter().map(|condition| condition.with_columns(&|column| side.columns[column].clone()));
        let of_side = of_side.chain(side.filter.iter().flat_map(|filter| filter.conjuncts()).cloned());
        add(&side.origin, &side.facts, own, of_side.collect(), only_matched, all);
    }
}

/// Whether a row for which this isn't true can be left out before anything else is known about it.
fn is_ready(condition: &Expr) -> bool {
    !condition.is_fallible() && condition.find(|part| part.kind == ExprKind::Unknown).is_empty()
}

impl Plan {
    /// What it needs of each of its tables. `conditions` are what's true for the rows of these.
    pub(super) fn needs_of_tables(&self, conditions: Vec<Vec<Expr>>) -> Vec<NeedsOfTable<'_>> {
        let (needed, mut all) = (self.needed_columns(), vec![]);
        let only_matched = if let Plan::Join { tree, .. } = self.source() { tree.only_matched() } else { vec![] };
        let tables = self.tables().into_iter().zip(self.columns_of_tables()).zip(self.numbers_of_tables());
        for ((((origin, facts), columns), number), conditions) in tables.zip(conditions) {
            let own = needed.range(columns.clone()).map(|column| column - columns.start).collect();
            add(origin, facts, own, conditions, only_matched.contains(&number), &mut all);
        }
        all
    }

    /// The numbers of the columns that each of its tables has.
    pub fn columns_of_tables(&self) -> Vec<Range<usize>> {
        match self.source() {
            Plan::Join { inputs, .. } => {
                let numbering = Numbering::new(inputs);
                self.numbers_of_tables().into_iter().map(|input| numbering.columns_of(input)).collect()
            }
            _ => self.tables().iter().map(|(_, facts)| 0..facts.columns.len()).collect(),
        }
    }

    /// The numbers of the queries whose results it reads, each as often as it does that.
    pub fn queries(&self) -> Vec<usize> {
        self.tables().into_iter().flat_map(|(origin, _)| origin.queries()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Type;

    /// Whether a condition is true if these columns are.
    fn is_true(condition: &Expr, columns: usize) -> bool {
        match &condition.kind {
            ExprKind::Column(number) => columns >> number & 1 == 1,
            ExprKind::And(parts) => parts.iter().all(|part| is_true(part, columns)),
            ExprKind::Or(parts) => parts.iter().any(|part| is_true(part, columns)),
            _ => unreachable!("there's nothing else"),
        }
    }

    /// For which rows this is true, one bit for each. They are all that there can be with three columns.
    fn rows_of(rows: &Rows) -> u8 {
        (0..8).filter(|columns| rows.0.iter().any(|list| list.iter().all(|condition| is_true(condition, *columns)))).map(|columns| 1 << columns).sum()
    }

    /// Compares it with the rows themselves, for everything that two readers can need.
    #[test]
    fn rows_are_put_together() {
        let lists: Vec<Vec<Expr>> = (0..8).map(|list| (0..3).filter(|number| list >> number & 1 == 1).map(|number| Expr::column(number, Type::Boolean)).collect()).collect();
        let of_two = lists.iter().flat_map(|first| lists.iter().map(move |second| vec![first.clone(), second.clone()]));
        let all: Vec<Rows> = [vec![]].into_iter().chain(lists.iter().map(|list| vec![list.clone()])).chain(of_two).map(Rows).collect();
        for rows in &all {
            assert_eq!(rows.is_all(), rows_of(rows) == u8::MAX, "{rows:?}");
            for list in &lists {
                let mut more = rows.clone();
                more.add(list.clone());
                assert_eq!(rows_of(&more), rows_of(rows) | rows_of(&Rows(vec![list.clone()])), "{rows:?} and {list:?}");
            }
            for other in &all {
                assert_eq!(rows.include(other), rows_of(rows) & rows_of(other) == rows_of(other), "{rows:?} and {other:?}");
                // It decides about each of the other rows in the right way, or not at all.
                let left = rows.condition(other).map_or(u8::MAX, |condition| (0..8).filter(|columns| is_true(&condition, *columns)).map(|columns| 1 << columns).sum());
                let expected = if left == u8::MAX { rows_of(other) } else { rows_of(rows) & rows_of(other) };
                assert_eq!(left & rows_of(other), expected, "{rows:?} of {other:?}");
                assert!(left != u8::MAX || rows.0.is_empty() || rows.0.iter().any(|list| list.iter().all(|condition| other.0.iter().all(|list| list.contains(condition)))), "{rows:?} of {other:?}");
            }
        }
    }
}
