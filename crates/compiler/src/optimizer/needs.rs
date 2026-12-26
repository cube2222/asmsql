//! What's needed of the result of a query. It's put together from everything that reads it.

use super::Planner;
use crate::{Expr, ExprKind, Origin, Plan, plan::Numbering};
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

/// The same for a single table of a plan.
type NeedsOfTable = (usize, BTreeSet<usize>, Vec<Expr>);

impl Planner<'_> {
    /// What a query needs of others, by their numbers.
    pub(super) fn needs_of_inputs(&self, number: usize) -> Vec<NeedsOfTable> {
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
        let (needed, mut all) = (plan.needed_columns(), vec![]);
        for (((origin, _), columns), conditions) in tables.into_iter().zip(plan.columns_of_tables()).zip(conditions) {
            let own = needed.range(columns.clone()).map(|column| column - columns.start).collect();
            add(origin, own, conditions, &mut all);
        }
        all
    }
}

fn add(origin: &Origin, columns: BTreeSet<usize>, conditions: Vec<Expr>, all: &mut Vec<NeedsOfTable>) {
    match origin {
        Origin::Query(number) => all.push((*number, columns, conditions.into_iter().filter(is_ready).collect())),
        Origin::Union { sides, .. } => {
            for side in sides {
                let own = columns.iter().map(|column| &side.columns[*column]).chain(&side.filter).flat_map(|expr| expr.column_numbers()).collect();
                let of_side = conditions.iter().map(|condition| condition.with_columns(&|column| side.columns[column].clone()));
                let of_side = of_side.chain(side.filter.iter().flat_map(|filter| filter.conjuncts()).cloned());
                add(&side.origin, own, of_side.collect(), all);
            }
        }
        _ => {}
    }
}

/// Whether a row for which this isn't true can be left out before anything else is known about it.
fn is_ready(condition: &Expr) -> bool {
    !condition.is_fallible() && !condition.columns().is_empty() && condition.find(|part| part.kind == ExprKind::Unknown).is_empty()
}

impl Plan {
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
