//! Makes pipelines from a plan.

mod groups;
mod order;
mod output;
mod states;
mod steps;
mod totals;

use crate::{Aggregate, Bounds, Condition, Error, Expr, ExprKind, Kind, PipelineColumn, Pipelines, Plan, Result, Schema, SortKey, Step, Value};
pub use order::INFINITY;
pub use output::MOST_WORDS_TO_MOVE;
use steps::Steps;

/// In 64-bit numbers. That's as far from a pointer as instructions can load from.
const LARGEST_ROW: usize = 4095;

impl Pipelines {
    /// Only the bits in `hash_mask` are used of each hash. Anything but all of them is for tests.
    pub fn new(plan: &Plan, hash_mask: u32) -> Result<Pipelines> {
        let Plan::Project { input, columns: outputs } = plan else { unreachable!("the front end picks columns at the end") };
        let (offset, limit, input) = match &**input {
            Plan::Limit { input, offset, rows } => (*offset, *rows, &**input),
            input => (0, None, input),
        };
        let (sort, input) = match input {
            Plan::Sort { input, keys } => (&keys[..], &**input),
            input => (&[][..], input),
        };
        let ending = Ending { sort, offset, limit, outputs };
        // Of the groups, if there are any, or else of the table.
        let (last_filter, input) = filter(input);
        let (query, filter, input) = match input {
            Plan::Aggregate { input, keys, aggregates } => {
                let (filter, input) = filter(input);
                (Some(Query { keys, aggregates, having: last_filter }), filter, input)
            }
            input => (None, last_filter, input),
        };
        let Plan::Scan { schema } = input else { unreachable!("the front end starts with a table") };

        let mut table = Table { schema, filter, columns: vec![] };
        let kind = match query {
            None => Kind::Rows(Box::new(output::of_rows(&ending, &mut table))),
            Some(query) if query.keys.is_empty() => Kind::Totals(Box::new(totals::build(&query, &ending, &mut table))),
            Some(query) => Kind::Groups(Box::new(groups::build(&query, &ending, &mut table, hash_mask)?)),
        };
        let output = kind.output();
        if output.width.max(output.order.as_ref().map_or(0, |order| order.words)) > LARGEST_ROW {
            return Err(Error::Unsupported(format!("results with rows of more than {LARGEST_ROW} numbers")));
        }
        let enough = match &kind {
            Kind::Rows(output) if filter.is_none() && output.order.is_none() && !output.pipeline.can_fail() => {
                limit.map(|limit| limit.saturating_add(offset))
            }
            _ => None,
        };
        let conditions = filter.into_iter().filter_map(condition).collect();
        Ok(Pipelines { conditions, is_filtered: filter.is_some(), enough, columns: table.columns, kind })
    }
}

fn filter(plan: &Plan) -> (Option<&Expr>, &Plan) {
    match plan {
        Plan::Filter { input, predicate } => (Some(predicate), input),
        plan => (None, plan),
    }
}

/// The predicate in a form that the scan can use, if there is one.
fn condition(predicate: &Expr) -> Option<Condition> {
    let ExprKind::Compare { op, left, right } = &predicate.kind else { return None };
    match (&left.kind, &right.kind) {
        (&ExprKind::Column(column), &ExprKind::Constant(constant)) => Some(Condition { column, op: *op, constant }),
        (&ExprKind::Constant(constant), &ExprKind::Column(column)) => Some(Condition { column, op: op.swapped(), constant }),
        _ => None,
    }
}

/// The part of a query that's about groups. Without keys, all rows are one group.
struct Query<'a> {
    /// Of the table, like the inputs of the aggregates.
    keys: &'a [Expr],
    aggregates: &'a [Aggregate],
    /// Of the keys and aggregates, which are numbered in this order.
    having: Option<&'a Expr>,
}

/// What happens to the rows or groups that pass all filters.
struct Ending<'a> {
    sort: &'a [SortKey],
    offset: usize,
    limit: Option<usize>,
    outputs: &'a [Expr],
}

impl Ending<'_> {
    /// The columns that the result is made of, by number.
    fn columns(&self) -> Vec<usize> {
        let (mut steps, mut columns) = (Steps::default(), vec![]);
        for expr in self.outputs {
            steps.expression(expr, &mut |steps, field| {
                columns.push(field);
                steps.add(|out| Step::Field { out, field })
            });
        }
        columns
    }
}

/// What all loops over the table have in common.
struct Table<'a> {
    schema: &'a Schema,
    filter: Option<&'a Expr>,
    /// The ones that were needed so far.
    columns: Vec<PipelineColumn>,
}

impl Table<'_> {
    /// Adds the steps for an expression over the table's columns.
    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        steps.expression(expr, &mut |steps, number| self.column_value(steps, number))
    }

    fn column_value(&mut self, steps: &mut Steps, number: usize) -> Value {
        let column = self.column(number);
        steps.add(|out| Step::Column { out, column })
    }

    /// The position of a column in the batches.
    fn column(&mut self, number: usize) -> usize {
        self.columns.iter().position(|c| c.number == number).unwrap_or_else(|| {
            let column = &self.schema.columns[number];
            self.columns.push(PipelineColumn { number, ty: column.ty.stored(), nullable: column.nullable });
            self.columns.len() - 1
        })
    }

    fn filter(&mut self, steps: &mut Steps) {
        if let Some(filter) = self.filter {
            let passes = self.expression(steps, filter);
            steps.keep(passes);
        }
    }

    fn bounds(&self, expr: &Expr) -> Bounds {
        expr.bounds(&|number| self.schema.columns[number].bounds())
    }
}
