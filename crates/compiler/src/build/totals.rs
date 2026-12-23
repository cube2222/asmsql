//! Pipelines for queries without groups.

use super::{Ending, Query, Table, output, states::{State, Stored}, steps::Steps};
use crate::{ColumnType, Input, Layout, Pipeline, Step, Totals};

pub fn build(query: &Query, ending: &Ending, table: &mut Table) -> Totals {
    let stored = Stored::total(query, table);
    let mut steps = Steps::default();
    table.filter(&mut steps);
    let mut halves = vec![];
    for (i, state) in stored.states.iter().enumerate() {
        let slot = stored.layout.keys + i;
        match state {
            State::Rows => steps.push(Step::CountRows { slot }),
            State::Values(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::CountValues { value, slot });
            }
            State::Low(expr) => {
                let value = table.expression(&mut steps, expr);
                let high = (expr.ty.stored() == ColumnType::Int64).then_some(slot + 1);
                steps.push(Step::Sum { value, low: slot, high });
                halves.push([slot, slot + 1]);
            }
            State::High(_) => {}
            State::Sum(_) => unreachable!("the totals always have halves"),
        }
    }
    let loops = vec![steps.build(Input::Batch)];
    let aggregate = Pipeline { columns: table.columns.clone(), layout: Layout::default(), loops };
    Totals { aggregate, halves, output: output::of_groups(query, ending, table, &stored) }
}
