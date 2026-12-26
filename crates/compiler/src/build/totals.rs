//! Pipelines for queries without groups.

use super::{Ending, Query, Table, groups::text_and_present, output::{self, Complete}, states::{Extreme, Kept, State, Stored}, steps::Steps};
use crate::{Arithmetic, Input, Layout, OverTable, Step, Totals, Type};

/// How many numbers a loop keeps at most, so that all of them stay in registers. More of them get another
/// loop, although each one filters the rows again. With 60 sums, everything from 8 to 20 is about equally fast,
/// and a single loop that keeps them in memory is up to 30% slower.
const PER_LOOP: usize = 16;

pub fn build(query: &Query, ending: &Ending, table: &mut Table) -> Totals {
    let facts = table.facts();
    let stored = Stored::total(query, &facts, table.has_filter());
    let (mut loops, mut room): (Vec<Vec<&Kept>>, usize) = (vec![], 0);
    let (texts, numbers): (Vec<&Kept>, Vec<&Kept>) = stored.states.iter().partition(|kept| matches!(kept.state, State::ExtremeText { .. }));
    for kept in numbers {
        if room < kept.fields.len() {
            loops.push(vec![]);
            room = PER_LOOP;
        }
        room -= kept.fields.len();
        loops.last_mut().unwrap().push(kept);
    }
    let aggregates = loops.iter().map(|states| table.over_table(&Layout::default(), |table| vec![aggregate(table, states)])).collect();
    let texts = (!texts.is_empty()).then(|| extreme_texts(table, &stored.layout, &texts));
    let passed = stored.fields(&State::Rows).filter(|_| !table.filter.is_empty()).map(|fields| fields.start);
    let halves = stored.states.iter().filter(|kept| matches!(kept.state, State::Halves(_))).map(|kept| [kept.fields.start, kept.fields.start + 1]).collect();
    let (rows, group_table, output) = output::of_groups(Complete { query, facts: &facts, stored: &stored, view: None }, ending);
    Totals { aggregates, texts, passed, halves, rows, table: group_table, output }
}

/// Goes row by row, because text can't be compared in several rows at once.
fn extreme_texts(table: &mut Table, layout: &Layout, states: &[&Kept]) -> OverTable {
    table.over_table(layout, |table| {
        let (mut loops, filtered) = (vec![], table.is_filtered());
        if filtered {
            let mut steps = Steps::default();
            table.filter(&mut steps);
            steps.push(Step::Buffer { hash: None });
            loops.push(steps.build(Input::Batch));
        }
        let mut steps = Steps::default();
        steps.push(Step::OnlyGroup);
        for Kept { state, fields } in states {
            let State::ExtremeText { value, largest } = state else { unreachable!("the others are numbers") };
            let text = [value.clone(), value.clone().rest()].map(|number| table.expression(&mut steps, &number));
            let value = text_and_present(&mut steps, text, table.bounds(value).nullable);
            steps.push(Step::RaiseText { field: fields.start, value, largest: *largest });
        }
        loops.push(steps.build(Input::Buffer { filtered }));
        loops
    })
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
            State::FloatSum(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::SumFloats { value, slot });
            }
            State::Spread(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::CountValues { values: vec![value], slot });
                let start = steps.add(|out| Step::Slot { out, slot: slot + 1 });
                let distance = steps.float_arithmetic(Arithmetic::Subtract, value, start, Type::Float64);
                let square = steps.float_arithmetic(Arithmetic::Multiply, distance, distance, Type::Float64);
                steps.push(Step::SumFloats { value: distance, slot: slot + 2 });
                steps.push(Step::SumFloats { value: square, slot: slot + 3 });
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
            State::ExtremeText { .. } => unreachable!("text has a loop of its own"),
            State::Texts { .. } => unreachable!("queries with these have groups"),
        }
    }
    steps.build(Input::Batch)
}
