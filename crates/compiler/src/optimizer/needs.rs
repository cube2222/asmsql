//! What's needed of the result of a query. It's put together from everything that reads it.

use super::Planner;
use crate::{Expr, ExprKind, Facts, Origin, Plan, plan::Numbering};
use std::{collections::BTreeSet, ops::Range};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Needs {
    /// The columns that anything uses.
    pub columns: BTreeSet<usize>,
    /// For each time that something reads it, the conditions that are true for all rows that are needed there.
    pub rows: Vec<Vec<Expr>>,
}

impl Needs {
    pub fn add(&mut self, columns: BTreeSet<usize>, conditions: Vec<Expr>) {
        self.columns.extend(columns);
        self.rows.push(conditions);
    }
}

/// What a query needs of one of its tables. If that's made of several ones, of one of these.
pub struct NeedsOfTable<'a> {
    pub origin: &'a Origin,
    pub facts: &'a Facts,
    pub columns: BTreeSet<usize>,
    /// What's true for all rows that it needs.
    pub conditions: Vec<Expr>,
}

impl Planner<'_> {
    /// What a query needs of others, by their numbers.
    pub(super) fn needs_of_inputs(&self, number: usize) -> Vec<(usize, BTreeSet<usize>, Vec<Expr>)> {
        let plan = &self.program.queries[number].plan;
        let tables = plan.tables();
        if tables.iter().all(|(origin, _)| origin.queries().is_empty()) {
            return vec![];
        }
        let conditions: Vec<Vec<Expr>> = match &self.states[number].connections {
            Some(connections) => connections.tables.iter().map(|table| table.filter.clone()).collect(),
            // If that's a join, it isn't known yet, or it isn't possible at all.
            None => tables.iter().map(|_| plan.table_filter().map_or(vec![], |filter| filter.conjuncts().into_iter().cloned().collect())).collect(),
        };
        let of_query = |NeedsOfTable { origin, columns, conditions, .. }| match *origin {
            Origin::Query(number) => Some((number, columns, conditions.into_iter().filter(is_ready).collect())),
            _ => None,
        };
        plan.needs_of_tables(conditions).into_iter().filter_map(of_query).collect()
    }
}

fn add<'a>(origin: &'a Origin, facts: &'a Facts, columns: BTreeSet<usize>, conditions: Vec<Expr>, all: &mut Vec<NeedsOfTable<'a>>) {
    let Origin::Union { sides, .. } = origin else { return all.push(NeedsOfTable { origin, facts, columns, conditions }) };
    for side in sides {
        let own = columns.iter().map(|column| &side.columns[*column]).chain(&side.filter).flat_map(|expr| expr.column_numbers()).collect();
        let of_side = conditions.iter().map(|condition| condition.with_columns(&|column| side.columns[column].clone()));
        let of_side = of_side.chain(side.filter.iter().flat_map(|filter| filter.conjuncts()).cloned());
        add(&side.origin, &side.facts, own, of_side.collect(), all);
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
        for (((origin, facts), columns), conditions) in self.tables().into_iter().zip(self.columns_of_tables()).zip(conditions) {
            let own = needed.range(columns.clone()).map(|column| column - columns.start).collect();
            add(origin, facts, own, conditions, &mut all);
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
