//! Which files a statement needs, going by their names. The filters about these can be anywhere: next to the table, around a subquery or a view, or in a join. So the
//! rules move them down to the tables, as before running a statement, but without knowing anything about what's in the tables.

use super::{FrontEnd, OptimizerOptions, Planner, Source, needs::NeedsOfTable};
use crate::{Error, Expr, Origin};

/// For each table, and for each time that something reads it, what has to be true for the name of a file so that anything needs its rows. `columns` are the numbers of the
/// columns with the names, if the tables have one.
pub fn filters_of_names(front_end: &FrontEnd, columns: &[Option<usize>], options: &OptimizerOptions) -> Result<Vec<Vec<Vec<Expr>>>, Error> {
    let mut planner = Planner::new(front_end, vec![Source::default(); columns.len()], options)?;
    planner.optimize();
    let mut filters = vec![vec![]; columns.len()];
    for number in planner.order() {
        for NeedsOfTable { origin, conditions, .. } in planner.program.queries[number].plan.needs_of_tables(planner.conditions_of_tables(number)) {
            let Origin::Table(table) = origin else { continue };
            let is_about_name = |condition: &Expr| condition.column_numbers().into_iter().map(Some).eq([columns[*table]]);
            filters[*table].push(conditions.into_iter().filter(is_about_name).collect());
        }
    }
    Ok(filters)
}
