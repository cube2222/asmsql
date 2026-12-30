//! Makes the steps of a loop.

use crate::{Arithmetic, Bounds, Bytes, Check, ColumnType, Comparison, ConstantText, DateFunction, Exact, Expr, ExprKind, Input, Loop, NumberSet, NumberTable, OffsetTable, Step, TextFunction, Type, Value, ZoneFunction, ZoneKind, calendar::FAR, conversion_can_fail, from_float_order, plan::{either_bounds, extreme_bounds, infinities}, GroupHashing};
use std::{collections::HashMap, hash::{DefaultHasher, Hash, Hasher}, sync::Arc};

#[derive(Default)]
pub struct Steps {
    steps: Vec<Step>,
    bounds: Vec<Bounds>,
    /// What has been calculated already.
    known: HashMap<ExprKey, Known>,
    /// The same about the input of window functions, by the number of the row. The current one doesn't need any.
    of_input: HashMap<Option<Value>, HashMap<ExprKey, Known>>,
    guards: Guards,
    /// How many of the calculations so far could fail.
    checks: usize,
    /// Set for the rest of a `CASE` that can't become a [table](Step::Lookup), so that nobody tries that again for each of its parts.
    has_no_table: bool,
    /// Set if what comes next is a part of a calculation that has [looked for infinite values](Self::without_infinity) already.
    is_part: bool,
}

#[derive(Clone)]
struct Known {
    value: Value,
    /// If it could fail, where it was checked.
    guard: Option<Guard>,
    /// If it comes from the [input](Expr::inputs).
    input: Option<Expr>,
}

/// What an expression is known by: two hashes of it. The arguments of `coalesce` are one within the other, and each level is known. So with the expressions
/// themselves, 4,000 arguments would take several GB.
type ExprKey = [u64; 2];

fn key(expr: &Expr) -> ExprKey {
    [0, 1].map(|start| {
        let mut hasher = DefaultHasher::new();
        (start, expr).hash(&mut hasher);
        hasher.finish()
    })
}

/// Where calculations may fail: only in rows where all conditions around them are true, or false if they're negated. It's the number of the innermost one in
/// [`Guards`], and the others come before it. `None` is everywhere.
type Guard = Option<usize>;

#[derive(Default)]
struct Guards {
    all: Vec<GuardStep>,
    /// The number of each one, so that the same conditions are always the same guard.
    numbers: HashMap<(Guard, Value, bool), usize>,
    /// The one that calculations are in at the moment.
    current: Guard,
}

struct GuardStep {
    around: Guard,
    condition: Value,
    is_negated: bool,
    /// Whether it's true, together with all around it. Only if something needed that already.
    holds: Option<Value>,
}

impl Guards {
    fn enter(&mut self, condition: Value, is_negated: bool) {
        let around = self.current;
        self.current = Some(*self.numbers.entry((around, condition, is_negated)).or_insert_with(|| {
            self.all.push(GuardStep { around, condition, is_negated, holds: None });
            self.all.len() - 1
        }));
    }

    fn leave(&mut self) {
        self.current = self.all[self.current.expect("there's a condition")].around;
    }

    /// Whether we're within this one. Everything is within `None`.
    fn is_within(&self, guard: Guard) -> bool {
        std::iter::successors(Some(self.current), |inner| inner.map(|inner| self.all[inner].around)).any(|around| around == guard)
    }
}

/// Something that was calculated, and is kept outside of [`Steps`].
pub struct Remembered<T> {
    value: T,
    /// If it could fail, where it was checked. Anywhere else, it can be wrong.
    guard: Option<Guard>,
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
        let mut inputs: Vec<(Value, Expr)> = self.known.values().filter_map(|known| Some((known.value, known.input.clone()?))).collect();
        inputs.sort_by_key(|(value, _)| *value);
        for (value, input) in inputs {
            let bounds = input.bounds(bounds);
            if self.bounds(value) != bounds {
                let value = self.add_bounded(bounds, |out| Step::Assume { out, value });
                self.known.insert(key(&input), Known { value, guard: None, input: Some(input) });
            }
        }
    }

    /// Forgets what was calculated, because columns have other numbers from here on.
    pub fn change_input(&mut self) {
        self.known.clear();
    }

    /// What's in there only happens in some rows, so nothing that's calculated for it can be used after that.
    pub fn only_sometimes(&mut self, add: impl FnOnce(&mut Steps)) {
        let known = self.known.clone();
        add(self);
        self.known = known;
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
        self.guards.enter(condition, false);
        let result = add(self);
        self.guards.leave();
        result
    }

    /// Adds the steps for an expression, unless it's known.
    pub fn expression(&mut self, expr: &Expr, column: &mut ColumnStep) -> Value {
        let is_part = std::mem::take(&mut self.is_part);
        let key = key(expr);
        if let Some((value, can_fail)) = self.find_known(key).map(|known| (known.value, known.guard.is_some())) {
            self.checks += can_fail as usize;
            return value;
        }
        let checks = self.checks;
        let value = self.calculate(expr, is_part, column);
        let guard = (self.checks > checks).then_some(self.guards.current);
        self.known.insert(key, Known { value, guard, input: expr.is_input().then(|| expr.clone()) });
        value
    }

    fn find_known(&self, key: ExprKey) -> Option<&Known> {
        // Something that couldn't fail is known everywhere.
        self.known.get(&key).filter(|known| known.guard.is_none_or(|guard| guard == self.guards.current))
    }

    /// For something that was calculated somewhere else.
    pub fn set_known(&mut self, expr: &Expr, value: Value) {
        self.known.insert(key(expr), Known { value, guard: None, input: None });
    }

    /// For something that's kept outside of this: what's there, or the result of `calculate` if there's nothing yet, or if it was only checked in some of the rows that
    /// matter here. If it was checked in more of them, that's fine.
    pub fn once<T: Copy>(&mut self, known: &mut Option<Remembered<T>>, calculate: impl FnOnce(&mut Steps) -> T) -> T {
        if let Some(Remembered { value, guard }) = known
            && guard.is_none_or(|guard| self.guards.is_within(guard))
        {
            self.checks += guard.is_some() as usize;
            return *value;
        }
        let checks = self.checks;
        let value = calculate(self);
        *known = Some(Remembered { value, guard: (self.checks > checks).then_some(self.guards.current) });
        value
    }

    fn calculate(&mut self, expr: &Expr, is_part: bool, column: &mut ColumnStep) -> Value {
        if !is_part && let Some(value) = self.without_infinity(expr, column) {
            return value;
        }
        let has_no_table = std::mem::take(&mut self.has_no_table);
        // Whatever else it's made of is a part of the same calculation.
        let goes_on = expr.ty.infinity().is_none();
        match &expr.kind {
            ExprKind::Rest(text) if let ExprKind::Text(text) = &text.kind => self.text(text, true),
            ExprKind::Column(_) | ExprKind::Rest(_) | ExprKind::OfText { .. } | ExprKind::Concat(_) | ExprKind::OfRow { .. } | ExprKind::EachValue { .. } | ExprKind::Reduced { .. } | ExprKind::Place => column(self, expr),
            _ if expr.compares_texts() => column(self, expr),
            ExprKind::Constant(value) => self.constant(*value, expr.ty),
            ExprKind::Text(text) => self.text(text, false),
            ExprKind::Null => self.add_bounded(Bounds::NULL, |out| Step::Null { out }),
            ExprKind::Unknown => unreachable!("it would have to run first"),
            ExprKind::LargeConstant(_) => unreachable!("the planner has replaced it"),
            ExprKind::Composite(_) => unreachable!("the front end has taken it apart"),
            ExprKind::InForm { .. } => unreachable!("it's a part of a text"),
            ExprKind::Case { condition, then, otherwise } => {
                if !has_no_table && let Some((number, cases)) = Cases::of(expr) {
                    let number = self.expression(number, column);
                    if let Some(table) = cases.table(self.bounds(number)) {
                        let bounds = Bounds { nullable: self.bounds(number).nullable && !table.has_others(), ..table.bounds() };
                        return self.add_bounded(bounds, |out| Step::Lookup { out, value: number, of: Arc::new(table) });
                    }
                }
                let condition = self.condition(condition, column);
                let exprs = [&**then, otherwise];
                let [then, otherwise] = [(then, false), (otherwise, true)].map(|(value, negated)| {
                    self.guards.enter(condition, negated);
                    self.has_no_table = negated;
                    let value = if goes_on && is_part { self.part(value, column) } else { self.expression(value, column) };
                    self.has_no_table = false;
                    self.guards.leave();
                    value
                });
                let bounds = either_bounds(exprs, [then, otherwise].map(|value| self.bounds(value)));
                self.add_bounded(bounds, |out| Step::Select { out, condition, then, otherwise })
            }
            ExprKind::Hash(values) => {
                let of: Vec<(Value, ColumnType)> = values.iter().map(|value| (self.expression(value, column), value.ty.stored())).collect();
                // Two of the usual ones, which start with different numbers.
                let [high, low] = [1, 2].map(|start| {
                    let first = (self.constant(start, Type::Int32), ColumnType::Int32);
                    let of = [first].into_iter().chain(of.iter().copied()).collect();
                    self.add_bounded(Bounds::new(0, u32::MAX as i64), |out| Step::Hash { out, of, hashing: GroupHashing { seed: 0, mask: u32::MAX } })
                });
                // The result is stored as a number that's 2^63 smaller.
                let (first, shift) = (self.constant(1 << 31, Type::Int64), self.constant(1 << 32, Type::Int64));
                let high = self.add_bounded(Bounds::new(i32::MIN as i64, i32::MAX as i64), |out| Step::Arithmetic { out, op: Arithmetic::Subtract, left: high, right: first, check: None });
                let high = self.add_bounded(Bounds::new(i64::MIN, (i32::MAX as i64) << 32), |out| Step::Arithmetic { out, op: Arithmetic::Multiply, left: high, right: shift, check: None });
                self.add_bounded(Bounds::ANY, |out| Step::Arithmetic { out, op: Arithmetic::Add, left: high, right: low, check: None })
            }
            ExprKind::Extreme { largest, left, right } => {
                let [left, right] = [left, right].map(|side| if goes_on && is_part { self.part(side, column) } else { self.expression(side, column) });
                self.extreme(*largest, left, right, expr.ty)
            }
            ExprKind::Arithmetic { op, left, right } => {
                let [left, right] = [left, right].map(|side| self.part(side, column));
                let sides = [self.bounds(left), self.bounds(right)];
                let check = self.check(op.range(sides[0], sides[1]), expr.ty);
                if *op == Arithmetic::Add && check.is_none() && sides[1] == Bounds::constant(0) {
                    return left;
                }
                let bounds = Bounds { nullable: self.any_nullable(&[left, right]), ..op.results(sides[0], sides[1]).within(expr.ty.limits()) };
                self.add_bounded(bounds, |out| Step::Arithmetic { out, op: *op, left, right, check })
            }
            ExprKind::Cast(value) if value.is_same_moment(expr.ty) => self.expression(value, column),
            ExprKind::Cast(value) => {
                // As a number, it's just what's stored.
                let is_raw = goes_on && value.ty.infinity().is_some();
                let value = if is_raw { self.expression(value, column) } else { self.part(value, column) };
                let (bounds, exact) = (self.bounds(value), Exact::from(self.bounds(value)));
                let Some(check) = self.check(exact, expr.ty) else { return value };
                let bounds = Bounds { nullable: bounds.nullable, ..exact.within(expr.ty.limits()) };
                self.add_bounded(bounds, |out| Step::Limit { out, value, check })
            }
            ExprKind::CountBits(value) => {
                let value = self.expression(value, column);
                let bounds = Bounds { nullable: self.bounds(value).nullable, ..Bounds::new(0, 64) };
                self.add_bounded(bounds, |out| Step::CountBits { out, value })
            }
            ExprKind::Random { of, key } => {
                let value = self.expression(of, column);
                let bounds = Bounds { nullable: self.bounds(value).nullable, ..Bounds::ANY };
                self.add_bounded(bounds, |out| Step::Random { out, value, key: *key })
            }
            ExprKind::Abs(value) => {
                let mut value = if is_part { self.part(value, column) } else { self.expression(value, column) };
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
                let mut value = self.part(value, column);
                let bounds = self.bounds(value);
                if !Exact::from(function.bounds(bounds)).fits(expr.ty.limits()) {
                    let possible = dates_with_result(*function, bounds, expr.ty.limits());
                    let (before, check) = (value, Check { min: possible.min, max: possible.max, when: self.when() });
                    value = self.add_bounded(Bounds { nullable: bounds.nullable, ..possible }, |out| Step::Limit { out, value: before, check });
                }
                let bounds = Bounds { nullable: bounds.nullable, ..function.bounds(self.bounds(value)) };
                self.add_bounded(bounds, |out| Step::OfDate { out, function: *function, value })
            }
            ExprKind::InZone { function, value } => {
                let value = self.part(value, column);
                self.in_zone(*function, value, expr.ty)
            }
            ExprKind::FloatArithmetic { op, left, right } => {
                let [left, right] = [left, right].map(|side| if is_part { self.part(side, column) } else { self.expression(side, column) });
                self.float_arithmetic(*op, left, right, expr.ty)
            }
            ExprKind::OfFloat { function, value } => {
                let value = if is_part { self.part(value, column) } else { self.expression(value, column) };
                let bounds = Bounds { nullable: self.any_nullable(&[value]), ..expr.ty.limits() };
                self.add_bounded(bounds, |out| Step::OfFloat { out, function: *function, value, ty: expr.ty.stored() })
            }
            ExprKind::Parsed { value, error } => {
                let [value, error] = [value, error].map(|part| self.expression(part, column));
                // Dates and timestamps are never checked again, so they can be infinite.
                let all = if expr.ty.infinity().is_some() { self.bounds(value) } else { expr.ty.limits() };
                let bounds = Bounds { nullable: self.any_nullable(&[value]), ..all };
                let when = self.when();
                self.add_bounded(bounds, |out| Step::Parsed { out, value, error, when })
            }
            ExprKind::Convert(from) => {
                let value = if is_part { self.part(from, column) } else { self.expression(from, column) };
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

    /// The same for a part of a calculation that has looked for infinite values already.
    fn part(&mut self, expr: &Expr, column: &mut ColumnStep) -> Value {
        self.is_part = true;
        self.expression(expr, column)
    }

    /// A calculation with dates and timestamps of which some can be infinite. It's only done with the others. If the result is a date or a timestamp, it's as infinite as they are, and
    /// anything else is null then. `None` if the bounds say that there are none.
    fn without_infinity(&mut self, expr: &Expr, column: &mut ColumnStep) -> Option<Value> {
        let mut infinite = vec![];
        for moment in expr.moments() {
            let value = self.expression(moment, column);
            let possible = infinities(moment.ty, self.bounds(value));
            if possible != [false; 2] {
                infinite.push((moment, value, possible));
            }
        }
        if infinite.is_empty() {
            return None;
        }
        let null = self.add_bounded(Bounds::NULL, |out| Step::Null { out });
        let (mut result, mut any) = (None, None);
        // A date that's moved comes first. If something else is infinite, such as in `a + (b - c)`, the result is null.
        let first_moment = expr.moments()[0];
        for (moment, value, [before, after]) in infinite.iter().rev() {
            let infinity = moment.ty.infinity().expect("it can be infinite");
            let is = |steps: &mut Steps, op, number: i64| {
                let number = steps.constant(number, moment.ty);
                let is_there = steps.compare(op, *value, number);
                if steps.bounds(is_there).nullable { steps.boolean(&[], |out| Step::OrZero { out, value: is_there }) } else { is_there }
            };
            let [first, last] = [(*before, Comparison::Le, -infinity), (*after, Comparison::Ge, infinity)].map(|(is_possible, op, number)| is_possible.then(|| is(self, op, number)));
            let is_infinite = first.into_iter().chain(last).reduce(|left, right| self.boolean(&[], |out| Step::Or { out, left, right })).expect("one of them is possible");
            if let Some(to) = expr.ty.infinity().filter(|_| *moment == first_moment) {
                let [least, most] = [-to, to].map(|number| self.constant(number, expr.ty));
                let own = match (first, last) {
                    (Some(first), Some(_)) => self.add_bounded(expr.ty.values(), |out| Step::Select { out, condition: first, then: least, otherwise: most }),
                    (Some(_), None) => least,
                    _ => most,
                };
                result = Some(match any {
                    None => own,
                    Some(_) => self.add_bounded(Bounds { nullable: true, ..self.bounds(own) }, |out| Step::Select { out, condition: is_infinite, then: own, otherwise: null }),
                });
            }
            any = Some(any.map_or(is_infinite, |any| self.boolean(&[], |out| Step::Or { out, left: any, right: is_infinite })));
        }
        let any = any.expect("there's at least one");
        // In place of the infinite ones, there's a usual date. Nothing that's calculated from it is right anywhere else, and nothing in there can fail for it.
        let known = self.known.clone();
        self.guards.enter(any, true);
        for (moment, value, _) in &infinite {
            let zero = self.constant(0, moment.ty);
            let limits = moment.ty.limits();
            let bounds = self.bounds(*value);
            let bounds = Bounds { min: bounds.min.clamp(limits.min, limits.max).min(0), max: bounds.max.clamp(limits.min, limits.max).max(0), nullable: bounds.nullable };
            let finite = self.add_bounded(bounds, |out| Step::Select { out, condition: any, then: zero, otherwise: *value });
            self.known.insert(key(moment), Known { value: finite, guard: None, input: None });
        }
        let value = self.calculate(expr, true, column);
        self.guards.leave();
        self.known = known;
        // If something else that goes into it is null, so is the result.
        let is_picked = if result.is_some() && self.bounds(value).nullable {
            let present = self.boolean(&[], |out| Step::Present { out, value });
            self.boolean(&[], |out| Step::And { out, left: any, right: present })
        } else {
            any
        };
        let other = self.bounds(value);
        let bounds = match result.map(|result| self.bounds(result)) {
            Some(own) => Bounds { min: own.min.min(other.min), max: own.max.max(other.max), nullable: own.nullable || other.nullable },
            None => Bounds { nullable: true, ..other },
        };
        Some(self.add_bounded(bounds, |out| Step::Select { out, condition: is_picked, then: result.unwrap_or(null), otherwise: value }))
    }

    /// A time in another zone, or how far it is from there.
    fn in_zone(&mut self, function: ZoneFunction, time: Value, ty: Type) -> Value {
        let times = self.bounds(time);
        let bounds = |exact: Exact| Bounds { nullable: times.nullable, ..exact.within(ty.limits()) };
        let result = bounds(function.bounds(times));
        let offset = self.offset(function, time);
        let offsets = Bounds { nullable: false, ..self.bounds(offset) };
        let mut calculate = |op: Arithmetic, left: Value, right: Value, sides: [Bounds; 2], result: Option<Bounds>, ty: Type| {
            let check = self.check(op.range(sides[0], sides[1]), ty);
            let bounds = result.unwrap_or(Bounds { nullable: times.nullable, ..op.results(sides[0], sides[1]).within(ty.limits()) });
            self.add_bounded(bounds, |out| Step::Arithmetic { out, op, left, right, check })
        };
        match function.kind {
            ZoneKind::ToLocal => calculate(Arithmetic::Add, time, offset, [times, offsets], Some(result), ty),
            ZoneKind::ToUtc => calculate(Arithmetic::Subtract, time, offset, [times, offsets], Some(result), ty),
            ZoneKind::Offset => {
                // The offset itself doesn't say where there's no time.
                let present = if times.nullable { Some(self.boolean(&[], |out| Step::Present { out, value: time })) } else { None };
                present.map_or(offset, |present| {
                    let null = self.add_bounded(Bounds::NULL, |out| Step::Null { out });
                    self.add_bounded(result, |out| Step::Select { out, condition: present, then: offset, otherwise: null })
                })
            }
            ZoneKind::StartOf(unit) => {
                let unit = self.constant(unit, Type::Int64);
                let rest_of = |steps: &mut Steps, value: Value| {
                    let rest = Bounds { nullable: times.nullable, ..Arithmetic::Modulo.results(steps.bounds(value), steps.bounds(unit)).within(Bounds::ANY) };
                    steps.add_bounded(rest, |out| Step::Arithmetic { out, op: Arithmetic::Modulo, left: value, right: unit, check: None })
                };
                // The local time doesn't have to fit.
                let time_or_rest = if Arithmetic::Add.range(times, offsets).fits(Bounds::ANY) { time } else { rest_of(self, time) };
                let local = Bounds { nullable: times.nullable, ..Arithmetic::Add.results(self.bounds(time_or_rest), offsets).within(Bounds::ANY) };
                let local = self.add_bounded(local, |out| Step::Arithmetic { out, op: Arithmetic::Add, left: time_or_rest, right: offset, check: None });
                let rest = rest_of(self, local);
                let check = self.check(function.bounds(times), ty);
                self.add_bounded(result, |out| Step::Arithmetic { out, op: Arithmetic::Subtract, left: time, right: rest, check })
            }
        }
    }

    /// The offset of a zone at a time. Can be anything where that's null.
    fn offset(&mut self, function: ZoneFunction, time: Value) -> Value {
        /// With more changes than this, looking them up is faster than comparing the time with each of them.
        const MOST_COMPARED: usize = 4;
        let (first, changes, repeats) = function.changes(self.bounds(time));
        let offsets: Vec<i64> = [first].into_iter().chain(changes.iter().map(|(_, offset)| *offset)).collect();
        if changes.len() > MOST_COMPARED || repeats.is_some() {
            let bounds = Bounds { nullable: self.bounds(time).nullable, min: *offsets.iter().min().expect("there's the first one"), max: *offsets.iter().max().expect("there's the first one") };
            let of = Arc::new(OffsetTable::new(first, &changes, repeats));
            return self.add_bounded(bounds, |out| Step::ZoneOffset { out, value: time, of });
        }
        // Before the first change, it's the first one, otherwise before the second change the second one, and so on.
        let last = self.constant(offsets[changes.len()], Type::Int64);
        changes.iter().zip(&offsets).rev().fold(last, |after, ((change, _), offset)| {
            let (change, offset) = (self.constant(*change, Type::Int64), self.constant(*offset, Type::Int64));
            let mut condition = self.compare(Comparison::Lt, time, change);
            if self.bounds(condition).nullable {
                condition = self.boolean(&[], |out| Step::OrZero { out, value: condition });
            }
            let bounds = [self.bounds(offset), self.bounds(after)];
            let bounds = Bounds::new(bounds[0].min.min(bounds[1].min), bounds[0].max.max(bounds[1].max));
            self.add_bounded(bounds, |out| Step::Select { out, condition, then: offset, otherwise: after })
        })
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
        self.is_exactly(true, expr, column)
    }

    /// Whether a condition is true, or whether it's false. It's neither where it's null.
    fn is_exactly(&mut self, wanted: bool, expr: &Expr, column: &mut ColumnStep) -> Value {
        match &expr.kind {
            ExprKind::And(parts) | ExprKind::Or(parts) if self.find_known(key(expr)).is_none() => {
                // `AND` is false if any part is, and `OR` if all are.
                let any = matches!(expr.kind, ExprKind::Or(_)) == wanted;
                let (first, others) = parts.split_first().expect("there are at least two");
                let first = self.is_exactly(wanted, first, column);
                others.iter().fold(first, |left, part| {
                    self.guards.enter(left, any);
                    let right = self.is_exactly(wanted, part, column);
                    self.guards.leave();
                    self.boolean(&[], |out| if any { Step::Or { out, left, right } } else { Step::And { out, left, right } })
                })
            }
            // One of these can be in there, if it's only needed sometimes. It's false if the value that it picks is.
            ExprKind::Case { condition, then, otherwise } if self.find_known(key(expr)).is_none() => {
                let condition = self.condition(condition, column);
                let [then, otherwise] = [(then, false), (otherwise, true)].map(|(value, negated)| {
                    self.guards.enter(condition, negated);
                    let value = self.is_exactly(wanted, value, column);
                    self.guards.leave();
                    value
                });
                self.boolean(&[], |out| Step::Select { out, condition, then, otherwise })
            }
            // If nothing can fail, it takes fewer steps to negate the result.
            ExprKind::Not(inner) if (!wanted || inner.is_fallible()) && self.find_known(key(expr)).is_none() => self.is_exactly(!wanted, inner, column),
            _ => {
                let mut value = self.expression(expr, column);
                if !wanted {
                    value = self.boolean(&[value], |out| Step::Not { out, value });
                }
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
        // From the outermost one on, starting with the last one that's known.
        let mut unknown = vec![];
        let mut next = self.guards.current;
        while let Some(guard) = next.filter(|guard| self.guards.all[*guard].holds.is_none()) {
            unknown.push(guard);
            next = self.guards.all[guard].around;
        }
        let mut holds = next.and_then(|guard| self.guards.all[guard].holds);
        for guard in unknown.into_iter().rev() {
            let GuardStep { condition: value, is_negated, .. } = self.guards.all[guard];
            let value = if is_negated { self.boolean(&[], |out| Step::Not { out, value }) } else { value };
            holds = Some(holds.map_or(value, |left| self.boolean(&[], |out| Step::And { out, left, right: value })));
            self.guards.all[guard].holds = holds;
        }
        holds
    }

    pub fn build(self, input: Input) -> Loop {
        Loop { input, steps: self.steps, bounds: self.bounds }
    }
}

/// A `CASE` that compares a number with constants, and whose results are constants as well.
#[derive(Default)]
struct Cases {
    /// The numbers, each with its result.
    known: Vec<(i64, i64)>,
    /// The result for all others, or `None` for null.
    others: Option<i64>,
    texts: Vec<ConstantText>,
}

/// With fewer cases than this, comparing the number with each of them takes about as long as a lookup. For texts, that would happen for both halves. Measured on Graviton5,
/// with 6 million rows.
const FEWEST_CASES: usize = 4;
const FEWEST_TEXTS: usize = 3;

impl Cases {
    /// Also returns the number.
    fn of(expr: &Expr) -> Option<(&Expr, Cases)> {
        let (mut cases, mut number, mut rest) = (Cases::default(), None, expr);
        while let ExprKind::Case { condition, then, otherwise } = &rest.kind {
            let ExprKind::Compare { op: Comparison::Eq, left, right } = &condition.kind else { return None };
            let ExprKind::Constant(constant) = right.kind else { return None };
            if left.ty.is_text() || number.is_some_and(|number| number != &**left) {
                return None;
            }
            number = Some(&**left);
            let result = cases.constant(then)?;
            cases.known.push((constant, result));
            rest = otherwise;
        }
        if rest.kind != ExprKind::Null {
            cases.others = Some(cases.constant(rest)?);
        }
        (cases.known.len() >= if cases.texts.is_empty() { FEWEST_CASES } else { FEWEST_TEXTS }).then_some((number?, cases))
    }

    /// The number that stands for a constant, or one of the two numbers of a text.
    fn constant(&mut self, value: &Expr) -> Option<i64> {
        let (text, is_rest) = match &value.kind {
            ExprKind::Constant(number) => return Some(*number),
            ExprKind::Text(text) => (text, false),
            ExprKind::Rest(text) if let ExprKind::Text(text) = &text.kind => (text, true),
            _ => return None,
        };
        self.texts.push(text.clone());
        let Bytes { first, rest } = text.text();
        Some(if is_rest { rest } else { first } as i64)
    }

    /// `None` if they are too far apart, or if one of the numbers has null as its result.
    fn table(self, bounds: Bounds) -> Option<NumberTable> {
        let has_all = || {
            let count = bounds.max as i128 - bounds.min as i128 + 1;
            count <= self.known.len() as i128 && (bounds.min..=bounds.max).all(|number| self.known.iter().any(|(known, _)| *known == number))
        };
        if self.others.is_none() && !has_all() {
            return None;
        }
        NumberTable::new(&self.known, self.others, self.texts)
    }
}

/// The dates within some bounds for which the function has a result that exists. If there are none, it's a date outside of
/// them, so that all fail. A later date never has an earlier result.
fn dates_with_result(function: DateFunction, bounds: Bounds, limits: Bounds) -> Bounds {
    let (min, max) = (bounds.min.clamp(-FAR, FAR), bounds.max.clamp(-FAR, FAR));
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
