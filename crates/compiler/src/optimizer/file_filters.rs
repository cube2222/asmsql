//! Which files a statement needs, going by their names and folders. The filters about these can be anywhere: next to the table, around a subquery or a view, or in a join. So the
//! rules move them down to the tables, as before running a statement, but without knowing anything about what's in the tables.

use super::{FrontEnd, OptimizerOptions, Planner, Source, needs::NeedsOfTable};
use crate::{Error, Expr, Origin};
use std::ops::Range;

/// For each table, and for each time that something reads it, what has to be true for a file so that anything needs its rows. `columns` are the numbers of the columns that are the same
/// for all rows of a file.
pub fn filters_of_files(front_end: &FrontEnd, columns: &[Range<usize>], options: &OptimizerOptions) -> Result<Vec<Vec<Vec<Expr>>>, Error> {
    let mut planner = Planner::new(front_end, vec![Source::default(); columns.len()], options)?;
    if planner.program.is_only_first() {
        // Nobody knows yet what else reads them.
        return Ok(vec![vec![vec![]]; columns.len()]);
    }
    planner.optimize();
    let mut filters = vec![vec![]; columns.len()];
    for number in planner.order() {
        for NeedsOfTable { origin, conditions, .. } in planner.program.queries[number].plan.needs_of_tables(planner.conditions_of_tables(number)) {
            let Origin::Table(table) = origin else { continue };
            let is_about_file = |condition: &Expr| condition.column_numbers().iter().all(|column| columns[*table].contains(column));
            filters[*table].push(conditions.into_iter().filter(is_about_file).collect());
        }
    }
    Ok(filters)
}
