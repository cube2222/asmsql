//! Makes pipelines from a plan.

use crate::{
    Aggregate, Cell, ColumnType, Condition, Error, Expr, Field, FieldType, Grouping, Input, Kind, Layout, Loop, Output, Pipeline,
    PipelineColumn, Pipelines, Plan, Result, Schema, Step, Totals, Value,
};
use std::collections::HashMap;

impl Pipelines {
    /// Only the bits in `hash_mask` are used of each hash. Anything but all of them is for tests.
    pub fn new(plan: &Plan, hash_mask: u32) -> Result<Pipelines> {
        let Plan::Project { input, columns: outputs } = plan else { unreachable!("the front end picks columns at the end") };
        let (having, input) = match &**input {
            Plan::Filter { input, predicate } => (Some(predicate), input),
            _ => (None, input),
        };
        let Plan::Aggregate { input, keys, aggregates } = &**input else { unreachable!("the front end only makes aggregates") };
        let (filter, input) = match &**input {
            Plan::Filter { input, predicate } => (Some(predicate), &**input),
            input => (None, input),
        };
        let Plan::Scan { schema } = input else { unreachable!("aggregates are of a table") };

        let mut conditions = vec![];
        if let Some(Expr::Compare { op, left, right }) = filter
            && let (&Expr::Column(column), &Expr::Constant(constant)) = (&**left, &**right)
        {
            conditions.push(Condition { column, op: *op, constant });
        }
        let mut builder = Builder { schema, filter, columns: vec![] };
        let kind = if keys.is_empty() {
            assert!(having.is_none(), "the front end only filters groups");
            Kind::Totals(builder.totals(aggregates, outputs))
        } else {
            let mut builder = GroupBuilder::new(&mut builder, keys, aggregates, hash_mask)?;
            Kind::Groups(Box::new(builder.grouping(having, outputs)))
        };
        Ok(Pipelines { columns: builder.columns, conditions, kind })
    }
}

/// The steps of a loop.
#[derive(Default)]
struct Steps {
    steps: Vec<Step>,
    next: usize,
    /// The values of columns that have been read.
    columns: HashMap<usize, Value>,
}

impl Steps {
    fn add(&mut self, step: impl FnOnce(Value) -> Step) -> Value {
        let out = Value(self.next);
        self.next += 1;
        self.steps.push(step(out));
        out
    }

    fn build(self, input: Input) -> Loop {
        Loop { input, steps: self.steps }
    }

    /// Keeps the rows where a comparison holds. `column` adds the steps to get a column.
    fn keep(&mut self, predicate: &Expr, mut column: impl FnMut(&mut Self, usize) -> (Value, ColumnType)) {
        let Expr::Compare { op, left, right } = predicate else { unreachable!("predicates are comparisons") };
        let mut known = [left, right].map(|side| if let Expr::Column(number) = **side { Some(column(self, number)) } else { None });
        let ty = known.iter().flatten().next().expect("one side is a column").1;
        for (known, side) in known.iter_mut().zip([left, right]) {
            if let Expr::Constant(value) = **side {
                *known = Some((self.add(|out| Step::Constant { out, value, ty }), ty));
            }
        }
        let [Some((left, _)), Some((right, _))] = known else { unreachable!("comparisons aren't nested") };
        let holds = self.add(|out| Step::Compare { out, op: *op, left, right });
        self.steps.push(Step::Keep(holds));
    }
}

/// What all loops over the table have in common.
struct Builder<'a> {
    schema: &'a Schema,
    filter: Option<&'a Expr>,
    columns: Vec<PipelineColumn>,
}

impl Builder<'_> {
    /// Adds the step that reads a column when it's first needed.
    fn column(&mut self, steps: &mut Steps, number: usize) -> Value {
        if let Some(value) = steps.columns.get(&number) {
            return *value;
        }
        let known = self.columns.iter().position(|c| c.number == number);
        let column = known.unwrap_or_else(|| {
            let column = &self.schema.columns[number];
            self.columns.push(PipelineColumn { number, ty: column.ty, nullable: column.nullable });
            self.columns.len() - 1
        });
        let value = steps.add(|out| Step::Column { out, column });
        steps.columns.insert(number, value);
        value
    }

    fn filter(&mut self, steps: &mut Steps) {
        if let Some(filter) = self.filter {
            steps.keep(filter, |steps, number| (self.column(steps, number), self.schema.columns[number].ty));
        }
    }

    fn totals(&mut self, aggregates: &[Aggregate], outputs: &[usize]) -> Totals {
        let mut steps = Steps::default();
        self.filter(&mut steps);
        let mut slots = 0;
        let mut slot = || {
            slots += 1;
            slots - 1
        };
        // All aggregates see the same rows, so they are only counted once.
        let mut rows = None;
        let mut count_rows = |steps: &mut Steps, slot: &mut dyn FnMut() -> usize| {
            *rows.get_or_insert_with(|| {
                let slot = slot();
                steps.steps.push(Step::CountRows { slot });
                slot
            })
        };
        let mut all = vec![];
        for aggregate in aggregates {
            all.push(match *aggregate {
                Aggregate::CountRows => Output::Count { slot: count_rows(&mut steps, &mut slot) },
                Aggregate::Sum(number) => {
                    let value = self.column(&mut steps, number);
                    let column = &self.schema.columns[number];
                    let count = if column.nullable {
                        let slot = slot();
                        steps.steps.push(Step::CountValues { value, slot });
                        slot
                    } else {
                        count_rows(&mut steps, &mut slot)
                    };
                    let low = slot();
                    let high = (column.ty == ColumnType::Int64).then(&mut slot);
                    steps.steps.push(Step::Sum { value, low, high });
                    Output::Sum { low, high, count }
                }
            });
        }
        let loops = vec![steps.build(Input::Batch)];
        let pipeline = Pipeline { columns: self.columns.clone(), layout: Layout::default(), loops };
        Totals { pipeline, slots, outputs: outputs.iter().map(|&o| all[o]).collect() }
    }
}

/// What a group keeps track of. All of it can simply be added up to merge two parts of a group.
#[derive(Clone, Copy, PartialEq)]
enum State {
    Rows,
    /// How many values of a column aren't null.
    Values(usize),
    Sum(usize),
    /// The sum of the low and high halves of a column's values, if their sum might not fit in 64 bits.
    Low(usize),
    High(usize),
}

struct GroupBuilder<'a, 'b> {
    table: &'a mut Builder<'b>,
    keys: &'a [usize],
    aggregates: &'a [Aggregate],
    /// Whether the first field is a tag that says which keys are null.
    tagged: bool,
    states: Vec<State>,
    layout: Layout,
    hash_mask: u32,
}

impl<'a, 'b> GroupBuilder<'a, 'b> {
    fn new(table: &'a mut Builder<'b>, keys: &'a [usize], aggregates: &'a [Aggregate], hash_mask: u32) -> Result<Self> {
        let Schema { rows, columns, .. } = table.schema;
        let small = *rows <= u32::MAX as usize;
        let mut states = vec![];
        let mut add = |state| {
            if !states.contains(&state) {
                states.push(state);
            }
        };
        for aggregate in aggregates {
            match *aggregate {
                Aggregate::CountRows => add(State::Rows),
                Aggregate::Sum(number) => {
                    let column = &columns[number];
                    if column.nullable {
                        add(State::Values(number));
                    }
                    let fits = |value: i64| i64::try_from(value as i128 * *rows as i128).is_ok();
                    if fits(column.min) && fits(column.max) {
                        add(State::Sum(number));
                    } else if small {
                        add(State::Low(number));
                        add(State::High(number));
                    } else {
                        let what = format!("grouping more than 2^32 rows, if `sum({})` might not fit in 64 bits", column.name);
                        return Err(Error::Unsupported(what));
                    }
                }
            }
        }

        let nullable = keys.iter().filter(|k| columns[**k].nullable).count();
        if nullable > 31 {
            return Err(Error::Unsupported("grouping by more than 31 columns that can be null".into()));
        }
        let rows_at = states.iter().position(|s| *s == State::Rows);
        let tagged = nullable > 0 || rows_at.is_none();
        let mut types = vec![];
        types.extend(tagged.then_some(FieldType::Unsigned32));
        types.extend(keys.iter().map(|k| FieldType::from(columns[*k].ty)));
        let keys_end = types.len();
        types.extend(states.iter().map(|state| match state {
            State::Rows | State::Values(_) if small => FieldType::Unsigned32,
            _ => FieldType::Int64,
        }));
        // The large ones go first, so that there are no gaps.
        let mut fields: Vec<Field> = types.into_iter().map(|ty| Field { offset: 0, ty }).collect();
        let mut end = 0;
        for width in [8, 4] {
            for field in fields.iter_mut().filter(|f| f.ty.width() == width) {
                field.offset = end;
                end += width;
            }
        }
        let size = end.next_multiple_of(fields.iter().map(|f| f.ty.width()).max().unwrap());
        let marker = if tagged { 0 } else { keys_end + rows_at.unwrap() };
        let layout = Layout { fields, keys: keys_end, marker, size };
        Ok(GroupBuilder { table, keys, aggregates, tagged, states, layout, hash_mask })
    }

    fn hash(&self, steps: &mut Steps, keys: &[Value]) -> Value {
        let types = self.keys.iter().map(|&k| self.table.schema.columns[k].ty);
        let of = keys.iter().copied().zip(types).collect();
        steps.add(|out| Step::Hash { out, of, mask: self.hash_mask })
    }

    /// The loop that filters the table and calculates hashes.
    fn hashes(&mut self) -> Loop {
        let mut steps = Steps::default();
        self.table.filter(&mut steps);
        let keys: Vec<Value> = self.keys.iter().map(|&k| self.table.column(&mut steps, k)).collect();
        let hash = self.hash(&mut steps, &keys);
        steps.steps.push(Step::Buffer { hash });
        steps.build(Input::Batch)
    }

    /// The key fields of the group that a row of the table belongs to.
    fn key_of_row(&mut self, steps: &mut Steps) -> Vec<Value> {
        let columns: Vec<Value> = self.keys.iter().map(|&k| self.table.column(steps, k)).collect();
        let nullable: Vec<bool> = self.keys.iter().map(|&k| self.table.schema.columns[k].nullable).collect();
        let mut fields = vec![];
        if self.tagged {
            let of = columns.iter().zip(&nullable).filter(|(_, nullable)| **nullable).map(|(c, _)| *c).collect();
            fields.push(steps.add(|out| Step::Tag { out, of }));
        }
        for (value, nullable) in columns.into_iter().zip(nullable) {
            fields.push(if nullable { steps.add(|out| Step::OrZero { out, value }) } else { value });
        }
        fields
    }

    /// The state of a group that only has the current row of the table.
    fn state_of_row(&mut self, steps: &mut Steps, state: State) -> Value {
        let number = match state {
            State::Rows => return steps.add(|out| Step::Constant { out, value: 1, ty: ColumnType::Int64 }),
            State::Values(number) | State::Sum(number) | State::Low(number) | State::High(number) => number,
        };
        let mut value = self.table.column(steps, number);
        if let State::Values(_) = state {
            return steps.add(|out| Step::Present { out, value });
        }
        if self.table.schema.columns[number].nullable {
            value = steps.add(|out| Step::OrZero { out, value });
        }
        match state {
            State::Low(_) => steps.add(|out| Step::Low { out, value }),
            State::High(_) => steps.add(|out| Step::High { out, value }),
            _ => value,
        }
    }

    fn grouping(&mut self, having: Option<&Expr>, outputs: &[usize]) -> Grouping {
        let rows = Input::Buffer { filtered: self.table.filter.is_some() };
        let field = |steps: &mut Steps, field| steps.add(|out| Step::Field { out, field });
        let (keys, all) = (self.layout.keys, self.layout.fields.len());

        let [aggregate, aggregate_new] = [false, true].map(|often_new| {
            let mut steps = Steps::default();
            let hash = steps.add(Step::BufferedHash);
            let key = self.key_of_row(&mut steps);
            steps.steps.push(Step::FindGroup { hash, keys: key, often_new });
            for (i, state) in self.states.clone().into_iter().enumerate() {
                let value = self.state_of_row(&mut steps, state);
                steps.steps.push(Step::Add { field: keys + i, value });
            }
            vec![self.hashes(), steps.build(rows)]
        });

        let mut steps = Steps::default();
        let hash = steps.add(Step::BufferedHash);
        let mut fields = self.key_of_row(&mut steps);
        for state in self.states.clone() {
            fields.push(self.state_of_row(&mut steps, state));
        }
        steps.steps.push(Step::Push { hash, fields });
        let partition_rows = vec![self.hashes(), steps.build(rows)];

        let mut steps = Steps::default();
        let fields: Vec<Value> = (0..all).map(|f| field(&mut steps, f)).collect();
        let hash = self.hash(&mut steps, &fields[self.tagged as usize..keys]);
        steps.steps.push(Step::Push { hash, fields });
        let partition_groups = vec![steps.build(Input::Groups)];

        let mut steps = Steps::default();
        let key: Vec<Value> = (0..keys).map(|f| field(&mut steps, f)).collect();
        let hash = self.hash(&mut steps, &key[self.tagged as usize..]);
        steps.steps.push(Step::KeepPartition { hash });
        steps.steps.push(Step::FindGroup { hash, keys: key, often_new: false });
        for f in keys..all {
            let value = field(&mut steps, f);
            steps.steps.push(Step::Add { field: f, value });
        }
        let merge = vec![steps.build(Input::Groups)];

        let (result, outputs, cells) = self.result(having, outputs);
        let pipeline = |loops| Pipeline { columns: self.table.columns.clone(), layout: self.layout.clone(), loops };
        Grouping {
            aggregate: pipeline(aggregate),
            aggregate_new: pipeline(aggregate_new),
            partition_rows: pipeline(partition_rows),
            partition_groups: pipeline(partition_groups),
            merge: pipeline(merge),
            result: pipeline(vec![result]),
            outputs,
            cells,
        }
    }

    fn result(&self, having: Option<&Expr>, outputs: &[usize]) -> (Loop, Vec<Cell>, usize) {
        let mut steps = Steps::default();
        // Before filtering, because a sum that doesn't fit is an error for every group.
        let columns: Vec<(Value, bool)> = (0..self.keys.len() + self.aggregates.len()).map(|n| self.output(&mut steps, n)).collect();
        if let Some(having) = having {
            let ty = |n: usize| self.keys.get(n).map_or(ColumnType::Int64, |&k| self.table.schema.columns[k].ty);
            steps.keep(having, |_, n| (columns[n].0, ty(n)));
        }
        let (mut cells, mut places) = (vec![], vec![]);
        for &(value, nullable) in outputs.iter().map(|&n| &columns[n]) {
            let mut cell = |value| {
                cells.push(value);
                cells.len() - 1
            };
            places.push(if nullable {
                let whole = cell(steps.add(|out| Step::OrZero { out, value }));
                Cell { value: whole, present: Some(cell(steps.add(|out| Step::Present { out, value }))) }
            } else {
                Cell { value: cell(value), present: None }
            });
        }
        let size = cells.len();
        steps.steps.push(Step::Output { cells });
        (steps.build(Input::Groups), places, size)
    }

    /// The value of a key or an aggregate, by its number in the output of `Plan::Aggregate`, and
    /// whether it can be null.
    fn output(&self, steps: &mut Steps, number: usize) -> (Value, bool) {
        let nullable = |column: usize| self.table.schema.columns[column].nullable;
        if number < self.keys.len() {
            let value = steps.add(|out| Step::Field { out, field: self.tagged as usize + number });
            if !nullable(self.keys[number]) {
                return (value, false);
            }
            let tag = steps.add(|out| Step::Field { out, field: 0 });
            let bit = 1 + self.keys[..number].iter().filter(|k| nullable(**k)).count();
            return (steps.add(|out| Step::Untag { out, value, tag, bit }), true);
        }
        let state = |steps: &mut Steps, state: State| {
            let at = self.states.iter().position(|s| *s == state)?;
            Some(steps.add(|out| Step::Field { out, field: self.layout.keys + at }))
        };
        match self.aggregates[number - self.keys.len()] {
            Aggregate::CountRows => (state(steps, State::Rows).unwrap(), false),
            Aggregate::Sum(column) => {
                let sum = state(steps, State::Sum(column)).unwrap_or_else(|| {
                    let [low, high] = [State::Low(column), State::High(column)].map(|half| state(steps, half).unwrap());
                    steps.add(|out| Step::Whole { out, low, high })
                });
                match state(steps, State::Values(column)) {
                    Some(count) => (steps.add(|out| Step::NullIfNone { out, value: sum, count }), true),
                    None => (sum, false),
                }
            }
        }
    }
}
