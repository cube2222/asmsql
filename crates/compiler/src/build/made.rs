//! Columns that are made from several others: text that's put together, and functions of several values, such as `repeat(s, n)`.
//!
//! They are calculated like columns that are read, once for each row that is left when something needs them. So functions of them, comparisons and
//! sorting work as for any other column, and none of them has to know how it's made.

use super::{Table, numbers, steps::Steps};
use crate::{
    Bounds, Column, EachValue, Estimate, Expr, ExprKind, Facts, Input, Made, MadeOf, Nulls, Pipeline, PipelineColumn, RowFunction, Step, TextPart, Type, Value,
    has_only_digits, lists::{ListRow, values_of}, print::longest,
};
use std::sync::Arc;

impl Table<'_> {
    /// The position of a column with it.
    pub fn made(&mut self, expr: &Expr) -> usize {
        if let Some(position) = self.columns.iter().position(|column| column.made.as_ref().is_some_and(|made| made.expr == *expr)) {
            return position;
        }
        // Nothing says which filters have run before.
        let known = self.all.all_bounds();
        let known = |number: usize| known[number];
        let mut steps = Steps::default();
        let how = match &expr.kind {
            ExprKind::Concat(parts) => self.put_together(&mut steps, parts, &known),
            ExprKind::OfRow { function, values } => {
                self.values_of(&mut steps, function.nulls(), values, &known);
                MadeOf::Function(*function)
            }
            ExprKind::EachValue { list, value } => {
                self.values_of(&mut steps, Nulls::Result, std::slice::from_ref(&**list), &known);
                MadeOf::Values(Box::new(EachValue::new(values_of(list.ty).expect("it's a list"), value)))
            }
            _ => unreachable!("{expr:?} isn't made from several columns"),
        };
        let pipeline = Pipeline { columns: self.columns.clone(), loops: vec![steps.build(Input::Buffer { filtered: false })], ..Pipeline::default() };
        // Even without any columns, a calculation can fail, so that it isn't a constant.
        let number = expr.column_numbers().first().copied().unwrap_or(0);
        let nullable = expr.bounds(&known).nullable;
        let made = Some(Arc::new(Made { expr: expr.clone(), pipeline, how }));
        self.columns.push(PipelineColumn { number, function: None, of: None, comparison: None, made, ty: expr.ty.stored(), nullable });
        self.columns.len() - 1
    }

    /// Adds the steps for the numbers that a value is stored as.
    fn numbers_of(&mut self, steps: &mut Steps, value: &Expr, known: &dyn Fn(usize) -> Bounds) -> Vec<Value> {
        numbers(value.clone()).iter().map(|number| steps.expression(number, &mut |steps, input| self.input(steps, input, input.bounds(known)))).collect()
    }

    fn put_together(&mut self, steps: &mut Steps, parts: &[Expr], known: &dyn Fn(usize) -> Bounds) -> MadeOf {
        let (mut made, mut bytes, mut texts) = (vec![], 0, vec![]);
        for part in parts {
            let part = part.simplified(known);
            if let ExprKind::Text(text) = &part.kind {
                bytes += text.bytes().len();
                made.push(TextPart::Constant(text.clone()));
                continue;
            }
            if let ExprKind::Padded { value, digits } = &part.kind {
                let value = self.numbers_of(steps, value, known)[0];
                // Otherwise, there are at most 16 of them and a sign.
                bytes += if has_only_digits(steps.bounds(value), *digits) { *digits as usize } else { 17 };
                made.push(TextPart::Padded { value, digits: *digits });
                continue;
            }
            if let ExprKind::InBits { value, each } = &part.kind {
                let value = self.numbers_of(steps, value, known)[0];
                bytes += 64 / *each as usize;
                made.push(TextPart::InBits { value, each: *each });
                continue;
            }
            let number = optional_number(&part, known);
            let values = self.numbers_of(steps, number.unwrap_or(&part), known);
            if let Some(number) = number.or((!part.ty.is_text()).then_some(&part)) {
                bytes += longest(number.ty);
                made.push(TextPart::Number { value: values[0], ty: number.ty, optional: *number != part });
                continue;
            }
            let (mut longest, mut columns) = (0, vec![]);
            for text in alternatives(&part) {
                match &text.kind {
                    ExprKind::Text(text) => longest = longest.max(text.bytes().len()),
                    ExprKind::Null => {}
                    _ => columns.push(self.column(text)),
                }
            }
            columns.sort();
            columns.dedup();
            texts.extend((!columns.is_empty()).then_some(columns));
            bytes += longest;
            made.push(TextPart::Text([values[0], values[1]]));
        }
        steps.push(Step::Concat { parts: made });
        MadeOf::Parts { bytes, texts }
    }

    /// Everything that a function needs of a row. Null becomes 0, or an empty text.
    fn values_of(&mut self, steps: &mut Steps, nulls: Nulls, values: &[Expr], known: &dyn Fn(usize) -> Bounds) {
        let (mut cells, mut present) = (vec![], vec![]);
        for value in values {
            let numbers = self.numbers_of(steps, &value.simplified(known), known);
            let nullable = numbers.iter().find(|number| steps.bounds(**number).nullable).copied();
            present.push(nullable.map(|value| steps.boolean(&[], |out| Step::Present { out, value })));
            cells.extend(numbers.into_iter().map(|value| if nullable.is_some() { steps.add(|out| Step::OrZero { out, value }) } else { value }));
        }
        if nulls != Nulls::Result {
            let present: Vec<Value> = present.iter().map(|present| present.unwrap_or_else(|| steps.constant(1, Type::Int64))).collect();
            cells.extend(present);
        }
        steps.push(Step::Output { cells });
        let is_there = match nulls {
            Nulls::Result => present.into_iter().flatten().reduce(|left, right| steps.boolean(&[], |out| Step::And { out, left, right })),
            Nulls::Ignored => {
                let all: Option<Vec<Value>> = present.into_iter().collect();
                all.and_then(|all| all.into_iter().reduce(|left, right| steps.boolean(&[], |out| Step::Or { out, left, right })))
            }
            Nulls::Kept => None,
        };
        if let Some(is_there) = is_there {
            steps.push(Step::Valid(is_there));
        }
    }
}

impl EachValue {
    fn new(from: Type, value: &Expr) -> EachValue {
        let facts = Facts { most_rows: usize::MAX, estimated_rows: Estimate(usize::MAX), columns: vec![Column::any(from, true)] };
        let mut table = Table::new(&facts, None);
        let known = table.bounds.clone();
        let item = Expr::of_row(RowFunction::List { of: value.ty, kind: ListRow::Item }, vec![value.clone()]);
        let items = table.key_rows(&[&item], &known);
        EachValue { from, to: value.ty, scan: table.scan(), items }
    }
}

/// If it's a number as text, or an empty string where that's null, the number. There's no need to make a text of its own for that.
fn optional_number<'a>(part: &'a Expr, known: &dyn Fn(usize) -> Bounds) -> Option<&'a Expr> {
    let ExprKind::Case { condition, then, otherwise } = &part.kind else { return None };
    let (ExprKind::Not(is_null), ExprKind::Concat(parts), ExprKind::Text(empty)) = (&condition.kind, &then.kind, &otherwise.kind) else { return None };
    let [number] = &parts[..] else { return None };
    (empty.bytes().is_empty() && **is_null == number.clone().is_null().simplified(known)).then_some(number)
}

/// The texts of which this is one.
fn alternatives(text: &Expr) -> Vec<&Expr> {
    match &text.kind {
        ExprKind::Case { then, otherwise, .. } => [alternatives(then), alternatives(otherwise)].concat(),
        ExprKind::Parsed { value, .. } => alternatives(value),
        _ => vec![text],
    }
}
