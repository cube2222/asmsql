//! `DESCRIBE`, which returns the columns of a result without running anything.

use crate::{Cancel, Compiled, Engine, JoinedRows, QueryMemory, QueryResult, Result, find::Opened, program::Execution};
use compiler::{Known, Program, Statement};

impl Engine {
    pub(crate) fn describe(&self, statement: &Statement, opened: &mut Opened, cancel: &Cancel) -> Result<QueryResult> {
        let schemas: Vec<_> = self.tables_of(statement, opened, cancel)?.iter().map(|table| table.schema()).collect();
        let Program { queries, root, .. } = statement.program(&schemas, &Known::default())?;
        let query = &queries[root];
        let rows = query.names.iter().zip(query.types()).map(|(name, ty)| vec![name.clone(), ty.name()]).collect();
        self.texts(&["column_name", "column_type"], rows, cancel)
    }

    /// A result with these rows.
    fn texts(&self, names: &[&str], rows: Vec<Vec<String>>, cancel: &Cancel) -> Result<QueryResult> {
        let memory = QueryMemory::new(self.options.query_memory);
        let program = Program::of_texts(names, &rows);
        let (rows, names) = Execution::new(self, &[], &memory).run_program(&|_| Ok(program.clone()), cancel)?;
        Ok(QueryResult { names, rows, compiled: Compiled::default(), joined: JoinedRows::default(), record: vec![] })
    }
}
