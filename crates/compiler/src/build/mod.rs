//! Makes pipelines from a plan.

mod groups;
mod output;
mod states;
mod steps;
mod totals;

use crate::{Aggregate, Bounds, Condition, Expr, ExprKind, Kind, PipelineColumn, Pipelines, Plan, Result, Schema, Step, Value};
use steps::Steps;

impl Pipelines {
    /// Only the bits in `hash_mask` are used of each hash. Anything but all of them is for tests.
    pub fn new(plan: &Plan, hash_mask: u32) -> Result<Pipelines> {
        let Plan::Project { input, columns: outputs } = plan else { unreachable!("the front end picks columns at the end") };
        let (having, input) = filter(input);
        let Plan::Aggregate { input, keys, aggregates } = input else { unreachable!("the front end only makes aggregates") };
        let (filter, input) = filter(input);
        let Plan::Scan { schema } = input else { unreachable!("aggregates are of a table") };

        let mut table = Table { schema, filter, columns: vec![] };
        let query = Query { keys, aggregates, having, outputs };
        let kind = if keys.is_empty() {
            Kind::Totals(Box::new(totals::build(&query, &mut table)))
        } else {
            Kind::Groups(Box::new(groups::build(&query, &mut table, hash_mask)?))
        };
        Ok(Pipelines { conditions: filter.into_iter().filter_map(condition).collect(), columns: table.columns, kind })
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
    outputs: &'a [Expr],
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
        steps.expression(expr, &mut |steps, number| {
            let column = self.column(number);
            steps.add(|out| Step::Column { out, column })
        })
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
