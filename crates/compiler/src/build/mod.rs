//! Makes pipelines from a plan.

mod filter;
mod groups;
mod order;
mod output;
mod states;
mod steps;
mod totals;

use crate::{Aggregate, Bounds, ColumnType, Condition, Error, Expr, Kind, PipelineColumn, Pipelines, Plan, Result, Schema, SortKey, Step, Value};
pub use output::MOST_WORDS_TO_MOVE;
use std::collections::BTreeSet;
use steps::Steps;

/// In 64-bit numbers. That's as far from a pointer as instructions can load from.
const LARGEST_ROW: usize = 4095;

/// All of them have to fit into a stack frame.
const MOST_SORT_KEYS: usize = 1000;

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
        if sort.len() > MOST_SORT_KEYS {
            return Err(Error::Unsupported(format!("sorting by more than {MOST_SORT_KEYS} keys")));
        }
        let ending = Ending { sort, offset, limit, outputs };
        // Of the groups, if there are any, or else of the table.
        let (last_filter, input) = below_filter(input);
        let (query, filter, input) = match input {
            Plan::Aggregate { input, keys, aggregates } => {
                let (filter, input) = below_filter(input);
                (Some(Query { keys, aggregates, having: last_filter }), filter, input)
            }
            input => (None, last_filter, input),
        };
        let Plan::Scan { schema } = input else { unreachable!("the front end starts with a table") };

        let mut table = Table::new(schema, filter);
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
            Kind::Rows(output) if table.filter.is_empty() && output.order.is_none() && !output.pipeline.can_fail() => {
                limit.map(|limit| limit.saturating_add(offset))
            }
            _ => None,
        };
        Ok(Pipelines { conditions: table.conditions, is_filtered: !table.filter.is_empty(), enough, columns: table.columns, kind })
    }
}

fn below_filter(plan: &Plan) -> (Option<&Expr>, &Plan) {
    match plan {
        Plan::Filter { input, predicate } => (Some(predicate), input),
        plan => (None, plan),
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

/// The columns that are needed for expressions, by number.
fn columns<'a>(exprs: impl IntoIterator<Item = &'a Expr>, bounds: &dyn Fn(usize) -> Bounds) -> BTreeSet<usize> {
    exprs.into_iter().flat_map(|expr| expr.simplified(bounds).column_numbers()).collect()
}

impl Query<'_> {
    /// Whether a group can have no values at all.
    fn can_be_empty(&self, expr: &Expr, table: &Table) -> bool {
        self.keys.is_empty() || table.bounds(expr).nullable
    }
}

/// What all loops over the table have in common.
struct Table<'a> {
    schema: &'a Schema,
    /// All of these have to be true.
    filter: Vec<Expr>,
    conditions: Vec<Condition>,
    /// What's known about each column in the rows that pass the filter.
    bounds: Vec<Bounds>,
    /// The ones that were needed so far.
    columns: Vec<PipelineColumn>,
}

impl Table<'_> {
    fn new<'a>(schema: &'a Schema, filter: Option<&Expr>) -> Table<'a> {
        let before = |number: usize| schema.columns[number].bounds();
        let filter = filter.map_or(vec![], |filter| filter::conjuncts(filter, &before));
        let conditions = filter::conditions(&filter, &before);
        let bounds = filter::narrow(&filter, schema.columns.iter().map(|column| column.bounds()).collect());
        Table { schema, filter, conditions, bounds, columns: vec![] }
    }

    /// Adds the steps for an expression over the table's columns, in rows that pass the filter.
    fn expression(&mut self, steps: &mut Steps, expr: &Expr) -> Value {
        let expr = expr.simplified(&|number| self.bounds[number]);
        steps.expression(&expr, &mut |steps, number| self.passing_column(steps, number))
    }

    /// Adds the step for a column in rows that pass the filter.
    fn passing_column(&mut self, steps: &mut Steps, number: usize) -> Value {
        self.column(steps, number, self.bounds[number])
    }

    fn column(&mut self, steps: &mut Steps, number: usize, bounds: Bounds) -> Value {
        let column = self.columns.iter().position(|c| c.number == number).unwrap_or_else(|| {
            let column = &self.schema.columns[number];
            self.columns.push(PipelineColumn { number, ty: column.ty.stored(), nullable: column.nullable });
            self.columns.len() - 1
        });
        steps.add_bounded(bounds, |out| Step::Column { out, column })
    }

    fn filter(&mut self, steps: &mut Steps) {
        for predicate in self.filter.clone() {
            steps.keep(&predicate, &mut |steps, number| self.column(steps, number, self.schema.columns[number].bounds()));
        }
        for (number, bounds) in self.bounds.iter().enumerate() {
            steps.assume(&Expr::column(number, self.schema.columns[number].ty), *bounds);
        }
    }

    fn bounds(&self, expr: &Expr) -> Bounds {
        expr.bounds(&|number| self.bounds[number])
    }

    fn can_fail(&self, expr: &Expr) -> bool {
        expr.can_fail(&|number| self.bounds[number])
    }

    /// How values are stored for each group.
    fn stored(&self, expr: &Expr) -> ColumnType {
        if self.bounds(expr).is_narrow() { ColumnType::Int32 } else { ColumnType::Int64 }
    }
}
