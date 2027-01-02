//! What tables can do, and what that costs.

use super::{CanHelp, Later, Planner, needs::NeedsOfTable};
use crate::{Expr, Named, Origin, Plan, Query, Schema, Type};
use std::{collections::BTreeSet, sync::Arc};

/// A table of the statement. What's known about its rows are [`Facts`](crate::Facts).
#[derive(Clone, Debug)]
pub struct Source {
    /// For the record of a statement.
    pub name: String,
    /// What its columns are called, and how many of these aren't a part of `*`. Only for [`explain`](super::explain).
    pub columns: Vec<String>,
    pub hidden: usize,
    /// Whether it's faster to store some of its rows than to read them again.
    pub is_slow: bool,
    /// Whether it can be read several times, and returns the same rows each time.
    pub is_repeatable: bool,
    /// Whether decimals with more than 18 digits can need 128 bits. Tables in memory only have small ones.
    pub has_large_decimals: bool,
    /// If it could do a part of the work itself.
    pub helper: Option<Arc<dyn CanHelp>>,
    /// If some of its columns could be read later.
    pub later: Option<Arc<dyn Later>>,
    /// If it has a single row, its values. Only if these can be used as constants.
    pub row: Option<Vec<Expr>>,
}

impl Source {
    /// With what its columns are called.
    pub fn with_columns(self, schema: &Schema) -> Source {
        let number = schema.numbers_rows.then(|| "number of the row".into());
        Source { columns: schema.stored_names().into_iter().chain(number).collect(), hidden: schema.hidden.len() + schema.numbers_rows as usize, ..self }
    }
}

impl Default for Source {
    fn default() -> Self {
        Source { name: String::new(), columns: vec![], hidden: 0, is_slow: false, is_repeatable: true, has_large_decimals: false, helper: None, later: None, row: None }
    }
}

impl Planner<'_> {
    /// Stores the tables that can't be read again, before anything else reads them. There are many reasons to read a table several times: if it's
    /// in several places of the statement, for a sample, or if something fails and has to run in another way. If the statement only scans one, none of
    /// them applies.
    pub(super) fn store_unrepeatable(&mut self) {
        let is_stored = self.named.keys().any(|named| matches!(named, Named::Table(_)));
        let is_only_first = self.program.is_only_first();
        if !is_stored && !is_only_first && let [Query { plan, .. }] = &self.program.queries[..] && let Plan::Scan { origin: Origin::Table(_), .. } = plan.source() {
            return;
        }
        for table in (0..self.sources.len()).filter(|table| !self.sources[*table].is_repeatable).collect::<Vec<_>>() {
            // A later program can need other columns, but only those that are in the statement. If most of it isn't resolved yet, that could be any.
            let needs = self.program.queries.iter().flat_map(|Query { plan, .. }| plan.needs_of_tables(vec![vec![]; plan.tables().len()]));
            let needs: Vec<NeedsOfTable> = needs.filter(|needs| *needs.origin == Origin::Table(table)).collect();
            let Some(facts) = needs.first().map(|needs| needs.facts.clone()) else { continue };
            let columns: BTreeSet<usize> = if is_only_first { (0..facts.columns.len()).collect() } else { needs.into_iter().flat_map(|needs| needs.columns).collect() };
            let names = (0..facts.columns.len()).map(|number| number.to_string()).collect();
            let exprs: Vec<Expr> = columns.iter().map(|number| Expr::column(*number, facts.columns[*number].ty)).collect();
            // If nobody needs any, it's still about how many rows there are.
            let exprs = if exprs.is_empty() { vec![Expr::constant(1, Type::Int32)] } else { exprs };
            let plan = Plan::Project { input: Box::new(Plan::Scan { origin: Origin::Table(table), facts }), columns: exprs };
            let query = Query { outputs: columns.into_iter().collect(), named: Some(Named::Table(table)), ..Query::new(plan, names) };
            let all = self.program.queries.len();
            let query = self.add(query);
            for reader in &mut self.program.queries[..all] {
                for (origin, facts) in reader.plan.tables_mut() {
                    origin.for_each(facts, &mut |origin, _| if *origin == Origin::Table(table) { *origin = Origin::Query(query) });
                }
            }
            if let Some(part) = self.named.get(&Named::Table(table)).map(|result| result.part) {
                self.replace(query, part);
            }
        }
    }
}
