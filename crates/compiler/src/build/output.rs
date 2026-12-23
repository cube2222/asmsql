//! The last pipeline of a query, which makes the rows of the result, and the one before it if they are
//! sorted.

use super::{Ending, Query, Table, order::Packing, states::{State, Stored}, steps::Steps};
use crate::{Aggregate, Bounds, Input, Order, Output, OutputColumn, Pipeline, Step, Value};

/// Adds the steps for a column of the last operator's input.
type Columns<'a> = &'a mut dyn FnMut(&mut Steps, usize) -> Value;

/// For queries that aren't about groups. Goes straight from batches of the table to rows.
pub fn of_rows(ending: &Ending, table: &mut Table) -> Output {
    let schema = table.schema;
    let bounds = |number: usize| schema.columns[number].bounds();
    let packing = Packing::new(ending, schema.rows, &bounds);
    let best = packing.as_ref().filter(|packing| packing.keeps_best);

    let (mut loops, mut is_checked) = (vec![], false);
    let filtered = table.filter.is_some() || best.is_some();
    if filtered {
        let mut steps = Steps::default();
        table.filter(&mut steps);
        if let Some(best) = best {
            is_checked = best.keep_best_early(&mut steps, &mut |steps, number| table.column_value(steps, number));
        }
        steps.push(Step::Buffer { hash: None });
        loops.push(steps.build(Input::Batch));
    }
    let mut steps = Steps::default();
    let mut output = finish(&mut steps, ending, packing, is_checked, &mut |steps, number| table.column_value(steps, number), &bounds);
    loops.push(steps.build(Input::Buffer { filtered }));
    output.pipeline = Pipeline { columns: table.columns.clone(), loops, ..Pipeline::default() };
    output
}

/// For queries about groups, once they are complete.
pub fn of_groups(query: &Query, ending: &Ending, table: &Table, stored: &Stored) -> Output {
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
    let bounds = |number: usize| columns[number].1;
    // A single row doesn't have to be sorted.
    let packing = if query.keys.is_empty() { None } else { Packing::new(ending, table.schema.rows, &bounds) };
    let mut output = finish(&mut steps, ending, packing, false, &mut column, &bounds);
    output.pipeline = Pipeline { layout: stored.layout.clone(), loops: vec![steps.build(Input::Groups)], ..Pipeline::default() };
    output
}

/// Adds the steps that make a row, and returns everything but the pipeline with these steps. `is_checked` says
/// whether an earlier loop has skipped all rows that aren't good enough.
fn finish(steps: &mut Steps, ending: &Ending, packing: Option<Packing>, is_checked: bool, column: Columns, bounds: &dyn Fn(usize) -> Bounds) -> Output {
    let (columns, width, order);
    if let Some(packing) = packing {
        packing.append(steps, is_checked, column);
        let mut steps = Steps::default();
        let words: Vec<Value> = (0..packing.words).map(|field| steps.add(|out| Step::Field { out, field })).collect();
        (columns, width) = row(&mut steps, ending, &mut |steps, number| packing.column(steps, &words, number), bounds);
        // Moving rows around costs more than following pointers if they are large.
        let input = if packing.words <= MOST_WORDS_TO_MOVE { Input::Rows } else { Input::RowPointers };
        let output = Pipeline { layout: packing.layout(), loops: vec![steps.build(input)], ..Pipeline::default() };
        let Packing { words, key_bits, keeps_best, .. } = packing;
        order = Some(Order { words, key_bits, keeps_best, first: packing.first_key(), output });
    } else {
        (columns, width) = row(steps, ending, column, bounds);
        order = None;
    }
    Output { pipeline: Pipeline::default(), order, offset: ending.offset, limit: ending.limit, columns, width }
}

/// The largest rows that are moved when they are sorted. For others, it's a pointer to them.
pub const MOST_WORDS_TO_MOVE: usize = 2;

/// Adds the steps that append a row to the result, and returns where each column is in it.
fn row(steps: &mut Steps, ending: &Ending, column: Columns, bounds: &dyn Fn(usize) -> Bounds) -> (Vec<OutputColumn>, usize) {
    let (mut cells, mut columns) = (vec![], vec![]);
    for expr in ending.outputs {
        let value = steps.expression(expr, column);
        let mut cell = |value| {
            cells.push(value);
            cells.len() - 1
        };
        columns.push(if expr.bounds(bounds).nullable {
            let whole = cell(steps.add(|out| Step::OrZero { out, value }));
            OutputColumn { ty: expr.ty, value: whole, present: Some(cell(steps.add(|out| Step::Present { out, value }))) }
        } else {
            OutputColumn { ty: expr.ty, value: cell(value), present: None }
        });
    }
    let width = cells.len();
    steps.push(Step::Output { cells });
    (columns, width)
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
    let rows = table.schema.rows;
    match aggregate {
        Aggregate::CountRows => (state(steps, State::Rows).unwrap(), Bounds { min: 0, max: rows as i64, nullable: false }),
        Aggregate::Sum(expr) => {
            let sum = state(steps, State::Sum(expr.clone())).unwrap_or_else(|| {
                let [low, high] = [State::Low(expr.clone()), State::High(expr.clone())].map(|half| state(steps, half).unwrap());
                steps.add(|out| Step::Whole { out, low, high })
            });
            let of = table.bounds(expr);
            let all = |value: i64| (value as i128 * rows as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
            let bounds = |nullable| Bounds { min: of.min.min(all(of.min)), max: of.max.max(all(of.max)), nullable };
            // Groups have at least one row, unless there are no keys.
            let can_be_empty = of.nullable || stored.layout.keys == stored.tagged as usize;
            if !can_be_empty {
                return (sum, bounds(false));
            }
            let count = state(steps, State::Values(expr.clone())).or_else(|| state(steps, State::Rows)).unwrap();
            (steps.add(|out| Step::NullIfNone { out, value: sum, count }), bounds(true))
        }
    }
}
