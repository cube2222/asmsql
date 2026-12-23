//! Pipelines for queries without groups.

use super::{Ending, Query, Table, output, states::{Extreme, State, Stored}, steps::Steps};
use crate::{Input, Pipeline, Step, Totals};

/// How many numbers a loop keeps at most, so that all of them stay in registers. More of them get another
/// loop, although each one filters the rows again. With 60 sums, everything from 8 to 20 is about equally fast,
/// and a single loop that keeps them in memory is up to 30% slower.
const PER_LOOP: usize = 16;

pub fn build(query: &Query, ending: &Ending, table: &mut Table) -> Totals {
    let stored = Stored::total(query, table);
    let slots: Vec<(usize, &State)> = stored.states.iter().enumerate().map(|(i, state)| (stored.layout.keys + i, state)).collect();
    let loops: Vec<_> = slots.chunks(PER_LOOP).map(|states| aggregate(table, states)).collect();
    let pipeline = |body| Pipeline { columns: table.columns.clone(), loops: vec![body], ..Pipeline::default() };
    let passed = stored.field(&State::Rows).filter(|_| !table.filter.is_empty());
    let is_low = |(_, state): &&(usize, &State)| matches!(state, State::Low(_));
    let halves = slots.iter().filter(is_low).map(|(slot, _)| [*slot, slot + 1]).collect();
    Totals { aggregates: loops.into_iter().map(pipeline).collect(), passed, halves, output: output::of_groups(query, ending, table, &stored) }
}

/// The loop that calculates some of the states.
fn aggregate(table: &mut Table, states: &[(usize, &State)]) -> crate::Loop {
    let mut steps = Steps::default();
    table.filter(&mut steps);
    for &(slot, state) in states {
        match state {
            // Even the sum of 2^31 of them fits, and larger ones are only put together at the end.
            State::Low(expr) if table.bounds(expr).is_narrow() => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::Sum { value, slot });
            }
            State::High(expr) if table.bounds(expr).is_narrow() => {}
            State::Rows => steps.push(Step::CountRows { slot }),
            State::Values(exprs) => {
                let values = exprs.iter().map(|expr| table.expression(&mut steps, expr)).collect();
                steps.push(Step::CountValues { values, slot });
            }
            State::Sum(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::Sum { value, slot });
            }
            State::Low(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::SumLow { value, slot });
            }
            State::High(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::SumHigh { value, slot });
            }
            State::Extreme { value: expr, largest } => {
                let value = table.expression(&mut steps, expr);
                let start = Extreme::new(table.bounds(expr), *largest).start;
                steps.push(Step::Extreme { value, slot, start, largest: *largest });
            }
        }
    }
    steps.build(Input::Batch)
}
