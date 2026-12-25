//! Pipelines for window functions, over rows that are sorted by their partition and order.
//!
//! Every row has a number, and so do the groups that it belongs to: its partition, and the rows that have the same place in the order. So nearly
//! everything is a calculation with the numbers of rows, and other rows are read by their number:
//!
//! ```text
//! row_number()                                   row - start of the partition + 1
//! rank()                                         start of the rows with the same place - start of the partition + 1
//! lag(x)                                         x in row - 1, if that isn't before the start of the partition
//! sum(x) OVER (... ROWS 3 PRECEDING)             the sum of all rows up to this one, minus the sum up to row - 4
//! ```
//!
//! Sums, counts and averages of whole numbers and decimals are exact. So they are added up once over all rows, and what's between two rows is the
//! difference. All others are added up for each partition, which gives them for frames that start with it.

use super::{
    Query,
    facts::Facts,
    filter::ranges,
    groups::{Source, states_of_row},
    order::Packing,
    output::{Kept, aggregated, bounds},
    states::{State, Stored, states},
    steps::Steps,
};
use crate::{
    AddedUp, Aggregate, Arithmetic, Bounds, Comparison, Expr, ExprKind, Frame, FrameEnd, FrameUnits, Input, KeyEnd, Merge, Pipeline, Step, Ties, Type, Value, WindowFunction,
    WindowPlace, WindowValue, Windows, plan::either_bounds, windows::group_size,
};
use std::collections::HashMap;

/// The window functions of a query, and what comes right after them.
#[derive(Clone, Copy)]
pub struct WindowPlan<'a> {
    pub kept: &'a [Expr],
    pub functions: &'a [WindowFunction],
    /// What rows have to pass after that. It's about the columns that are kept, and then the functions.
    pub filter: Option<&'a Expr>,
}

impl WindowPlan<'_> {
    /// What it's about, apart from what the rows are sorted by.
    pub fn exprs(&self) -> Vec<&Expr> {
        self.kept.iter().chain(self.functions.iter().flat_map(WindowFunction::exprs)).collect()
    }

    /// What it needs of each row. Aggregates can do with something else than their value, such as `x` for `sum(x + 1)`.
    pub fn needed(&self, facts: &Facts) -> Vec<Expr> {
        let of_function = |function: &WindowFunction| -> Vec<Expr> {
            match &function.value {
                WindowValue::Aggregate(aggregate, frame) => states(&query_of(aggregate, frame), facts).iter().flat_map(State::exprs).cloned().collect(),
                _ => function.exprs().into_iter().cloned().collect(),
            }
        };
        self.kept.iter().cloned().chain(self.functions.iter().flat_map(of_function)).collect()
    }

    /// If the filter only lets the first rows of each partition pass, and no function needs any of the others for these.
    pub fn best_rows(&self) -> Option<BestRows> {
        let ranges = ranges(self.filter?);
        let best = self.functions.iter().enumerate().filter_map(|(number, function)| {
            let ties = match function.value {
                WindowValue::RowNumber => Ties::InOrder,
                WindowValue::Rank => Ties::Same,
                WindowValue::DenseRank => Ties::One,
                _ => return None,
            };
            let (_, most) = *ranges.get(&(self.kept.len() + number))?;
            (most <= MOST_BEST_ROWS).then_some(BestRows { partition: function.partition, order: function.order, rows: most.max(1) as usize, ties })
        });
        best.filter(|best| self.functions.iter().all(|function| function.only_needs(best))).min_by_key(|best| best.rows)
    }
}

/// With more, looking for them early isn't worth it.
const MOST_BEST_ROWS: i64 = 1000;

/// The first rows of each partition. See [`BestOfGroups`](crate::BestOfGroups).
#[derive(Clone, Copy, Debug)]
pub struct BestRows {
    /// How many of the first keys say which partition a row is in, and how many say which ones are better.
    pub partition: usize,
    pub order: usize,
    pub rows: usize,
    pub ties: Ties,
}

/// No frame reaches further, and nothing overflows with numbers of rows that are at most this far away.
const FAR: i64 = 1 << 60;

/// Something about the current row, or about groups.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Place {
    Row,
    Group { level: usize },
    Start { level: usize, group: Value },
    First { level: usize, group: Value, of: usize },
}

/// The rows once they are sorted, with the columns that are kept and the functions.
pub struct NumberedRows<'a> {
    plan: &'a WindowPlan<'a>,
    packing: &'a Packing,
    /// About the rows before.
    facts: &'a Facts,
    levels: Vec<KeyEnd>,
    /// What's added up, and the level at which each state starts again.
    stored: Stored,
    starts_again: Vec<Option<usize>>,
    /// The values of which only those count that aren't null.
    lists: Vec<Expr>,
    /// The words that were loaded, by the row that they are from.
    words: HashMap<(Option<Value>, usize), Value>,
    places: HashMap<Place, Value>,
    functions: Vec<Option<[Value; 2]>>,
}

/// The state that counts the values that aren't null.
fn count_of(value: &Expr) -> State {
    State::Values(vec![value.clone()])
}

/// An aggregate over the rows of a frame, as if they were a group. If there's always one of them, it's as if there was a key.
fn query_of(aggregate: &Aggregate, frame: &Frame) -> Query {
    let keys = if frame.has_current_row() { vec![Expr::constant(0, Type::Int32)] } else { vec![] };
    Query { keys, sets: vec![], aggregates: vec![aggregate.clone()], having: None }
}

impl<'a> NumberedRows<'a> {
    pub fn new(plan: &'a WindowPlan<'a>, packing: &'a Packing, facts: &'a Facts) -> Self {
        let end = |keys: usize| {
            let (bits, texts) = packing.end(keys);
            KeyEnd { bits, texts }
        };
        let mut levels: Vec<KeyEnd> = vec![];
        for function in plan.functions {
            levels.push(end(function.partition));
            levels.extend(function.needs_order().then(|| end(function.order)));
        }
        levels.sort_by_key(|end| (end.bits, end.texts));
        levels.dedup();
        let mut lists: Vec<Expr> = vec![];
        let mut kept: Vec<(State, Option<usize>)> = vec![];
        for function in plan.functions {
            let level = levels.iter().position(|level| *level == end(function.partition)).expect("it was added");
            let of_function = match &function.value {
                WindowValue::Aggregate(aggregate, frame) => states(&query_of(aggregate, frame), facts),
                _ => match function.value_without_nulls().filter(|value| facts.bounds(value).nullable) {
                    Some(value) => {
                        lists.extend((!lists.contains(value)).then(|| value.clone()));
                        vec![count_of(value)]
                    }
                    None => vec![],
                },
            };
            // How many rows a frame has is known without counting.
            for state in of_function.into_iter().filter(|state| *state != State::Rows) {
                let is_exact = Stored::recorded(vec![state.clone()], facts).layout.fields.iter().all(|field| field.merge == Merge::Add);
                let state = (state, (!is_exact).then_some(level));
                if !kept.contains(&state) {
                    kept.push(state);
                }
            }
        }
        let (states, starts_again) = kept.into_iter().unzip();
        let functions = vec![None; plan.functions.len()];
        NumberedRows { plan, packing, facts, levels, stored: Stored::recorded(states, facts), starts_again, lists, words: HashMap::new(), places: HashMap::new(), functions }
    }

    /// Everything that has to happen before the rows of the result can be made.
    pub fn windows(&self) -> Windows {
        let pipeline = |steps: Steps| Pipeline { layout: self.packing.layout(), loops: vec![steps.build(Input::Numbered)], ..Pipeline::default() };
        let records = (!self.stored.states.is_empty()).then(|| {
            let mut steps = Steps::default();
            let cells = states_of_row(&mut steps, &mut SortedRows { packing: self.packing, facts: self.facts, words: HashMap::new() }, self.facts, &self.stored);
            steps.push(Step::Output { cells });
            pipeline(steps)
        });
        let mut fields = vec![];
        for (kept, level) in self.stored.states.iter().zip(&self.starts_again) {
            fields.extend(self.stored.layout.fields[kept.fields.clone()].iter().map(|field| AddedUp { merge: field.merge, level: *level }));
        }
        let list = |value: &Expr| {
            let mut steps = Steps::default();
            let mut words = HashMap::new();
            let value = of_row(&mut steps, self.packing, self.facts, &mut words, None, value);
            let present = steps.boolean(&[], |out| Step::Present { out, value });
            steps.push(Step::Keep(present));
            let row = steps.add_bounded(Bounds::new(0, FAR), Step::RowNumber);
            steps.push(Step::Output { cells: vec![row] });
            pipeline(steps)
        };
        Windows { levels: self.levels.clone(), records, fields, lists: self.lists.iter().map(list).collect() }
    }

    /// Only the rows that pass the filter.
    pub fn filter(&mut self, steps: &mut Steps) {
        if let Some(filter) = self.plan.filter {
            let filter = filter.simplified(&|number| self.bounds(number));
            steps.keep(&filter, &mut |steps, input| self.input(steps, input));
        }
    }

    /// Of all columns.
    pub fn all_bounds(&self) -> Vec<Bounds> {
        (0..self.plan.kept.len() + self.plan.functions.len()).map(|number| self.bounds(number)).collect()
    }

    /// What's known about a column that is kept, or about a function. If it's a float, that's about its order.
    fn bounds(&self, number: usize) -> Bounds {
        let facts = self.facts;
        let Some(number) = number.checked_sub(self.plan.kept.len()) else { return facts.bounds(&self.plan.kept[number].clone().ordered()) };
        let of = |value: &Expr| facts.bounds(&value.clone().ordered());
        match &self.plan.functions[number].value {
            WindowValue::PercentRank | WindowValue::CumeDist => Bounds::ANY,
            WindowValue::Ntile(parts) => Bounds::new(1, *parts),
            WindowValue::Before { value, rows, otherwise, .. } => {
                let either = either_bounds([value, otherwise], [of(value), of(otherwise)]);
                Bounds { nullable: either.nullable || of(rows).nullable, ..either }
            }
            WindowValue::Of { value, place, frame, ignores_nulls } => {
                let is_there = frame.has_current_row() && !matches!(place, WindowPlace::Nth(_)) && !(*ignores_nulls && of(value).nullable);
                Bounds { nullable: !is_there || of(value).nullable, ..of(value) }
            }
            WindowValue::Aggregate(aggregate, frame) => {
                let query = query_of(aggregate, frame);
                bounds(&query, facts, query.keys.len())
            }
            _ => Bounds::new(1, facts.most_rows.max(1) as i64),
        }
    }

    /// Adds the steps for a column that is kept, or a function.
    pub fn input(&mut self, steps: &mut Steps, input: &Expr) -> Value {
        steps.of_group(input, &mut |steps, input| {
            let (number, half) = match &input.kind {
                ExprKind::Rest(text) => (text.column_number(), 1),
                _ => (input.column_number(), 0),
            };
            if let Some(number) = number.checked_sub(self.plan.kept.len()) {
                return self.function(steps, number)[half];
            }
            let kept = &self.plan.kept[number];
            self.of_row(steps, None, &if half == 1 { kept.clone().rest() } else { kept.clone() })
        })
    }

    /// The value of something about the rows before, in the row with this number or the current one.
    fn of_row(&mut self, steps: &mut Steps, row: Option<Value>, expr: &Expr) -> Value {
        of_row(steps, self.packing, self.facts, &mut self.words, row, expr)
    }

    /// The same for both of its numbers if it's text.
    fn numbers_of_row(&mut self, steps: &mut Steps, row: Option<Value>, expr: &Expr) -> [Value; 2] {
        let first = self.of_row(steps, row, expr);
        [first, if expr.ty.is_text() { self.of_row(steps, row, &expr.clone().rest()) } else { first }]
    }

    fn function(&mut self, steps: &mut Steps, number: usize) -> [Value; 2] {
        if let Some(values) = self.functions[number] {
            return values;
        }
        let values = self.calculate(steps, &self.plan.functions[number]);
        self.functions[number] = Some(values);
        values
    }

    // ---- Places ----

    fn place(&mut self, steps: &mut Steps, place: Place) -> Value {
        *self.places.entry(place).or_insert_with(|| {
            let bounds = Bounds::new(0, FAR);
            let size = |level: usize| group_size(level, self.levels.len());
            match place {
                Place::Row => steps.add_bounded(bounds, Step::RowNumber),
                Place::Group { level } => steps.add_bounded(bounds, |out| Step::GroupNumber { out, level }),
                // A group is its own first one.
                Place::First { level, group, of } if of == level => group,
                Place::First { level, group, of } => steps.add_bounded(bounds, |out| Step::OfGroup { out, level, size: size(level), group, number: of - level }),
                Place::Start { level, group } => steps.add_bounded(bounds, |out| Step::OfGroup { out, level, size: size(level), group, number: 0 }),
            }
        })
    }

    fn level(&self, keys: usize) -> usize {
        let (bits, texts) = self.packing.end(keys);
        self.levels.iter().position(|level| *level == KeyEnd { bits, texts }).expect("it was added")
    }

    fn start(&mut self, steps: &mut Steps, level: usize) -> Value {
        let group = self.place(steps, Place::Group { level });
        self.place(steps, Place::Start { level, group })
    }

    /// The number of the group after the current one.
    fn next_group(&mut self, steps: &mut Steps, level: usize) -> Value {
        let group = self.place(steps, Place::Group { level });
        moved(steps, group, 1)
    }

    fn end(&mut self, steps: &mut Steps, level: usize) -> Value {
        // Adding up the same two numbers again doesn't take another step, but it would if this was calculated twice.
        let group = self.next_group(steps, level);
        self.place(steps, Place::Start { level, group })
    }

    /// The number of the first row of a frame, and the one after its last row.
    fn frame(&mut self, steps: &mut Steps, function: &WindowFunction, frame: Frame) -> [Value; 2] {
        let partition = self.level(function.partition);
        let ends = [self.start(steps, partition), self.end(steps, partition)];
        let [start, end] = [(frame.start, 0), (frame.end, 1)].map(|(offset, is_end)| match (frame.units, offset) {
            (_, FrameEnd::Unbounded) => ends[is_end],
            (FrameUnits::Rows, FrameEnd::Offset(offset)) => {
                let row = self.place(steps, Place::Row);
                let by = offset.clamp(-FAR / 4, FAR / 4) + is_end as i64;
                let row = moved(steps, row, by);
                // The current row is always in the partition.
                if by < is_end as i64 { larger(steps, row, ends[0]) } else if by > is_end as i64 { smaller(steps, row, ends[1]) } else { row }
            }
            (FrameUnits::Range, FrameEnd::Offset(_)) => {
                let level = self.level(function.order);
                if is_end == 0 { self.start(steps, level) } else { self.end(steps, level) }
            }
            (FrameUnits::Groups, FrameEnd::Offset(offset)) => {
                let level = self.level(function.order);
                let group = self.place(steps, Place::Group { level });
                let by = offset.clamp(-FAR / 4, FAR / 4) + is_end as i64;
                let mut group = moved(steps, group, by);
                if by != is_end as i64 {
                    let of = if by < is_end as i64 { self.place(steps, Place::Group { level: partition }) } else { self.next_group(steps, partition) };
                    let limit = self.place(steps, Place::First { level: partition, group: of, of: level });
                    group = if by < is_end as i64 { larger(steps, group, limit) } else { smaller(steps, group, limit) };
                }
                self.place(steps, Place::Start { level, group })
            }
        });
        // Such as from 2 to 3 rows before.
        let is_backwards = matches!((frame.start, frame.end), (FrameEnd::Offset(start), FrameEnd::Offset(end)) if start > end);
        [start, if is_backwards { larger(steps, start, end) } else { end }]
    }

    // ---- Functions ----

    fn calculate(&mut self, steps: &mut Steps, function: &WindowFunction) -> [Value; 2] {
        let float = |steps: &mut Steps, number: Value| steps.convert(number, Type::Int64, Type::Float64);
        let partition = self.level(function.partition);
        let result = match &function.value {
            WindowValue::RowNumber => {
                let (row, start) = (self.place(steps, Place::Row), self.start(steps, partition));
                let before = distance(steps, start, row);
                moved(steps, before, 1)
            }
            WindowValue::Rank | WindowValue::PercentRank => {
                let order = self.level(function.order);
                let (start, same) = (self.start(steps, partition), self.start(steps, order));
                let before = distance(steps, start, same);
                if function.value == WindowValue::Rank {
                    moved(steps, before, 1)
                } else {
                    let end = self.end(steps, partition);
                    let rows = distance(steps, start, end);
                    let one = steps.constant(1, Type::Int64);
                    let others = moved(steps, rows, -1);
                    let others = larger(steps, others, one);
                    let [before, others] = [before, others].map(|number| float(steps, number));
                    steps.float_arithmetic(Arithmetic::Divide, before, others, Type::Float64)
                }
            }
            WindowValue::DenseRank => {
                let order = self.level(function.order);
                let [of, group] = [partition, order].map(|level| self.place(steps, Place::Group { level }));
                let first = self.place(steps, Place::First { level: partition, group: of, of: order });
                let before = distance(steps, first, group);
                moved(steps, before, 1)
            }
            WindowValue::CumeDist => {
                let order = self.level(function.order);
                let (start, end, same) = (self.start(steps, partition), self.end(steps, partition), self.end(steps, order));
                let [part, rows] = [same, end].map(|end| {
                    let rows = distance(steps, start, end);
                    float(steps, rows)
                });
                steps.float_arithmetic(Arithmetic::Divide, part, rows, Type::Float64)
            }
            WindowValue::Ntile(parts) => {
                let (row, start, end) = (self.place(steps, Place::Row), self.start(steps, partition), self.end(steps, partition));
                let (before, rows) = (distance(steps, start, row), distance(steps, start, end));
                ntile(steps, before, rows, *parts)
            }
            WindowValue::Before { value, rows, otherwise, ignores_nulls } => return self.before(steps, function, value, rows, otherwise, *ignores_nulls),
            WindowValue::Of { value, place, frame, ignores_nulls } => return self.of_frame(steps, function, place, value, *frame, *ignores_nulls),
            WindowValue::Aggregate(aggregate, frame) => {
                let [start, end] = self.frame(steps, function, *frame);
                let (has_rows, from_start) = (frame.has_current_row(), frame.start == FrameEnd::Unbounded);
                let kept = Within { stored: &self.stored, starts_again: &self.starts_again, partition, start, end, has_rows, from_start };
                return aggregated(steps, &query_of(aggregate, frame), self.facts, &kept, aggregate);
            }
        };
        let (Bounds { min, max, .. }, ty) = (self.bounds(self.plan.kept.len() + self.plan.functions.iter().position(|other| other == function).expect("it's one of them")), function.ty());
        let value = if ty == Type::Float64 { result } else { steps.add_bounded(Bounds::new(min, max), |out| Step::Assume { out, value: result }) };
        [value; 2]
    }

    /// The value of another row if a condition is true, and otherwise something else.
    fn value_if(&mut self, steps: &mut Steps, is_there: Option<Value>, row: Value, value: &Expr, otherwise: Option<&Expr>) -> [Value; 2] {
        let Some(condition) = is_there else { return self.numbers_of_row(steps, Some(row), value) };
        // There may be no such row, so something else is read in its place.
        let current = self.place(steps, Place::Row);
        let row = steps.add_bounded(Bounds::new(0, FAR), |out| Step::Select { out, condition, then: row, otherwise: current });
        let then = steps.only_if(condition, |steps| self.numbers_of_row(steps, Some(row), value));
        let otherwise = match otherwise {
            Some(otherwise) => {
                let is_missing = steps.boolean(&[], |out| Step::Not { out, value: condition });
                steps.only_if(is_missing, |steps| self.numbers_of_row(steps, None, otherwise))
            }
            None => [steps.add_bounded(Bounds::NULL, |out| Step::Null { out }); 2],
        };
        let half = |steps: &mut Steps, half: usize| {
            let (then, otherwise) = (then[half], otherwise[half]);
            let [a, b] = [then, otherwise].map(|value| steps.bounds(value));
            let is_null = |bounds: Bounds| bounds == Bounds::NULL;
            let nullable = a.nullable || b.nullable;
            let bounds = if is_null(b) { Bounds { nullable, ..a } } else if is_null(a) { Bounds { nullable, ..b } } else { Bounds { min: a.min.min(b.min), max: a.max.max(b.max), nullable } };
            steps.add_bounded(bounds, |out| Step::Select { out, condition, then, otherwise })
        };
        let first = half(steps, 0);
        [first, if value.ty.is_text() { half(steps, 1) } else { first }]
    }

    /// `lag` and `lead`.
    fn before(&mut self, steps: &mut Steps, function: &WindowFunction, value: &Expr, rows: &Expr, otherwise: &Expr, ignores_nulls: bool) -> [Value; 2] {
        let partition = self.level(function.partition);
        let row = self.place(steps, Place::Row);
        let list = if ignores_nulls { self.lists.iter().position(|other| other == value) } else { None };
        let known = if let ExprKind::Constant(rows) = rows.kind { Some(rows) } else { None };
        let (number, is_there) = if let (Some(list), Some(rows)) = (list, known.filter(|rows| *rows != 0)) {
            // Rows without a value aren't in the list.
            let [before, at_start, at_end] = {
                let (start, end) = (self.start(steps, partition), self.end(steps, partition));
                let row = if rows > 0 { row } else { moved(steps, row, 1) };
                [row, start, end].map(|end| self.count_before(steps, value, end))
            };
            let by = if rows > 0 { -rows.min(FAR / 4) } else { -rows.max(-FAR / 4) - 1 };
            let number = moved(steps, before, by);
            let is_there = if rows > 0 { steps.compare(Comparison::Ge, number, at_start) } else { steps.compare(Comparison::Lt, number, at_end) };
            let zero = steps.constant(0, Type::Int64);
            let number = steps.add_bounded(Bounds::new(0, FAR), |out| Step::Select { out, condition: is_there, then: number, otherwise: zero });
            (steps.add_bounded(Bounds::new(0, i64::MAX), |out| Step::Listed { out, list, number }), Some(is_there))
        } else {
            let by = match known {
                Some(rows) => steps.constant(rows.clamp(-FAR / 4, FAR / 4), Type::Int64),
                None => {
                    let by = self.of_row(steps, None, rows);
                    let by = steps.add(|out| Step::OrZero { out, value: by });
                    limited(steps, by, -FAR / 4, FAR / 4)
                }
            };
            let number = steps.add_bounded(Bounds::new(-FAR, FAR), |out| Step::Arithmetic { out, op: Arithmetic::Subtract, left: row, right: by, check: None });
            let is_after = (known.is_none_or(|rows| rows > 0)).then(|| {
                let start = self.start(steps, partition);
                steps.compare(Comparison::Ge, number, start)
            });
            let is_before = (known.is_none_or(|rows| rows < 0)).then(|| {
                let end = self.end(steps, partition);
                steps.compare(Comparison::Lt, number, end)
            });
            let both = |left, right| steps.boolean(&[], |out| Step::And { out, left, right });
            (number, is_after.into_iter().chain(is_before).reduce(both))
        };
        let values = self.value_if(steps, is_there, number, value, Some(otherwise));
        if known.is_some() || !self.facts.bounds(rows).nullable {
            return values;
        }
        let rows = self.of_row(steps, None, rows);
        let is_known = steps.boolean(&[], |out| Step::Present { out, value: rows });
        self.or_null(steps, values, is_known)
    }

    fn or_null(&mut self, steps: &mut Steps, values: [Value; 2], condition: Value) -> [Value; 2] {
        let null = steps.add_bounded(Bounds::NULL, |out| Step::Null { out });
        values.map(|then| {
            let bounds = Bounds { nullable: true, ..steps.bounds(then) };
            steps.add_bounded(bounds, |out| Step::Select { out, condition, then, otherwise: null })
        })
    }

    /// `first_value` and the like.
    fn of_frame(&mut self, steps: &mut Steps, function: &WindowFunction, place: &WindowPlace, value: &Expr, frame: Frame, ignores_nulls: bool) -> [Value; 2] {
        let [mut start, mut end] = self.frame(steps, function, frame);
        let list = if ignores_nulls { self.lists.iter().position(|other| other == value) } else { None };
        if list.is_some() {
            // From here on, these are the places in the list.
            [start, end] = [start, end].map(|row| self.count_before(steps, value, row));
        }
        let mut is_there = (!frame.has_current_row() || list.is_some()).then(|| steps.compare(Comparison::Gt, end, start));
        let mut number = match place {
            WindowPlace::First => start,
            WindowPlace::Last => moved(steps, end, -1),
            WindowPlace::Nth(expr) => {
                let nth = self.of_row(steps, None, expr);
                let nth = steps.add(|out| Step::OrZero { out, value: nth });
                let nth = limited(steps, nth, 0, FAR / 4);
                let number = steps.add_bounded(Bounds::new(-1, FAR), |out| Step::Arithmetic { out, op: Arithmetic::Add, left: start, right: nth, check: None });
                let number = moved(steps, number, -1);
                // It's 0 if the number is null.
                let (left, right) = (steps.compare(Comparison::Ge, number, start), steps.compare(Comparison::Lt, number, end));
                is_there = Some(steps.boolean(&[], |out| Step::And { out, left, right }));
                number
            }
        };
        if let (Some(list), Some(condition)) = (list, is_there) {
            let zero = steps.constant(0, Type::Int64);
            number = steps.add_bounded(Bounds::new(0, FAR), |out| Step::Select { out, condition, then: number, otherwise: zero });
            number = steps.add_bounded(Bounds::new(0, i64::MAX), |out| Step::Listed { out, list, number });
        }
        self.value_if(steps, is_there, number, value, None)
    }

    /// How many rows before this one have a value that isn't null. That's also the place in the list of the next one.
    fn count_before(&mut self, steps: &mut Steps, value: &Expr, row: Value) -> Value {
        let field = self.stored.fields(&count_of(value)).expect("it was added").start;
        let row = moved(steps, row, -1);
        let size = self.stored.layout.fields.len();
        steps.add_bounded(Bounds::new(0, FAR), |out| Step::Recorded { out, row, size, field })
    }
}

/// The number of a row's part, given how many rows are before it. The first parts have one row more if they can't all have the same size.
fn ntile(steps: &mut Steps, before: Value, rows: Value, parts: i64) -> Value {
    let calculate = |steps: &mut Steps, op, left, right, least: i64| steps.add_bounded(Bounds::new(least, FAR), |out| Step::Arithmetic { out, op, left, right, check: None });
    let [parts, one] = [parts, 1].map(|number| steps.constant(number, Type::Int64));
    let size = calculate(steps, Arithmetic::Divide, rows, parts, 0);
    let in_parts = calculate(steps, Arithmetic::Multiply, size, parts, 0);
    let larger_parts = calculate(steps, Arithmetic::Subtract, rows, in_parts, 0);
    let larger_size = calculate(steps, Arithmetic::Add, size, one, 1);
    let in_larger = calculate(steps, Arithmetic::Multiply, larger_parts, larger_size, 0);
    let is_in_larger = steps.compare(Comparison::Lt, before, in_larger);
    let of_larger = calculate(steps, Arithmetic::Divide, before, larger_size, 0);
    let after = steps.add_bounded(Bounds::new(-FAR, FAR), |out| Step::Arithmetic { out, op: Arithmetic::Subtract, left: before, right: in_larger, check: None });
    // There may be more parts than rows, and then this isn't used.
    let size = steps.add_bounded(Bounds::new(1, FAR), |out| Step::Larger { out, left: size, right: one });
    let others = steps.add_bounded(Bounds::new(-FAR, FAR), |out| Step::Arithmetic { out, op: Arithmetic::Divide, left: after, right: size, check: None });
    let of_others = steps.add_bounded(Bounds::new(-FAR, FAR), |out| Step::Arithmetic { out, op: Arithmetic::Add, left: larger_parts, right: others, check: None });
    let part = steps.add_bounded(Bounds::new(0, FAR), |out| Step::Select { out, condition: is_in_larger, then: of_larger, otherwise: of_others });
    moved(steps, part, 1)
}

/// The number of a row or group that comes this many after another one, which doesn't have to exist.
fn moved(steps: &mut Steps, number: Value, by: i64) -> Value {
    if by == 0 {
        return number;
    }
    let right = steps.constant(by, Type::Int64);
    steps.add_bounded(Bounds::new(-FAR, FAR), |out| Step::Arithmetic { out, op: Arithmetic::Add, left: number, right, check: None })
}

/// How many rows or groups there are from one to another one that comes later.
fn distance(steps: &mut Steps, from: Value, to: Value) -> Value {
    steps.add_bounded(Bounds::new(0, FAR), |out| Step::Arithmetic { out, op: Arithmetic::Subtract, left: to, right: from, check: None })
}

fn larger(steps: &mut Steps, left: Value, right: Value) -> Value {
    steps.add_bounded(Bounds::new(-FAR, FAR), |out| Step::Larger { out, left, right })
}

fn smaller(steps: &mut Steps, left: Value, right: Value) -> Value {
    steps.add_bounded(Bounds::new(-FAR, FAR), |out| Step::Smaller { out, left, right })
}

/// The nearest number that's between these two.
fn limited(steps: &mut Steps, number: Value, least: i64, most: i64) -> Value {
    let [left, right] = [least, most].map(|limit| steps.constant(limit, Type::Int64));
    let number = steps.add(|out| Step::Larger { out, left: number, right: left });
    steps.add_bounded(Bounds::new(least, most), |out| Step::Smaller { out, left: number, right })
}

/// See [`NumberedRows::of_row`].
fn of_row(steps: &mut Steps, packing: &Packing, facts: &Facts, words: &mut HashMap<(Option<Value>, usize), Value>, row: Option<Value>, expr: &Expr) -> Value {
    let known = |number: usize| facts.bounds[number];
    let expr = expr.simplified(&known);
    let mut load = |steps: &mut Steps, field: usize| *words.entry((row, field)).or_insert_with(|| steps.add(|out| match row {
        Some(row) => Step::FieldOf { out, row, field },
        None => Step::Field { out, field },
    }));
    steps.about_input(row, |steps| {
        let mut input = |steps: &mut Steps, input: &Expr| packing.input(steps, &mut load, input, input.bounds(&known));
        if packing.is_key(&expr) { input(steps, &expr) } else { steps.expression(&expr, &mut input) }
    })
}

/// What's calculated for each of the sorted rows on its own.
struct SortedRows<'a> {
    packing: &'a Packing,
    facts: &'a Facts,
    words: HashMap<(Option<Value>, usize), Value>,
}

impl Source for SortedRows<'_> {
    fn own(&self, expr: &Expr) -> Expr {
        expr.clone()
    }

    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        of_row(steps, self.packing, self.facts, &mut self.words, None, expr)
    }
}

/// What was kept of the rows of a frame.
struct Within<'a> {
    stored: &'a Stored,
    starts_again: &'a [Option<usize>],
    /// The level of its partition.
    partition: usize,
    start: Value,
    end: Value,
    /// Whether it always has some rows, and whether it starts with the partition.
    has_rows: bool,
    from_start: bool,
}

impl Kept for Within<'_> {
    fn read_all(&self, steps: &mut Steps, state: &State, bounds: Bounds) -> Vec<Value> {
        if *state == State::Rows {
            let rows = distance(steps, self.start, self.end);
            return vec![steps.add_bounded(bounds, |out| Step::Assume { out, value: rows })];
        }
        // It can be there for several partitions.
        let is_own = |level: &Option<usize>| level.is_none_or(|level| level == self.partition);
        let found = self.stored.states.iter().zip(self.starts_again).find(|(kept, level)| kept.state == *state && is_own(level));
        let (fields, is_exact) = found.map(|(kept, level)| (kept.fields.clone(), level.is_none())).unwrap_or_else(|| unreachable!("{state:?} is kept"));
        let last = moved(steps, self.end, -1);
        let size = self.stored.layout.fields.len();
        let read = |steps: &mut Steps, row: Value, field: usize| steps.add(|out| Step::Recorded { out, row, size, field });
        if is_exact {
            let before = moved(steps, self.start, -1);
            return fields.map(|field| {
                let [left, right] = [last, before].map(|row| read(steps, row, field));
                steps.add_bounded(bounds, |out| Step::Arithmetic { out, op: Arithmetic::Subtract, left, right, check: None })
            }).collect();
        }
        assert!(self.from_start, "the front end only lets these through");
        let is_there = (!self.has_rows).then(|| steps.compare(Comparison::Gt, self.end, self.start));
        fields.map(|field| {
            let value = read(steps, last, field);
            let Some(condition) = is_there else { return value };
            let zero = steps.constant(0, Type::Int64);
            steps.add(|out| Step::Select { out, condition, then: value, otherwise: zero })
        }).collect()
    }
}

impl WindowFunction {
    /// Whether it makes a difference which rows have the same place in the order.
    fn needs_order(&self) -> bool {
        match &self.value {
            WindowValue::Rank | WindowValue::DenseRank | WindowValue::PercentRank | WindowValue::CumeDist => true,
            WindowValue::Of { frame, .. } | WindowValue::Aggregate(_, frame) => frame.units != FrameUnits::Rows && [frame.start, frame.end].iter().any(|end| *end != FrameEnd::Unbounded),
            WindowValue::RowNumber | WindowValue::Ntile(_) | WindowValue::Before { .. } => false,
        }
    }

    /// Whether its value for the best rows is the same without all of the others.
    fn only_needs(&self, best: &BestRows) -> bool {
        // Then either all rows with the same place are left, or none.
        let has_all_ties = best.ties != Ties::InOrder && self.order >= best.order;
        let ends_there = |frame: &Frame| match frame.end {
            FrameEnd::Unbounded => false,
            FrameEnd::Offset(end) => end <= 0 && (frame.units == FrameUnits::Rows || has_all_ties),
        };
        let only_looks_back = match &self.value {
            WindowValue::RowNumber | WindowValue::Rank | WindowValue::DenseRank => true,
            WindowValue::PercentRank | WindowValue::CumeDist | WindowValue::Ntile(_) => false,
            WindowValue::Before { rows, .. } => matches!(rows.kind, ExprKind::Constant(0..)),
            WindowValue::Of { frame, .. } | WindowValue::Aggregate(_, frame) => ends_there(frame),
        };
        only_looks_back && self.partition == best.partition
    }

    /// The value of which only those count that aren't null, if it's one like that.
    fn value_without_nulls(&self) -> Option<&Expr> {
        match &self.value {
            WindowValue::Before { value, ignores_nulls: true, .. } | WindowValue::Of { value, ignores_nulls: true, .. } => Some(value),
            _ => None,
        }
    }
}
