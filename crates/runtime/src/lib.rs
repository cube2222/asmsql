//! Runs queries: reads tables, calls generated code on them, and merges the results.

mod memory;
mod program;

pub use compiler::{Column, ColumnType, Schema};
pub use memory::{MemoryColumn, MemoryTable};

use program::{Program, Worker};
use std::collections::HashMap;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Compiler(#[from] compiler::Error),
    #[error("there is no table `{0}`")]
    UnknownTable(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, PartialEq)]
pub struct QueryResult {
    pub names: Vec<String>,
    pub rows: Vec<Vec<Option<i64>>>,
}

/// The tables that queries can use, by name.
#[derive(Default)]
pub struct Tables(HashMap<String, MemoryTable>);

impl Tables {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, name: impl Into<String>, table: MemoryTable) {
        self.0.insert(name.into(), table);
    }

    pub fn query(&self, sql: &str) -> Result<QueryResult> {
        let mut table = None;
        let query = compiler::parse(sql, |name| {
            let found = self.0.get(name).ok_or_else(|| Error::UnknownTable(name.into()))?;
            table = Some(found);
            Ok::<_, Error>(found.schema())
        })?;
        let table = table.expect("the query has a table");

        let program = Program::new(&query.plan);
        let mut worker = Worker::new(&program);
        table.scan(&program, &mut worker);
        Ok(QueryResult { names: query.names, rows: vec![program.finish(&worker.totals())?] })
    }
}
