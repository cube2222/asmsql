//! Pipelines for queries without groups.

use super::{Ending, Query, Table, groups::text_and_present, order::Packing, output::{self, Complete}, states::{Extreme, Kept, State, Stored}, steps::Steps};
use crate::{Aggregate, Arithmetic, Bounds, Expr, ExtremeOfColumn, Facts, Input, Layout, OverTable, Sample, SortKey, Step, TextFunction, Totals, Type, Value, GroupHashing};

/// How many numbers a loop keeps at most, so that all of them stay in registers. More of them get another
/// loop, although each one filters the rows again. With 60 sums, everything from 8 to 20 is about equally fast,
/// and a single loop that keeps them in memory is up to 30% slower.
const PER_LOOP: usize = 16;

/// The same for texts. Each one takes much more code, so with all of them in a single loop, a few dozen columns would be too many.
const TEXTS_PER_LOOP: usize = 8;

pub fn build(query: &Query, ending: &Ending, table: &mut Table) -> Totals {
    let facts = table.facts();
    let stored = Stored::total(query, &facts, table.has_filter());
    let (mut loops, mut room): (Vec<Vec<&Kept>>, usize) = (vec![], 0);
    let (texts, numbers): (Vec<&Kept>, Vec<&Kept>) = stored.states.iter().partition(|kept| matches!(kept.state, State::ExtremeText { .. }));
    let (sketches, numbers): (Vec<&Kept>, Vec<&Kept>) = numbers.into_iter().partition(|kept| matches!(kept.state, State::Sketch(_)));
    let (samples, numbers): (Vec<&Kept>, Vec<&Kept>) = numbers.into_iter().partition(|kept| matches!(kept.state, State::Sample { .. }));
    for kept in numbers {
        if room < kept.fields.len() {
            loops.push(vec![]);
            room = PER_LOOP;
        }
        room -= kept.fields.len();
        loops.last_mut().unwrap().push(kept);
    }
    let aggregates: Vec<OverTable> = loops.iter().map(|states| table.over_table(&Layout::default(), |table| vec![aggregate(table, states)])).collect();
    let texts: Vec<OverTable> = texts.chunks(TEXTS_PER_LOOP).map(|texts| extreme_texts(table, &stored.layout, texts)).collect();
    let sketches: Vec<OverTable> = sketches.into_iter().map(|kept| sketch(table, &stored.layout, kept)).collect();
    let samples: Vec<Sample> = samples.into_iter().map(|kept| sample(table, kept)).collect();
    let passed = stored.fields(&State::Rows).filter(|_| !table.filter.is_empty()).map(|fields| fields.start);
    let halves = stored.states.iter().filter(|kept| matches!(kept.state, State::Halves(_))).map(|kept| [kept.fields.start, kept.fields.start + 1]).collect();
    let can_fail = table.can_fail() || table.filter_can_fail() || aggregates.iter().chain(&texts).chain(&sketches).chain(samples.iter().map(|sample| &sample.values)).any(|pipeline| pipeline.all.can_fail());
    let extremes = if can_fail { None } else { extremes(query, &facts, &stored) };
    let (rows, group_table, output) = output::of_groups(Complete { query, facts: &facts, stored: &stored, view: None, first: None }, ending);
    Totals { aggregates, texts, sketches, samples, passed, halves, extremes: extremes.unwrap_or_default(), rows, table: group_table, output }
}

/// If the query is only about these. `None` if there's anything else.
fn extremes(query: &Query, facts: &Facts, stored: &Stored) -> Option<Vec<ExtremeOfColumn>> {
    if !query.aggregates.iter().all(|aggregate| matches!(aggregate, Aggregate::Min(_) | Aggregate::Max(_))) {
        return None;
    }
    let extreme = |kept: &Kept| {
        let (value, largest) = match &kept.state {
            State::Extreme { value, largest } | State::ExtremeText { value, largest } => (value, *largest),
            // It's only counted to know whether there are any values.
            _ => return None,
        };
        // Sorting puts the best value first.
        let bounds = |number: usize| Bounds { nullable: false, ..facts.of(number) };
        let sort = [SortKey { expr: value.clone(), descending: largest, nulls_first: false }];
        let ending = Ending { sort: &sort, first_of_each: None, offset: 0, limit: Some(1), windows: None, outputs: &[], text: None };
        let key = Packing::new(&ending, vec![], facts.estimated_rows, false, &bounds).and_then(|packing| packing.first_key(&bounds));
        let start = if value.ty.is_text() { 0 } else { Extreme::new(value.bounds_in(facts), largest).start };
        Some(key.map(|key| ExtremeOfColumn { key, field: kept.fields.start, start, largest }))
    };
    stored.states.iter().filter_map(extreme).collect()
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
        for Kept { state, fields, .. } in states {
            let State::ExtremeText { value, largest } = state else { unreachable!("the others are numbers") };
            let text = [value.clone(), value.clone().rest()].map(|number| table.expression(&mut steps, &number));
            let value = text_and_present(&mut steps, text, table.bounds(value).nullable);
            steps.push(Step::RaiseText { field: fields.start, value, largest: *largest });
        }
        loops.push(steps.build(Input::Buffer { filtered }));
        loops
    })
}

/// Adds the hashes of all values to a [`Sketch`](crate::Sketch).
fn sketch(table: &mut Table, layout: &Layout, Kept { state, fields, .. }: &Kept) -> OverTable {
    let State::Sketch(value) = state else { unreachable!("it's about these") };
    table.over_table(layout, |table| {
        let mut steps = Steps::default();
        table.filter(&mut steps);
        let nullable = table.bounds(value).nullable;
        if nullable {
            steps.keep(&value.clone().is_present(), &mut |steps, input| table.passing_input(steps, input));
        }
        let of = if value.ty.is_text() { Expr::of_text(TextFunction::Hash, value.clone()) } else { value.clone() };
        let of = (table.expression(&mut steps, &of), if value.ty.is_text() { TextFunction::Hash.stored() } else { value.ty.stored() });
        let hash = steps.add(|out| Step::Hash { out, of: vec![of], hashing: GroupHashing::default() });
        steps.push(Step::Buffer { hash: Some(hash) });
        let hashes = steps.build(Input::Batch);
        let mut steps = Steps::default();
        steps.push(Step::OnlyGroup);
        let hash = steps.add(Step::BufferedHash);
        steps.push(Step::Sketch { field: fields.start, hash });
        vec![hashes, steps.build(Input::Buffer { filtered: table.is_filtered() || nullable })]
    })
}

/// Writes down the values of some rows, whose numbers the runtime chooses.
fn sample(table: &mut Table, Kept { state, fields, .. }: &Kept) -> Sample {
    let State::Sample { of, ranks } = state else { unreachable!("it's about these") };
    let values = table.over_table(&Layout::default(), |table| {
        let mut steps = Steps::default();
        table.filter(&mut steps);
        if table.bounds(of).nullable {
            steps.keep(&of.clone().is_present(), &mut |steps, input| table.passing_input(steps, input));
        }
        let value = table.expression(&mut steps, of);
        steps.push(Step::Output { cells: vec![value] });
        vec![steps.build(Input::Buffer { filtered: true })]
    });
    Sample { values, field: fields.start, ranks: ranks.clone() }
}

/// The loop that calculates some of the states.
fn aggregate(table: &mut Table, states: &[&Kept]) -> crate::Loop {
    let mut steps = Steps::default();
    table.filter(&mut steps);
    for Kept { state, fields, .. } in states {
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
            State::Spread { kind, values: exprs } => {
                let values: Vec<Value> = exprs.iter().map(|expr| table.expression(&mut steps, expr)).collect();
                steps.push(Step::CountValues { values: values.clone(), slot });
                // The distances, and then their products.
                let mut distances = vec![];
                for (number, value) in values.iter().enumerate() {
                    let start = steps.add(|out| Step::Slot { out, slot: slot + 1 + number });
                    let distance = steps.float_arithmetic(Arithmetic::Subtract, *value, start, Type::Float64);
                    steps.push(Step::SumFloats { value: distance, slot: slot + 1 + values.len() + number });
                    distances.push(distance);
                }
                for (a, b) in kind.products() {
                    let product = steps.float_arithmetic(Arithmetic::Multiply, distances[*a], distances[*b], Type::Float64);
                    steps.push(Step::SumFloats { value: product, slot: slot + 1 + values.len() + distances.len() });
                    distances.push(product);
                }
            }
            State::Product(expr) => {
                let value = table.expression(&mut steps, expr);
                steps.push(Step::MultiplyFloats { value, slot });
            }
            State::Bits { value, is_xor } => {
                let value = table.expression(&mut steps, value);
                steps.push(Step::CombineBits { value, slot, is_xor: *is_xor });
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
            State::ExtremeText { .. } | State::Sketch(_) | State::Sample { .. } => unreachable!("these have loops of their own"),
            State::Texts { .. } | State::Best(_) | State::Different(_) => unreachable!("queries with these have groups or windows"),
        }
    }
    steps.build(Input::Batch)
}
