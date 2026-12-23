//! Runs queries: reads tables, calls generated code on them, and merges the results.

mod kernels;
mod memory;
mod parquet;
mod program;
mod snappy;

pub use compiler::{Column, ColumnType, Schema};
pub use memory::{MemoryColumn, MemoryTable};
pub use parquet::ParquetTable;

use program::{Program, Worker};
use std::{collections::HashMap, path::PathBuf};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Compiler(#[from] compiler::Error),
    #[error("there is no table `{0}`")]
    UnknownTable(String),
    #[error("{}: {source}", path.display())]
    Io { path: PathBuf, source: std::io::Error },
    /// Something about a Parquet file that we can't read.
    #[error("{0}")]
    File(String),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, PartialEq)]
pub struct QueryResult {
    pub names: Vec<String>,
    pub rows: Vec<Vec<Option<i64>>>,
}

pub enum Table {
    Memory(MemoryTable),
    Parquet(ParquetTable),
}

impl From<MemoryTable> for Table {
    fn from(table: MemoryTable) -> Self {
        Table::Memory(table)
    }
}

impl From<ParquetTable> for Table {
    fn from(table: ParquetTable) -> Self {
        Table::Parquet(table)
    }
}

impl Table {
    pub fn schema(&self) -> Schema {
        match self {
            Table::Memory(table) => table.schema(),
            Table::Parquet(table) => table.schema(),
        }
    }

    fn scan(&self, program: &Program, worker: &mut Worker) -> Result<()> {
        match self {
            Table::Memory(table) => table.scan(program, worker),
            Table::Parquet(table) => return table.scan(program, worker),
        }
        Ok(())
    }
}

/// The tables that queries can use, by name.
#[derive(Default)]
pub struct Tables(HashMap<String, Table>);

impl Tables {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, name: impl Into<String>, table: impl Into<Table>) {
        self.0.insert(name.into(), table.into());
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
        table.scan(&program, &mut worker)?;
        Ok(QueryResult { names: query.names, rows: vec![program.finish(&worker.totals())?] })
    }
}
