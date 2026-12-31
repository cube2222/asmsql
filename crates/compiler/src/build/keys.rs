//! Makes the numbers by which rows of a stored table are found, both for these rows and for those that look them up.

use super::{Table, filter::narrow, numbers, steps::Steps};
use crate::{Bounds, Expr, ExprKind, Input, KeyRows, Pipeline, Step, Value};

impl Table<'_> {
    /// Makes the numbers of a key. `known` is about the columns in the rows that it gets.
    pub fn key_rows(&mut self, parts: &[&Expr], known: &[Bounds]) -> KeyRows {
        let mut key = key_rows(parts.iter().copied(), known, &mut |steps, input, bounds| self.input(steps, input, bounds));
        key.pipeline.columns = self.columns.clone();
        key
    }
}

/// The same with any columns, which the pipeline doesn't have yet. `input` adds the steps that read one of them, or a function of one.
pub fn key_rows<'e>(parts: impl IntoIterator<Item = &'e Expr>, known: &[Bounds], input: &mut dyn FnMut(&mut Steps, &Expr, Bounds) -> Value) -> KeyRows {
    let parts: Vec<Expr> = parts.into_iter().map(|part| part.simplified(&|number| known[number])).collect();
    let is_nullable = |column: &Expr| matches!(column.kind, ExprKind::Column(number) if known[number].nullable);
    let needs_values = parts.iter().any(|part| part.is_null_without(&|_| true)) || !parts.iter().flat_map(Expr::columns).any(is_nullable);
    let nullable = parts.iter().filter(|part| part.bounds(&|number| known[number]).nullable);
    let present: Vec<Expr> = nullable.map(|part| part.clone().is_present()).collect();
    let (mut loops, filtered) = (vec![], !present.is_empty());
    if filtered {
        let mut steps = Steps::default();
        for condition in &present {
            steps.keep(condition, &mut |steps, value| input(steps, value, value.bounds(&|number| known[number])));
        }
        steps.push(Step::Buffer { hash: None });
        loops.push(steps.build(Input::Batch));
    }
    let known = narrow(&present, known.to_vec());
    let mut steps = Steps::default();
    let (mut cells, mut texts) = (vec![], vec![]);
    for part in parts {
        texts.extend(part.ty.is_text().then_some(cells.len()));
        for number in numbers(part) {
            let value = steps.expression(&number, &mut |steps, value| input(steps, value, value.bounds(&|number| known[number])));
            cells.push(if steps.bounds(value).nullable { steps.add(|out| Step::OrZero { out, value }) } else { value });
        }
    }
    let width = cells.len();
    steps.push(Step::Output { cells });
    loops.push(steps.build(Input::Buffer { filtered }));
    KeyRows { pipeline: Pipeline { loops, ..Pipeline::default() }, can_be_null: filtered, needs_values, width, texts }
}
