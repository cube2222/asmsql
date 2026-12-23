//! The pipeline that makes the result from complete groups.

use super::{Query, Table, states::{State, Stored}, steps::Steps};
use crate::{Aggregate, Bounds, Input, Output, OutputColumn, Pipeline, Step, Value};

pub fn build(query: &Query, table: &Table, stored: &Stored) -> Output {
    let mut steps = Steps::default();
    // Before filtering, because a sum that doesn't fit is an error for every group.
    let mut columns = vec![];
    for number in 0..query.keys.len() {
        columns.push(key(&mut steps, query, table, stored, number));
    }
    for aggregate in query.aggregates {
        columns.push(aggregated(&mut steps, table, stored, aggregate));
    }
    let mut column = |_: &mut Steps, number: usize| columns[number].0;
    if let Some(having) = query.having {
        let passes = steps.expression(having, &mut column);
        steps.keep(passes);
    }

    let (mut cells, mut outputs) = (vec![], vec![]);
    for expr in query.outputs {
        let value = steps.expression(expr, &mut column);
        let mut cell = |value| {
            cells.push(value);
            cells.len() - 1
        };
        outputs.push(if expr.bounds(&|number| columns[number].1).nullable {
            let whole = cell(steps.add(|out| Step::OrZero { out, value }));
            OutputColumn { ty: expr.ty, value: whole, present: Some(cell(steps.add(|out| Step::Present { out, value }))) }
        } else {
            OutputColumn { ty: expr.ty, value: cell(value), present: None }
        });
    }
    let width = cells.len();
    steps.push(Step::Output { cells });
    let pipeline = Pipeline { columns: vec![], layout: stored.layout.clone(), loops: vec![steps.build(Input::Groups)] };
    Output { pipeline, columns: outputs, width }
}

/// The value of a key, by its number.
fn key(steps: &mut Steps, query: &Query, table: &Table, stored: &Stored, number: usize) -> (Value, Bounds) {
    let bounds = |number: usize| table.bounds(&query.keys[number]);
    let value = steps.add(|out| Step::Field { out, field: stored.tagged as usize + number });
    if !bounds(number).nullable {
        return (value, bounds(number));
    }
    let tag = steps.add(|out| Step::Field { out, field: 0 });
    let bit = 1 + (0..number).filter(|&other| bounds(other).nullable).count();
    (steps.add(|out| Step::Untag { out, value, tag, bit }), bounds(number))
}

fn aggregated(steps: &mut Steps, table: &Table, stored: &Stored, aggregate: &Aggregate) -> (Value, Bounds) {
    let state = |steps: &mut Steps, state: State| stored.field(&state).map(|field| steps.add(|out| Step::Field { out, field }));
    let bounds = |nullable| Bounds { min: i64::MIN, max: i64::MAX, nullable };
    match aggregate {
        Aggregate::CountRows => (state(steps, State::Rows).unwrap(), Bounds { min: 0, ..bounds(false) }),
        Aggregate::Sum(expr) => {
            let sum = state(steps, State::Sum(expr.clone())).unwrap_or_else(|| {
                let [low, high] = [State::Low(expr.clone()), State::High(expr.clone())].map(|half| state(steps, half).unwrap());
                steps.add(|out| Step::Whole { out, low, high })
            });
            // Groups have at least one row, unless there are no keys.
            let can_be_empty = table.bounds(expr).nullable || stored.layout.keys == stored.tagged as usize;
            if !can_be_empty {
                return (sum, bounds(false));
            }
            let count = state(steps, State::Values(expr.clone())).or_else(|| state(steps, State::Rows)).unwrap();
            (steps.add(|out| Step::NullIfNone { out, value: sum, count }), bounds(true))
        }
    }
}
