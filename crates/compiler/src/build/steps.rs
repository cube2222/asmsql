//! Makes the steps of a loop.

use crate::{Expr, ExprKind, Input, Loop, Step, Value};
use std::collections::HashMap;

#[derive(Default)]
pub struct Steps {
    steps: Vec<Step>,
    next: usize,
    /// What has been calculated already.
    known: HashMap<Expr, Value>,
}

impl Steps {
    /// Adds a step that makes a value.
    pub fn add(&mut self, step: impl FnOnce(Value) -> Step) -> Value {
        let out = Value(self.next);
        self.next += 1;
        self.push(step(out));
        out
    }

    pub fn push(&mut self, step: Step) {
        self.steps.push(step);
    }

    pub fn keep(&mut self, passes: Value) {
        self.push(Step::Keep(passes));
    }

    /// Adds the steps for an expression, unless it's known. `column` adds those for a column of the input.
    pub fn expression(&mut self, expr: &Expr, column: &mut dyn FnMut(&mut Self, usize) -> Value) -> Value {
        if let Some(value) = self.known.get(expr) {
            return *value;
        }
        let value = match &expr.kind {
            ExprKind::Column(number) => column(self, *number),
            ExprKind::Constant(value) => self.add(|out| Step::Constant { out, value: *value, ty: expr.ty.stored() }),
            ExprKind::Compare { op, left, right } => {
                let [left, right] = [left, right].map(|side| self.expression(side, column));
                self.add(|out| Step::Compare { out, op: *op, left, right })
            }
        };
        self.known.insert(expr.clone(), value);
        value
    }

    pub fn build(self, input: Input) -> Loop {
        Loop { input, steps: self.steps }
    }
}
