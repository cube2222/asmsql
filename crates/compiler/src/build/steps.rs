//! Makes the steps of a loop.

use crate::{Arithmetic, Bounds, Check, Comparison, ConstantText, DateFunction, Exact, Expr, ExprKind, Input, Loop, NumberSet, Step, TextFunction, Type, Value, conversion_can_fail, from_float_order, plan::{either_bounds, extreme_bounds}};
use std::{collections::HashMap, sync::Arc};

#[derive(Default)]
pub struct Steps {
    steps: Vec<Step>,
    bounds: Vec<Bounds>,
    /// What has been calculated already.
    known: HashMap<Expr, Known>,
    /// The same about the input of window functions, by the number of the row. The current one doesn't need any.
    of_input: HashMap<Option<Value>, HashMap<Expr, Known>>,
    /// Calculations may only fail in rows where all of these are true, or false if the second part is set.
    when: Vec<(Value, bool)>,
    /// How many of the calculations so far could fail.
    checks: usize,
}

struct Known {
    value: Value,
    /// If it could fail, where it was checked.
    when: Option<Vec<(Value, bool)>>,
}

/// Adds the step for something that the input has: a column, the rest of one with text, or a function of one. See
/// [`Expr::inputs`].
pub type ColumnStep<'a> = dyn FnMut(&mut Steps, &Expr) -> Value + 'a;

impl Steps {
    /// Adds a step that makes a value about which nothing is known, apart from that it isn't null.
    pub fn add(&mut self, step: impl FnOnce(Value) -> Step) -> Value {
        self.add_bounded(Bounds::ANY, step)
    }

    pub fn add_bounded(&mut self, bounds: Bounds, step: impl FnOnce(Value) -> Step) -> Value {
        let out = Value(self.bounds.len());
        self.bounds.push(bounds);
        self.push(step(out));
        out
    }

    pub fn push(&mut self, step: Step) {
        self.steps.push(step);
    }

    pub fn bounds(&self, value: Value) -> Bounds {
        self.bounds[value.0]
    }

    pub fn constant(&mut self, value: i64, ty: Type) -> Value {
        self.add_bounded(Bounds::constant(value), |out| Step::Constant { out, value, ty: ty.stored() })
    }

    fn text(&mut self, text: &ConstantText, rest: bool) -> Value {
        self.add(|out| Step::Text { out, text: text.clone(), rest })
    }

    /// From here on, only the rows for which this is true are active.
    pub fn keep(&mut self, predicate: &Expr, column: &mut ColumnStep) {
        let passes = self.condition(predicate, column);
        self.push(Step::Keep(passes));
    }

    /// Tells what's known about the columns, now that some rows were filtered out.
    pub fn assume(&mut self, bounds: &dyn Fn(usize) -> Bounds) {
        let is_input = |expr: &&Expr| expr.inputs() == [*expr];
        let mut inputs: Vec<(Value, Expr)> = self.known.iter().filter(|(expr, _)| is_input(expr)).map(|(expr, known)| (known.value, expr.clone())).collect();
        inputs.sort_by_key(|(value, _)| *value);
        for (value, input) in inputs {
            let bounds = input.bounds(bounds);
            if self.bounds(value) != bounds {
                let value = self.add_bounded(bounds, |out| Step::Assume { out, value });
                self.known.insert(input, Known { value, when: None });
            }
        }
    }

    /// Forgets what was calculated, because columns have other numbers from here on.
    pub fn change_input(&mut self) {
        self.known.clear();
    }

    /// Everything in there is about the input of window functions, for the row with this number, or for the current one.
    pub fn about_input<T>(&mut self, row: Option<Value>, add: impl FnOnce(&mut Steps) -> T) -> T {
        let known = self.of_input.remove(&row).unwrap_or_default();
        let before = std::mem::replace(&mut self.known, known);
        let result = add(self);
        let known = std::mem::replace(&mut self.known, before);
        self.of_input.insert(row, known);
        result
    }

    /// Nothing in there may fail unless this is true.
    pub fn only_if<T>(&mut self, condition: Value, add: impl FnOnce(&mut Steps) -> T) -> T {
        self.when.push((condition, false));
        let result = add(self);
        self.when.pop();
        result
    }

    /// Adds the steps for an expression, unless it's known.
    pub fn expression(&mut self, expr: &Expr, column: &mut ColumnStep) -> Value {
        if let Some(Known { value, when }) = self.known.get(expr)
            && when.as_ref().is_none_or(|when| *when == self.when)
        {
            self.checks += when.is_some() as usize;
            return *value;
        }
        let checks = self.checks;
        let value = self.calculate(expr, column);
        let when = (self.checks > checks).then(|| self.when.clone());
        self.known.insert(expr.clone(), Known { value, when });
        value
    }

    fn calculate(&mut self, expr: &Expr, column: &mut ColumnStep) -> Value {
        match &expr.kind {
            ExprKind::Rest(text) if let ExprKind::Text(text) = &text.kind => self.text(text, true),
            ExprKind::Column(_) | ExprKind::Rest(_) | ExprKind::OfText { .. } | ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::EachValue { .. } | ExprKind::Place => column(self, expr),
            _ if expr.compares_texts() => column(self, expr),
            ExprKind::Constant(value) => self.constant(*value, expr.ty),
            ExprKind::Text(text) => self.text(text, false),
            ExprKind::Null => self.add_bounded(Bounds::NULL, |out| Step::Null { out }),
            ExprKind::Unknown => unreachable!("it would have to run first"),
            ExprKind::Case { condition, then, otherwise } => {
                let condition = self.condition(condition, column);
                let exprs = [&**then, otherwise];
                let [then, otherwise] = [(then, false), (otherwise, true)].map(|(value, negated)| {
                    self.when.push((condition, negated));
                    let value = self.expression(value, column);
                    self.when.pop();
                    value
                });
                let bounds = either_bounds(exprs, [then, otherwise].map(|value| self.bounds(value)));
                self.add_bounded(bounds, |out| Step::Select { out, condition, then, otherwise })
            }
            ExprKind::Extreme { largest, left, right } => {
                let [left, right] = [left, right].map(|side| self.expression(side, column));
                self.extreme(*largest, left, right, expr.ty)
            }
            ExprKind::Arithmetic { op, left, right } => {
                let [left, right] = [left, right].map(|side| self.expression(side, column));
                let sides = [self.bounds(left), self.bounds(right)];
                let check = self.check(op.range(sides[0], sides[1]), expr.ty);
                let bounds = Bounds { nullable: self.any_nullable(&[left, right]), ..op.results(sides[0], sides[1]).within(expr.ty.limits()) };
                self.add_bounded(bounds, |out| Step::Arithmetic { out, op: *op, left, right, check })
            }
            ExprKind::Cast(value) => {
                let value = self.expression(value, column);
                let (bounds, exact) = (self.bounds(value), Exact::from(self.bounds(value)));
                let Some(check) = self.check(exact, expr.ty) else { return value };
                let bounds = Bounds { nullable: bounds.nullable, ..exact.within(expr.ty.limits()) };
                self.add_bounded(bounds, |out| Step::Limit { out, value, check })
            }
            ExprKind::Abs(value) => {
                let mut value = self.expression(value, column);
                let (nullable, Bounds { max, .. }) = (self.bounds(value).nullable, expr.ty.limits());
                if !Exact::from(self.bounds(value)).abs().fits(expr.ty.limits()) {
                    let (before, check) = (value, Check { min: -max, max, when: self.when() });
                    let bounds = Bounds { nullable, ..Exact::from(self.bounds(value)).within(Bounds::new(-max, max)) };
                    value = self.add_bounded(bounds, |out| Step::Limit { out, value: before, check });
                }
                let bounds = Bounds { nullable, ..Exact::from(self.bounds(value)).abs().within(Bounds::ANY) };
                self.add_bounded(bounds, |out| Step::Abs { out, value })
            }
            ExprKind::OfDate { function, value } => {
                let mut value = self.expression(value, column);
                let bounds = self.bounds(value);
                if !Exact::from(function.bounds(bounds)).fits(expr.ty.limits()) {
                    let possible = dates_with_result(*function, bounds, expr.ty.limits());
                    let (before, check) = (value, Check { min: possible.min, max: possible.max, when: self.when() });
                    value = self.add_bounded(Bounds { nullable: bounds.nullable, ..possible }, |out| Step::Limit { out, value: before, check });
                }
                let bounds = Bounds { nullable: bounds.nullable, ..function.bounds(self.bounds(value)) };
                self.add_bounded(bounds, |out| Step::OfDate { out, function: *function, value })
            }
            ExprKind::FloatArithmetic { op, left, right } => {
                let [left, right] = [left, right].map(|side| self.expression(side, column));
                self.float_arithmetic(*op, left, right, expr.ty)
            }
            ExprKind::OfFloat { function, value } => {
                let value = self.expression(value, column);
                let bounds = Bounds { nullable: self.any_nullable(&[value]), ..expr.ty.limits() };
                self.add_bounded(bounds, |out| Step::OfFloat { out, function: *function, value, ty: expr.ty.stored() })
            }
            ExprKind::Parsed { value, error } => {
                let [value, error] = [value, error].map(|part| self.expression(part, column));
                let bounds = Bounds { nullable: self.any_nullable(&[value]), ..expr.ty.limits() };
                let when = self.when();
                self.add_bounded(bounds, |out| Step::Parsed { out, value, error, when })
            }
            ExprKind::Convert(from) => {
                let value = self.expression(from, column);
                self.convert(value, from.ty, expr.ty)
            }
            ExprKind::FloatOrder(value) => {
                let ty = value.ty.stored();
                let value = self.expression(value, column);
                let bounds = Bounds { nullable: self.any_nullable(&[value]), ..expr.ty.limits() };
                self.add_bounded(bounds, |out| Step::FloatOrder { out, value, ty })
            }
            ExprKind::FromFloatOrder(value) => {
                let value = self.expression(value, column);
                self.float_with_order(value, expr.ty)
            }
            ExprKind::Compare { op, left, right } if let Some((left, right, right_can_be_nan)) = compared_floats(left, right) => {
                let ty = left.ty.stored();
                let [left, right] = [left, &right].map(|side| self.expression(side, column));
                self.boolean(&[left, right], |out| Step::CompareFloats { out, op: *op, left, right, ty, right_can_be_nan })
            }
            ExprKind::Compare { op, left, right } => {
                let [left, right] = [left, right].map(|side| self.expression(side, column));
                self.compare(*op, left, right)
            }
            ExprKind::In { value: expr, list } => {
                let value = self.expression(expr, column);
                self.one_of(value, list, expr.ty)
            }
            ExprKind::And(parts) => self.one_by_one(parts, column, |out, left, right| Step::And { out, left, right }),
            ExprKind::Or(parts) => self.one_by_one(parts, column, |out, left, right| Step::Or { out, left, right }),
            ExprKind::Not(value) => {
                let value = self.expression(value, column);
                self.boolean(&[value], |out| Step::Not { out, value })
            }
            ExprKind::IsNull(value) => {
                let value = self.expression(&value.for_presence(), column);
                let present = self.boolean(&[], |out| Step::Present { out, value });
                self.boolean(&[], |out| Step::Not { out, value: present })
            }
        }
    }

    /// Adds the step for a function or a comparison of text that isn't read like a column, because it's about a group. For
    /// anything else that the input has, this is up to `column`.
    pub fn of_group(&mut self, input: &Expr, column: &mut ColumnStep) -> Value {
        // It can be the result of another function.
        let mut text = |steps: &mut Steps, text: &Expr| {
            [text.clone(), text.clone().rest()].map(|part| steps.expression(&part, &mut |steps, input| steps.of_group(input, column)))
        };
        match &input.kind {
            ExprKind::OfText { function, value } => {
                let text = text(self, value);
                self.of_text(function, text, false)
            }
            ExprKind::Rest(of) if let ExprKind::OfText { function, value } = &of.kind => {
                let text = text(self, value);
                self.of_text(function, text, true)
            }
            ExprKind::Compare { op, left, right } => {
                let [left, right] = [left, right].map(|side| text(self, side));
                self.boolean(&[left, right].concat(), |out| Step::CompareTexts { out, op: *op, left, right })
            }
            _ => column(self, input),
        }
    }

    fn of_text(&mut self, function: &TextFunction, text: [Value; 2], rest: bool) -> Value {
        let bounds = Bounds { nullable: self.any_nullable(&text), ..function.bounds() };
        self.add_bounded(bounds, |out| Step::OfText { out, function: function.clone(), text, rest })
    }

    /// Of two floats of this type.
    pub fn float_arithmetic(&mut self, op: Arithmetic, left: Value, right: Value, ty: Type) -> Value {
        let bounds = Bounds { nullable: self.any_nullable(&[left, right]), ..ty.limits() };
        self.add_bounded(bounds, |out| Step::FloatArithmetic { out, op, left, right, ty: ty.stored() })
    }

    pub fn convert(&mut self, value: Value, from: Type, to: Type) -> Value {
        let when = if conversion_can_fail(from, to) { self.when() } else { None };
        let bounds = Bounds { nullable: self.any_nullable(&[value]), ..to.limits() };
        self.add_bounded(bounds, |out| Step::Convert { out, value, from, to, when })
    }

    pub fn float_with_order(&mut self, value: Value, ty: Type) -> Value {
        let bounds = Bounds { nullable: self.any_nullable(&[value]), ..ty.limits() };
        self.add_bounded(bounds, |out| Step::FromFloatOrder { out, value, ty: ty.stored() })
    }

    /// The value of `AND` or `OR`, given the step for two sides.
    fn one_by_one(&mut self, parts: &[Expr], column: &mut ColumnStep, step: fn(Value, Value, Value) -> Step) -> Value {
        let (first, others) = parts.split_first().expect("there are at least two");
        let first = self.expression(first, column);
        others.iter().fold(first, |left, part| {
            let right = self.expression(part, column);
            self.boolean(&[left, right], |out| step(out, left, right))
        })
    }

    /// Whether a condition is true, so false where it's null. As in DuckDB, a row that `AND` or `OR` have
    /// decided already can't fail in what comes after that. Anywhere else, all parts are calculated.
    fn condition(&mut self, expr: &Expr, column: &mut ColumnStep) -> Value {
        match &expr.kind {
            ExprKind::And(parts) | ExprKind::Or(parts) => {
                let is_or = matches!(expr.kind, ExprKind::Or(_));
                let (first, others) = parts.split_first().expect("there are at least two");
                let first = self.condition(first, column);
                others.iter().fold(first, |left, part| {
                    self.when.push((left, is_or));
                    let right = self.condition(part, column);
                    self.when.pop();
                    self.boolean(&[], |out| if is_or { Step::Or { out, left, right } } else { Step::And { out, left, right } })
                })
            }
            _ => {
                let value = self.expression(expr, column);
                if self.bounds(value).nullable { self.boolean(&[], |out| Step::OrZero { out, value }) } else { value }
            }
        }
    }

    /// The larger one of two values, or the smaller one. If one of them is null, it's the other one.
    fn extreme(&mut self, largest: bool, left: Value, right: Value, ty: Type) -> Value {
        let op = if largest { Comparison::Ge } else { Comparison::Le };
        let mut condition = if ty.is_float() {
            self.boolean(&[left, right], |out| Step::CompareFloats { out, op, left, right, ty: ty.stored(), right_can_be_nan: true })
        } else {
            self.compare(op, left, right)
        };
        let bounds = [left, right].map(|side| self.bounds(side));
        if bounds[1].nullable {
            let present = self.boolean(&[], |out| Step::Present { out, value: right });
            let is_missing = self.boolean(&[], |out| Step::Not { out, value: present });
            condition = self.boolean(&[condition], |out| Step::Or { out, left: condition, right: is_missing });
        }
        if self.bounds(condition).nullable {
            condition = self.boolean(&[], |out| Step::OrZero { out, value: condition });
        }
        self.add_bounded(extreme_bounds(largest, ty, bounds), |out| Step::Select { out, condition, then: left, otherwise: right })
    }

    /// Whether the value is in the list, which is sorted. Numbers in a row only take two comparisons.
    fn one_of(&mut self, value: Value, list: &Arc<[i64]>, ty: Type) -> Value {
        let bounds = self.bounds(value);
        let possible: Vec<i64> = list.iter().copied().filter(|constant| bounds.contains(*constant as i128)).collect();
        let runs: Vec<&[i64]> = possible.chunk_by(|a, b| a.checked_add(1) == Some(*b)).collect();
        let of = || NumberSet::new(if possible.len() == list.len() { list.clone() } else { possible.clone().into() });
        if let Some(of) = (runs.len() > 1).then(of).filter(|of| of.is_faster(&runs, bounds)) {
            return self.boolean(&[value], |out| Step::OneOf { out, value, of: Arc::new(of) });
        }
        let mut any = None;
        for run in runs {
            let mut compare = |op, constant| {
                let constant = self.constant(constant, ty);
                self.compare(op, value, constant)
            };
            let is_in_run = match run {
                [only] => compare(Comparison::Eq, *only),
                [first, .., last] => {
                    let (left, right) = (compare(Comparison::Ge, *first), compare(Comparison::Le, *last));
                    self.boolean(&[value], |out| Step::And { out, left, right })
                }
                [] => unreachable!("runs aren't empty"),
            };
            any = Some(any.map_or(is_in_run, |left| self.boolean(&[value], |out| Step::Or { out, left, right: is_in_run })));
        }
        // Without any, it's still null if the value is.
        any.unwrap_or_else(|| self.compare(Comparison::Ne, value, value))
    }

    pub fn compare(&mut self, op: Comparison, left: Value, right: Value) -> Value {
        self.boolean(&[left, right], |out| Step::Compare { out, op, left, right })
    }

    /// Adds a step for a condition that is null if it depends on one of these being null.
    pub fn boolean(&mut self, of: &[Value], step: impl FnOnce(Value) -> Step) -> Value {
        self.add_bounded(Bounds { nullable: self.any_nullable(of), ..Type::Boolean.limits() }, step)
    }

    fn any_nullable(&self, values: &[Value]) -> bool {
        values.iter().any(|value| self.bounds(*value).nullable)
    }

    /// What has to be checked for a result to be of this type.
    fn check(&mut self, exact: Exact, ty: Type) -> Option<Check> {
        let Bounds { min, max, .. } = ty.limits();
        if exact.fits(ty.limits()) {
            return None;
        }
        Some(Check { min, max, when: self.when() })
    }

    /// Whether it matters that a calculation fails. `None` if it always does.
    fn when(&mut self) -> Option<Value> {
        self.checks += 1;
        let mut when = None;
        for (value, negated) in self.when.clone() {
            let value = if negated { self.boolean(&[], |out| Step::Not { out, value }) } else { value };
            when = Some(when.map_or(value, |left| self.boolean(&[], |out| Step::And { out, left, right: value })));
        }
        when
    }

    pub fn build(self, input: Input) -> Loop {
        Loop { input, steps: self.steps, bounds: self.bounds }
    }
}

/// The dates within some bounds for which the function has a result that exists. If there are none, it's a date outside of
/// them, so that all fail. A later date never has an earlier result.
fn dates_with_result(function: DateFunction, Bounds { min, max, .. }: Bounds, limits: Bounds) -> Bounds {
    let first = |is_after: &dyn Fn(i64) -> bool| {
        let (mut low, mut high) = (min, max + 1);
        while low < high {
            let middle = low + (high - low) / 2;
            if is_after(function.apply(middle)) { high = middle } else { low = middle + 1 }
        }
        low
    };
    let (start, end) = (first(&|result| result >= limits.min), first(&|result| result > limits.max));
    match start < end {
        true => Bounds::new(start, end - 1),
        // All results are too large, or too small.
        false if end == min => Bounds::constant(min - 1),
        false => Bounds::constant(max + 1),
    }
}

/// The two floats whose order is compared, and whether the second one can be NaN. Comparing them directly is faster than
/// calculating their order first. `None` also if a constant is just beyond the order of any float.
fn compared_floats<'a>(left: &'a Expr, right: &Expr) -> Option<(&'a Expr, Expr, bool)> {
    let ExprKind::FloatOrder(left) = &left.kind else { return None };
    let infinity = left.ty.stored().infinity();
    match &right.kind {
        ExprKind::FloatOrder(right) => Some((left, (**right).clone(), true)),
        ExprKind::Constant(order) if (-infinity..=infinity + 1).contains(order) => {
            let bits = from_float_order(*order, left.ty.stored());
            Some((left, Expr::constant(bits, left.ty), *order > infinity))
        }
        _ => None,
    }
}
