//! The last pipeline of a query, which makes the rows of the result, and the one before it if they are
//! sorted.

use super::{Ending, Query, Table, columns, filter::conjuncts, order::Packing, states::{Extreme, State, Stored, Sum}, steps::{ColumnStep, Steps}};
use crate::{Aggregate, Arithmetic, Bounds, Exact, Expr, Input, Order, Output, OutputColumn, Pipeline, Step, Type, Value};

/// For queries that aren't about groups. Goes straight from batches of the table to rows.
pub fn of_rows(ending: &Ending, table: &mut Table) -> Output {
    let passing = table.bounds.clone();
    let bounds = |number: usize| passing[number];
    let filter_can_fail = table.filter.iter().any(|expr| expr.can_fail(&|number| table.schema.columns[number].bounds()));
    let packing = Packing::new(ending, table.schema.rows, filter_can_fail, &bounds);
    let best = packing.as_ref().filter(|packing| packing.keeps_best);

    let (mut loops, mut is_checked) = (vec![], false);
    let filtered = !table.filter.is_empty() || best.is_some();
    if filtered {
        let mut steps = Steps::default();
        table.filter(&mut steps);
        if let Some(best) = best {
            is_checked = best.keep_best_early(&mut steps, &mut |steps, number| table.passing_column(steps, number));
        }
        steps.push(Step::Buffer { hash: None });
        loops.push(steps.build(Input::Batch));
    }
    let mut steps = Steps::default();
    let mut output = finish(&mut steps, ending, packing, is_checked, &mut |steps, number| table.passing_column(steps, number), &bounds);
    loops.push(steps.build(Input::Buffer { filtered }));
    output.pipeline = Pipeline { columns: table.columns.clone(), loops, ..Pipeline::default() };
    output
}

/// For queries about groups, once they are complete.
pub fn of_groups(query: &Query, ending: &Ending, table: &Table, stored: &Stored) -> Output {
    let mut steps = Steps::default();
    let mut groups = Groups::new(&mut steps, query, table, stored);
    let bounds = |number: usize| bounds(query, table, number);
    // A single row doesn't have to be sorted.
    let having_can_fail = query.having.is_some_and(|having| having.can_fail(&bounds));
    let packing = if query.keys.is_empty() { None } else { Packing::new(ending, table.schema.rows, having_can_fail, &bounds) };
    // Before filtering, because a sum that doesn't fit is an error for every group. If nothing is filtered, most
    // aggregates can wait until they're needed, so that not all of them need a register at the same time.
    let is_filtered = query.having.is_some() || packing.as_ref().is_some_and(|packing| packing.keeps_best);
    let needed = columns(ending.sort.iter().map(|key| &key.expr).chain(ending.outputs), &bounds);
    for number in 0..query.keys.len() + query.aggregates.len() {
        if is_filtered || !needed.contains(&number) {
            groups.column(&mut steps, number);
        }
    }
    if let Some(having) = query.having {
        for predicate in conjuncts(having, &bounds) {
            steps.keep(&predicate, &mut |steps, number| groups.column(steps, number));
        }
    }
    let mut output = finish(&mut steps, ending, packing, false, &mut |steps, number| groups.column(steps, number), &bounds);
    output.pipeline = Pipeline { layout: stored.layout.clone(), loops: vec![steps.build(Input::Groups)], ..Pipeline::default() };
    output
}

/// Adds the steps that make a row, and returns everything but the pipeline with these steps. `is_checked` says
/// whether an earlier loop has skipped all rows that aren't good enough.
fn finish(steps: &mut Steps, ending: &Ending, packing: Option<Packing>, is_checked: bool, column: &mut ColumnStep, bounds: &dyn Fn(usize) -> Bounds) -> Output {
    let (columns, width, order);
    if let Some(packing) = packing {
        packing.append(steps, is_checked, column);
        let mut steps = Steps::default();
        let mut loaded = vec![None; packing.words];
        (columns, width) = row(&mut steps, ending, &mut |steps, number| packing.column(steps, &mut loaded, number, bounds(number)), bounds);
        // Moving rows around costs more than following pointers if they are large.
        let input = if packing.words <= MOST_WORDS_TO_MOVE { Input::Rows } else { Input::RowPointers };
        let output = Pipeline { layout: packing.layout(), loops: vec![steps.build(input)], ..Pipeline::default() };
        let Packing { words, key_bits, keeps_best, .. } = packing;
        order = Some(Order { words, key_bits, keeps_best, first: packing.first_key(bounds), output });
    } else {
        (columns, width) = row(steps, ending, column, bounds);
        order = None;
    }
    Output { pipeline: Pipeline::default(), order, offset: ending.offset, limit: ending.limit, columns, width }
}

/// The largest rows that are moved when they are sorted. For others, it's a pointer to them.
pub const MOST_WORDS_TO_MOVE: usize = 2;

/// Adds the steps that append a row to the result, and returns where each column is in it.
fn row(steps: &mut Steps, ending: &Ending, column: &mut ColumnStep, bounds: &dyn Fn(usize) -> Bounds) -> (Vec<OutputColumn>, usize) {
    let (mut cells, mut columns) = (vec![], vec![]);
    for expr in ending.outputs {
        let value = steps.expression(&expr.simplified(bounds), column);
        let mut cell = |value| {
            cells.push(value);
            cells.len() - 1
        };
        columns.push(if steps.bounds(value).nullable {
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

/// What's known about a key or an aggregate, which are numbered in this order.
fn bounds(query: &Query, table: &Table, number: usize) -> Bounds {
    let Some(aggregate) = number.checked_sub(query.keys.len()).map(|number| &query.aggregates[number]) else {
        return table.bounds(&query.keys[number]);
    };
    let of = |expr: &Expr, bounds: Bounds| Bounds { nullable: query.can_be_empty(expr, table), ..bounds };
    match aggregate {
        Aggregate::CountRows | Aggregate::Count(_) => table.count_bounds(),
        Aggregate::Sum(expr) => of(expr, Sum::of(expr, table).bounds(table).within(Bounds::ANY)),
        Aggregate::Average(expr) => of(expr, Bounds::ANY),
        Aggregate::Min(expr) | Aggregate::Max(expr) => of(expr, table.bounds(expr)),
    }
}

/// The keys and aggregates of a group. Each one is only calculated when it's needed, and then kept.
struct Groups<'a> {
    query: &'a Query<'a>,
    table: &'a Table<'a>,
    stored: &'a Stored,
    keys: Vec<Value>,
    aggregates: Vec<Option<Value>>,
}

impl<'a> Groups<'a> {
    fn new(steps: &mut Steps, query: &'a Query, table: &'a Table, stored: &'a Stored) -> Self {
        Groups { query, table, stored, keys: keys(steps, table, stored), aggregates: vec![None; query.aggregates.len()] }
    }

    fn column(&mut self, steps: &mut Steps, number: usize) -> Value {
        let Some(number) = number.checked_sub(self.keys.len()) else { return self.keys[number] };
        let Groups { query, table, stored, .. } = *self;
        *self.aggregates[number].get_or_insert_with(|| aggregated(steps, query, table, stored, &query.aggregates[number]))
    }
}

/// The values of the query's keys. All of them, because they may have to fail.
fn keys(steps: &mut Steps, table: &Table, stored: &Stored) -> Vec<Value> {
    let mut nulls = 0;
    let mut values = vec![];
    for (number, key) in stored.keys.iter().enumerate() {
        let bounds = table.bounds(key);
        let field = |out| Step::Field { out, field: stored.tagged as usize + number };
        values.push(if bounds.nullable {
            nulls += 1;
            let value = steps.add(field);
            let tag = steps.add(|out| Step::Field { out, field: 0 });
            steps.add_bounded(bounds, |out| Step::Untag { out, value, tag, bit: nulls })
        } else {
            steps.add_bounded(bounds, field)
        });
    }
    let bounds = |number: usize| table.bounds(&stored.keys[number]);
    let keys = stored.derived.iter().map(|key| steps.expression(&key.simplified(&bounds), &mut |_, number| values[number])).collect();
    steps.change_input();
    keys
}

fn aggregated(steps: &mut Steps, query: &Query, table: &Table, stored: &Stored, aggregate: &Aggregate) -> Value {
    let count = |steps: &mut Steps, expr: &Expr| stored.read(steps, &State::count(expr, table), table.count_bounds());
    let null_if_none = |steps: &mut Steps, value, count| {
        let bounds = Bounds { nullable: true, ..steps.bounds(value) };
        steps.add_bounded(bounds, |out| Step::NullIfNone { out, value, count })
    };
    match aggregate {
        Aggregate::CountRows => stored.read(steps, &State::Rows, table.count_bounds()),
        Aggregate::Count(expr) => count(steps, expr),
        Aggregate::Sum(expr) => {
            let value = match sum(steps, table, stored, expr) {
                (sum, None) => sum,
                (low, Some(high)) => steps.add(|out| Step::Whole { out, low, high }),
            };
            if !query.can_be_empty(expr, table) {
                return value;
            }
            let count = count(steps, expr);
            null_if_none(steps, value, count)
        }
        Aggregate::Average(expr) => {
            let scale = if let Type::Decimal { scale, .. } = expr.ty { scale } else { 0 };
            let (low, high) = sum(steps, table, stored, expr);
            let count = count(steps, expr);
            let value = steps.add(|out| Step::Average { out, low, high, count, scale });
            if query.can_be_empty(expr, table) { null_if_none(steps, value, count) } else { value }
        }
        Aggregate::Min(expr) | Aggregate::Max(expr) => {
            let (largest, bounds) = (matches!(aggregate, Aggregate::Max(_)), table.bounds(expr));
            let Extreme { start, is_beyond, .. } = Extreme::new(bounds, largest);
            let distance = stored.read(steps, &State::Extreme { value: expr.clone(), largest }, Bounds::ANY);
            let start = steps.constant(start, Type::Int64);
            let op = if largest { Arithmetic::Add } else { Arithmetic::Subtract };
            let value = |out| Step::Arithmetic { out, op, left: start, right: distance, check: None };
            if !query.can_be_empty(expr, table) {
                return steps.add_bounded(Bounds { nullable: false, ..bounds }, value);
            }
            let value = steps.add(value);
            let count = if is_beyond { distance } else { count(steps, expr) };
            steps.add_bounded(Bounds { nullable: true, ..bounds }, |out| Step::NullIfNone { out, value, count })
        }
    }
}

/// The sum of an expression. If that may not fit in 64 bits, it has two halves, as in `Step::Whole`.
fn sum(steps: &mut Steps, table: &Table, stored: &Stored, expr: &Expr) -> (Value, Option<Value>) {
    let sum = Sum::of(expr, table);
    let Sum { factor, offset, .. } = sum;
    let state = |steps: &mut Steps, state: &State, bounds| stored.read(steps, state, bounds);
    let sum_bounds = table.sum_bounds(&sum.value).within(Bounds::ANY);
    let (low, high) = match &sum.states(table)[..] {
        [] => (steps.constant(0, Type::Int64), None),
        [whole] => (state(steps, whole, sum_bounds), None),
        [low, high] => (state(steps, low, Bounds::ANY), Some(state(steps, high, Bounds::ANY))),
        _ => unreachable!("a sum has one or two parts"),
    };
    if offset == 0 {
        return (if factor == 1 { low } else { calculate(steps, Arithmetic::Multiply, low, factor) }, high);
    }
    let count = stored.read(steps, &State::count(expr, table), table.count_bounds());
    if high.is_none() && sum.fits(table) {
        let product = if factor == 1 { low } else { calculate(steps, Arithmetic::Multiply, low, factor) };
        let offsets = calculate(steps, Arithmetic::Multiply, count, offset);
        return (add(steps, product, offsets), None);
    }
    let (low, high) = match high {
        Some(high) => (low, high),
        None => (steps.add(|out| Step::Low { out, value: low }), steps.add(|out| Step::High { out, value: low })),
    };
    // There are less than 2^31 rows, so both parts of the product fit, and so do the sums.
    let more_low = calculate(steps, Arithmetic::Multiply, count, offset & u32::MAX as i64);
    let more_high = calculate(steps, Arithmetic::Multiply, count, offset >> 32);
    (add(steps, low, more_low), Some(add(steps, high, more_high)))
}

fn calculate(steps: &mut Steps, op: Arithmetic, left: Value, constant: i64) -> Value {
    let right = steps.constant(constant, Type::Int64);
    unchecked(steps, op, left, right)
}

fn add(steps: &mut Steps, left: Value, right: Value) -> Value {
    unchecked(steps, Arithmetic::Add, left, right)
}

/// For numbers that fit, or that aren't supposed to have a sign.
fn unchecked(steps: &mut Steps, op: Arithmetic, left: Value, right: Value) -> Value {
    let exact: Exact = op.range(steps.bounds(left), steps.bounds(right));
    let bounds = if exact.fits(Bounds::ANY) { exact.within(Bounds::ANY) } else { Bounds::ANY };
    steps.add_bounded(bounds, |out| Step::Arithmetic { out, op, left, right, check: None })
}

impl Stored {
    /// Adds the step that reads a number, which must be kept.
    fn read(&self, steps: &mut Steps, state: &State, bounds: Bounds) -> Value {
        let field = self.field(state).unwrap_or_else(|| unreachable!("{state:?} is kept"));
        steps.add_bounded(bounds, |out| Step::Field { out, field })
    }
}
