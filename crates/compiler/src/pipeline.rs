//! Pipelines as lists of loops, as plain data, and how they are made from a plan.

use crate::{Aggregate, ColumnType, Comparison, Condition, Error, Expr, Plan, Result, Schema};
use std::fmt;

/// What happens to each batch of rows.
#[derive(Debug)]
pub struct Pipeline {
    /// The columns to read, which steps refer to by position.
    pub columns: Vec<PipelineColumn>,
    /// Rows only matter if all of these are true. The loops check that as well, but the scan can use
    /// them to skip parts of the table.
    pub conditions: Vec<Condition>,
    pub loops: Vec<Loop>,
    /// The size of a worker's state. Every slot is a signed 64-bit integer that starts at 0. Two
    /// states are merged by adding up their slots.
    pub slots: usize,
    /// How to get the query's results from the state.
    pub outputs: Vec<Output>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PipelineColumn {
    /// Its number in the table.
    pub number: usize,
    pub ty: ColumnType,
    pub nullable: bool,
}

/// Runs its steps, in order, for all rows of the batch. It handles several rows at once.
#[derive(Debug)]
pub struct Loop {
    pub steps: Vec<Step>,
}

/// A value that exists during one iteration of a loop, for each of its rows. It may be null.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Value(pub usize);

#[derive(Clone, Copy, Debug)]
pub enum Step {
    /// Reads a column at the current rows.
    Column { out: Value, column: usize },
    Constant { out: Value, value: i64, ty: ColumnType },
    /// Null if either side is.
    Compare { out: Value, op: Comparison, left: Value, right: Value },
    /// From here on, only the rows are active for which this is true. Not if it's null.
    Keep(Value),
    /// Counts the active rows.
    CountRows { slot: usize },
    /// Counts the active rows where the value isn't null.
    CountValues { value: Value, slot: usize },
    /// Adds up the active values that aren't null. For 64-bit ones, `high` is the sum of their high
    /// halves, and `low` that of their low halves without a sign, so neither can overflow.
    Sum { value: Value, low: usize, high: Option<usize> },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Output {
    Count { slot: usize },
    /// Null if no values were counted.
    Sum { low: usize, high: Option<usize>, count: usize },
}

impl Output {
    /// The final value, from a state that was added up without overflowing.
    pub fn value(&self, totals: &[i128]) -> Result<Option<i64>> {
        match *self {
            Output::Count { slot } => Ok(Some(totals[slot] as i64)),
            Output::Sum { count, .. } if totals[count] == 0 => Ok(None),
            Output::Sum { low, high, .. } => {
                let sum = totals[low] + high.map_or(0, |high| totals[high] << 32);
                sum.try_into().map(Some).map_err(|_| Error::SumOverflow)
            }
        }
    }
}

impl Pipeline {
    pub fn new(plan: &Plan) -> Pipeline {
        let Plan::Aggregate { input, aggregates } = plan else { unreachable!("the front end only makes aggregates") };
        let schema = input.schema();
        let mut builder =
            Builder { schema, columns: vec![], conditions: vec![], steps: vec![], values: vec![], next: 0, slots: 0 };
        builder.produce(input);
        let mut outputs: Vec<Output> = vec![];
        for (i, aggregate) in aggregates.iter().enumerate() {
            let same = aggregates[..i].iter().position(|a| a == aggregate);
            let output = same.map(|same| outputs[same]).unwrap_or_else(|| builder.aggregate(aggregate));
            outputs.push(output);
        }
        let Builder { columns, conditions, steps, slots, .. } = builder;
        Pipeline { columns, conditions, loops: vec![Loop { steps }], slots, outputs }
    }
}

impl Plan {
    /// The columns of the table that's scanned.
    fn schema(&self) -> &Schema {
        match self {
            Plan::Scan { schema } => schema,
            Plan::Filter { input, .. } | Plan::Aggregate { input, .. } => input.schema(),
        }
    }
}

struct Builder<'a> {
    schema: &'a Schema,
    columns: Vec<PipelineColumn>,
    conditions: Vec<Condition>,
    steps: Vec<Step>,
    /// For each column that has been read, the value.
    values: Vec<Value>,
    next: usize,
    slots: usize,
}

impl Builder<'_> {
    fn value(&mut self) -> Value {
        self.next += 1;
        Value(self.next - 1)
    }

    fn slot(&mut self) -> usize {
        self.slots += 1;
        self.slots - 1
    }

    /// Adds the steps that make the plan's rows active.
    fn produce(&mut self, plan: &Plan) {
        match plan {
            Plan::Scan { .. } => {}
            Plan::Filter { input, predicate } => {
                self.produce(input);
                if let Expr::Compare { op, left, right } = predicate
                    && let (&Expr::Column(column), &Expr::Constant(constant)) = (&**left, &**right)
                {
                    self.conditions.push(Condition { column, op: *op, constant });
                }
                let predicate = self.expression(predicate);
                self.steps.push(Step::Keep(predicate));
            }
            Plan::Aggregate { .. } => unreachable!("aggregates are only at the top"),
        }
    }

    /// Columns are read when they are first needed.
    fn column(&mut self, number: usize) -> (Value, PipelineColumn) {
        let column = self.columns.iter().position(|c| c.number == number).unwrap_or_else(|| {
            let column = &self.schema.columns[number];
            self.columns.push(PipelineColumn { number, ty: column.ty, nullable: column.nullable });
            let out = self.value();
            self.values.push(out);
            self.steps.push(Step::Column { out, column: self.columns.len() - 1 });
            self.columns.len() - 1
        });
        (self.values[column], self.columns[column])
    }

    fn ty(&self, expr: &Expr) -> Option<ColumnType> {
        match expr {
            Expr::Column(number) => Some(self.schema.columns[*number].ty),
            Expr::Constant(_) | Expr::Compare { .. } => None,
        }
    }

    fn expression(&mut self, expr: &Expr) -> Value {
        match expr {
            Expr::Column(number) => self.column(*number).0,
            Expr::Constant(_) => unreachable!("constants get their type from what they're compared with"),
            Expr::Compare { op, left, right } => {
                let ty = self.ty(left).or(self.ty(right)).expect("one side is a column");
                let mut side = |expr: &Expr| match *expr {
                    Expr::Constant(value) => {
                        let out = self.value();
                        self.steps.push(Step::Constant { out, value, ty });
                        out
                    }
                    _ => self.expression(expr),
                };
                let (left, right) = (side(left), side(right));
                let out = self.value();
                self.steps.push(Step::Compare { out, op: *op, left, right });
                out
            }
        }
    }

    fn aggregate(&mut self, aggregate: &Aggregate) -> Output {
        match *aggregate {
            Aggregate::CountRows => Output::Count { slot: self.count_rows() },
            Aggregate::Sum(number) => {
                let (value, column) = self.column(number);
                let count = if column.nullable {
                    let slot = self.slot();
                    self.steps.push(Step::CountValues { value, slot });
                    slot
                } else {
                    self.count_rows()
                };
                let low = self.slot();
                let high = (column.ty == ColumnType::Int64).then(|| self.slot());
                self.steps.push(Step::Sum { value, low, high });
                Output::Sum { low, high, count }
            }
        }
    }

    /// All aggregates see the same rows, so they are only counted once.
    fn count_rows(&mut self) -> usize {
        let known = self.steps.iter().find_map(|s| if let Step::CountRows { slot } = s { Some(*slot) } else { None });
        known.unwrap_or_else(|| {
            let slot = self.slot();
            self.steps.push(Step::CountRows { slot });
            slot
        })
    }
}

// ---- Printing ----

impl fmt::Display for Pipeline {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for l in &self.loops {
            writeln!(f, "loop over batch")?;
            l.steps.iter().try_for_each(|step| writeln!(f, "  {step}"))?;
        }
        Ok(())
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "%{}", self.0)
    }
}

impl fmt::Display for Step {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Step::Column { out, column } => write!(f, "{out} = column {column}"),
            Step::Constant { out, value, ty } => write!(f, "{out} = {value} as {ty:?}"),
            Step::Compare { out, op, left, right } => write!(f, "{out} = {left} {op:?} {right}"),
            Step::Keep(value) => write!(f, "keep {value}"),
            Step::CountRows { slot } => write!(f, "slot {slot} += 1"),
            Step::CountValues { value, slot } => write!(f, "slot {slot} += 1 if {value} is not null"),
            Step::Sum { value, low, high: None } => write!(f, "slot {low} += {value}"),
            Step::Sum { value, low, high: Some(high) } => write!(f, "slots {low} and {high} += halves of {value}"),
        }
    }
}
