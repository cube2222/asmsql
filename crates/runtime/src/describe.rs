//! Statements about others: `DESCRIBE` returns the columns of a result, without running anything, and `EXPLAIN` says how a query runs.

use crate::{
    Cancel, Compiled, Engine, JoinedRows, Note, QueryMemory, QueryResult, Result,
    find::Opened,
    program::{Execution, Notes},
    record::Record,
};
use compiler::{Known, Program, Statement};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

fn in_ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

impl Engine {
    pub(crate) fn describe(&self, statement: &Statement, opened: &mut Opened, cancel: &Cancel) -> Result<QueryResult> {
        let schemas: Vec<_> = self.tables_of(statement, opened, cancel)?.iter().map(|table| table.schema()).collect();
        let Program { queries, root, .. } = statement.program(&schemas, &Known::default())?;
        let query = &queries[root];
        let rows = query.names.iter().zip(query.types()).map(|(name, ty)| vec![name.clone(), ty.name()]).collect();
        self.texts(&["column_name", "column_type"], rows, cancel)
    }

    /// Says how a statement runs. If it `runs` for that, with the time of everything, and otherwise only what's planned.
    pub(crate) fn explain(&self, statement: Statement, runs: bool, opened: &mut Opened, cancel: &Cancel) -> Result<QueryResult> {
        let lines = if runs {
            let start = Instant::now();
            let result = self.run_statement(statement, Notes::WithPlans, opened, cancel)?;
            let Compiled { kernels, time } = result.compiled;
            let total = format!("{:.2} ms in total, and {} row{}. {kernels} kernels were generated in {:.2} ms, added up over all threads.", in_ms(start.elapsed()), result.rows.len(), if result.rows.len() == 1 { "" } else { "s" }, in_ms(time));
            let of_note = |note: Note| {
                // The time is only next to the first line.
                let times = std::iter::once(format!("{:>9.2} ms  ", in_ms(note.at))).chain(std::iter::repeat(" ".repeat(14)));
                times.zip(note.text.lines()).map(|(time, line)| time + line).collect::<Vec<String>>()
            };
            [total, String::new()].into_iter().chain(result.record.into_iter().flat_map(of_note)).collect()
        } else {
            let record = Arc::new(Record::new());
            let tables = self.tables_of(&statement, opened, &cancel.recording(record.clone()))?;
            let schemas: Vec<_> = tables.iter().map(|table| table.schema()).collect();
            let sources = tables.iter().zip(&schemas).zip(statement.tables()).map(|((table, schema), name)| table.source(name.clone()).with_columns(schema)).collect();
            let mut lines = compiler::explain(&|known| statement.program(&schemas, known), sources, &self.options.optimizer)?;
            // About files that aren't needed.
            lines.extend(record.take().into_iter().flat_map(|note| [String::new(), note.text]));
            lines
        };
        self.texts(&["plan"], lines.into_iter().map(|line| vec![line]).collect(), cancel)
    }

    /// A result with these rows.
    fn texts(&self, names: &[&str], rows: Vec<Vec<String>>, cancel: &Cancel) -> Result<QueryResult> {
        let memory = QueryMemory::new(self.options.query_memory);
        let program = Program::of_texts(names, &rows);
        let (rows, names) = Execution::new(self, &[], &memory, Notes::None).run_program(&|_| Ok(program.clone()), cancel)?;
        Ok(QueryResult { names, rows, compiled: Compiled::default(), joined: JoinedRows::default(), record: vec![] })
    }
}
