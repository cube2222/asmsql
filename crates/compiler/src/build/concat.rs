//! Text that's put together from several columns.
//!
//! It's calculated like a column, once for each row that is left when something needs it. So functions of it, comparisons and
//! sorting work as for any other text, and none of them has to know how it's made.

use super::{Table, numbers, steps::Steps};
use crate::{Bounds, ColumnType, Concat, Expr, ExprKind, Input, Pipeline, PipelineColumn, Step, TextPart, print::longest};
use std::sync::Arc;

impl Table<'_> {
    /// The position of a column with it.
    pub fn concat(&mut self, expr: &Expr) -> usize {
        if let Some(position) = self.columns.iter().position(|column| column.concat.as_ref().is_some_and(|concat| concat.expr == *expr)) {
            return position;
        }
        // Nothing says which filters have run before.
        let known = self.schema.columns.iter().map(|column| column.bounds()).collect::<Vec<Bounds>>();
        let known = |number: usize| known[number];
        let ExprKind::Concat(parts) = &expr.kind else { unreachable!("{expr:?} isn't put together") };
        let (mut steps, mut made, mut bytes, mut texts) = (Steps::default(), vec![], 0, vec![]);
        for part in parts {
            let mut part = part.simplified(&known);
            if let ExprKind::Text(text) = &part.kind {
                bytes += text.bytes().len();
                made.push(TextPart::Constant(text.clone()));
                continue;
            }
            let optional = optional_number(&part, &known).cloned();
            let is_optional = optional.is_some();
            part = optional.unwrap_or(part);
            let values: Vec<_> = numbers(part.clone()).iter().map(|number| steps.expression(number, &mut |steps, input| self.input(steps, input, input.bounds(&known)))).collect();
            if !part.ty.is_text() {
                bytes += longest(part.ty);
                made.push(TextPart::Number { value: values[0], ty: part.ty, optional: is_optional });
                continue;
            }
            // For constants, it's simpler to count all of them.
            for text in alternatives(&part) {
                match &text.kind {
                    ExprKind::Text(text) => bytes += text.bytes().len(),
                    ExprKind::Null => {}
                    _ => texts.push(self.column(text)),
                }
            }
            made.push(TextPart::Text([values[0], values[1]]));
        }
        steps.push(Step::Concat { parts: made });
        let pipeline = Pipeline { columns: self.columns.clone(), loops: vec![steps.build(Input::Buffer { filtered: false })], ..Pipeline::default() };
        // Even without any columns, a calculation can fail, so that it isn't a constant.
        let number = expr.column_numbers().first().copied().unwrap_or(0);
        let nullable = expr.bounds(&known).nullable;
        let concat = Some(Arc::new(Concat { expr: expr.clone(), pipeline, bytes, texts }));
        self.columns.push(PipelineColumn { number, function: None, of: None, comparison: None, concat, ty: ColumnType::Text, nullable });
        self.columns.len() - 1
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
