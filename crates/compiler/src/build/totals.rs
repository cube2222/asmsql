//! Pipelines for queries without groups.

use super::{Ending, Query, Table, output, states::{Extreme, Kept, State, Stored}, steps::Steps};
use crate::{Input, Layout, Step, Totals};

/// How many numbers a loop keeps at most, so that all of them stay in registers. More of them get another
/// loop, although each one filters the rows again. With 60 sums, everything from 8 to 20 is about equally fast,
/// and a single loop that keeps them in memory is up to 30% slower.
const PER_LOOP: usize = 16;

pub fn build(query: &Query, ending: &Ending, table: &mut Table) -> Totals {
    let stored = Stored::total(query, table);
    let (mut loops, mut room): (Vec<Vec<&Kept>>, usize) = (vec![], 0);
    for kept in &stored.states {
        if room < kept.fields.len() {
            loops.push(vec![]);
            room = PER_LOOP;
        }
        room -= kept.fields.len();
        loops.last_mut().unwrap().push(kept);
    }
    let aggregates = loops.iter().map(|states| table.over_table(&Layout::default(), |table| vec![aggregate(table, states)])).collect();
    let passed = stored.fields(&State::Rows).filter(|_| !table.filter.is_empty()).map(|fields| fields.start);
    let halves = stored.states.iter().filter(|kept| matches!(kept.state, State::Halves(_))).map(|kept| [kept.fields.start, kept.fields.start + 1]).collect();
    let (rows, output) = output::of_groups(query, ending, table, &stored);
    Totals { aggregates, passed, halves, rows, output }
}

/// The loop that calculates some of the states.
fn aggregate(table: &mut Table, states: &[&Kept]) -> crate::Loop {
    let mut steps = Steps::default();
    table.filter(&mut steps);
    for Kept { state, fields } in states {
        let slot = fields.start;
        match state {
            State::Rows => steps.push(Step::CountRows { slot }),
            State::Values(exprs) => {
                let values = exprs.iter().map(|expr| table.expression(&mut steps, expr)).collect();
                steps.push(Step::CountValues { values, slot });
            }
            State::Sum(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::Sum { value, slot });
            }
            State::Halves(expr) => {
                let value = table.expression(&mut steps, expr);
                if table.bounds(expr).is_narrow() {
                    // Even the sum of 2^31 of them fits, and larger ones are only put together at the end.
                    steps.push(Step::Sum { value, slot });
                } else {
                    steps.push(Step::SumLow { value, slot });
                    steps.push(Step::SumHigh { value, slot: slot + 1 });
                }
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
