//! A recursion whose second part only filters and calculates, as a single loop. That's the case for series of numbers or dates:
//!
//! ```text
//! SELECT 1, 1 UNION ALL SELECT n + 1, n * n FROM r WHERE n < 100
//!
//!               read        write
//!                ↓            ↓
//! rows: [ 1, 1 | 2, 1 | 3, 4 |      ]     the loop reads one row, and adds the one that's made from it at the end, until it gets there
//! ```
//!
//! So nothing has to happen between two rounds, not even returning to whoever called it.

use super::{filter, steps::Steps};
use crate::{Bounds, Column, Expr, ExprKind, Facts, Field, FieldType, Input, Layout, Merge, OutputColumn, Pipeline, Plan, Step};

#[derive(Debug)]
pub struct Series {
    /// Its input are rows, and its output starts right after them. The number of rows is how many of them there's room for.
    pub pipeline: Pipeline,
    /// Where the columns are in a row, whose numbers have 64 bits each.
    pub columns: Vec<OutputColumn>,
}

impl Series {
    /// The plan is the second part, over the last round. `columns` are the numbers of the columns that there are, and `first` is what's known about the rows
    /// that it starts with. `None` if this needs more than numbers that are never null.
    pub fn new(plan: &Plan, columns: &[usize], first: &Facts) -> Option<Series> {
        let (Plan::Project { columns: outputs, .. }, Plan::Scan { facts, .. }) = (plan, plan.source()) else { return None };
        if !plan.is_about_table() || outputs.len() != columns.len() {
            return None;
        }
        // Later rounds can have any values, but if none of the first ones is null and none becomes null, there's never one.
        let any = |column: &Column| Column::any(column.ty, false);
        let facts = Facts { columns: facts.columns.iter().map(any).collect(), ..facts.clone() };
        let is_simple = |expr: &&Expr| expr.inputs().iter().all(|input| matches!(input.kind, ExprKind::Column(_)) && !input.ty.is_text()) && !expr.ty.is_text();
        let filter = plan.table_filter();
        if columns.iter().any(|column| first.of(*column).nullable) || !outputs.iter().chain(filter).all(|expr| is_simple(&expr)) {
            return None;
        }
        let filter = filter.map_or_else(Default::default, |filter| filter::conjuncts(filter, &|number| facts.of(number))).concat();
        let bounds = filter::narrow(&filter, facts.all_bounds());
        let outputs: Vec<(Expr, Bounds)> = outputs.iter().map(|output| output.simplified_with_bounds(&|number| bounds[number])).collect();
        if outputs.iter().any(|(_, bounds)| bounds.nullable) {
            return None;
        }

        let mut steps = Steps::default();
        let field = |steps: &mut Steps, column: &Expr, bounds: Bounds| {
            let position = columns.binary_search(&column.column_number()).expect("it's one of them");
            steps.add_bounded(bounds, |out| Step::Field { out, field: position })
        };
        for condition in &filter {
            steps.keep(condition, &mut |steps, column| field(steps, column, facts.of(column.column_number())));
        }
        steps.assume(&|number| bounds[number]);
        let cells = outputs.iter().map(|(output, _)| steps.expression(output, &mut |steps, column| field(steps, column, bounds[column.column_number()]))).collect();
        steps.push(Step::Output { cells });
        let fields = (0..columns.len()).map(|number| Field { offset: number * 8, ty: FieldType::Int64, merge: Merge::Same }).collect();
        let layout = Layout { fields, keys: columns.len(), texts: vec![], marker: 0, size: columns.len() * 8 };
        let places = columns.iter().enumerate().map(|(value, column)| OutputColumn { ty: facts.columns[*column].ty, value, present: None }).collect();
        Some(Series { pipeline: Pipeline { layout, loops: vec![steps.build(Input::Queue)], ..Pipeline::default() }, columns: places })
    }
}
