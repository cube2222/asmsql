//! Makes statements faster.

mod columns;
mod conditions;
pub mod extremes;
pub mod joins;
mod merge;
pub mod narrow;

use crate::{Origin, Plan, Program};

impl Program {
    /// The same statement, but faster.
    pub fn optimized(self) -> Self {
        let Program { mut queries, root, first } = self;
        let mut uses = vec![0; queries.len()];
        for (origin, _) in queries.iter().flat_map(|query| query.plan.tables()) {
            origin.queries().iter().for_each(|number| uses[*number] += 1);
        }
        for number in 0..queries.len() {
            let Plan::Scan { origin: Origin::Query(inner), .. } = *queries[number].plan.source() else { continue };
            // What several ones read is only calculated once.
            if uses[inner] == 1
                && queries[inner].shared.is_none()
                && queries[inner].first_of_each.is_none()
                && !queries[inner].is_repeated
                && let Some(plan) = queries[number].plan.over(&queries[inner].plan)
            {
                queries[number].plan = plan;
            }
        }
        let mut program = Program { queries, root, first };
        program.remove_unused();
        for number in 0..program.first.len() {
            program.first[number].is_ready = program.can_run(program.first[number].query);
        }
        program
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::{Column, Facts, Known, Schema, Statement, Type};

    /// All tables have the numbers `k` and `x`.
    pub fn program(sql: &str) -> Program {
        let statement = Statement::new(sql).unwrap();
        let schema = Schema::new(["k", "x"], Facts::exact(100, vec![Column::any(Type::Int64, true); 2]));
        let schemas = vec![schema; statement.tables().len()];
        statement.program(&schemas, &Known::default()).unwrap()
    }

    /// The operators of a query, from its tables on. `Query` is the result of another one.
    pub fn shape(program: &Program, number: usize) -> String {
        let plan = &program.queries[number].plan;
        let start = match plan.source() {
            Plan::Scan { origin: Origin::Query(_), .. } => "Query",
            Plan::Scan { .. } => "Scan",
            _ => "Join",
        };
        let name = |operator: &&Plan| format!("{operator:?}").split(' ').next().unwrap().to_string();
        [start.to_string()].into_iter().chain(plan.operators().iter().map(name)).collect::<Vec<_>>().join(" ")
    }
}
