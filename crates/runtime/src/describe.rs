//! Statements about others: `DESCRIBE` returns the columns of a result, without running anything, and `EXPLAIN` says how a query runs. `CREATE VIEW` only
//! looks for mistakes.

use crate::{
    Cancel, Compiled, Engine, Error, JoinedRows, Note, QueryMemory, QueryResult, Result,
    find::Opened,
    program::{Execution, Notes},
    record::{Record, in_ms},
};
use compiler::{CopyTo, Entry, Known, Program, Statement, with_levels};
use extension::grouped;
use std::{collections::VecDeque, sync::Arc, time::Instant};

impl Engine {
    /// Looks for mistakes in a view, such as columns that aren't there, without running anything. `later` are the statements after it. See [`Command::View`].
    pub(crate) fn check_view(&self, place: String, statement: &Statement, later: &VecDeque<Entry>, opened: &mut Opened, cancel: &Cancel) -> Result<()> {
        let mut check = || {
            let schemas: Vec<_> = self.tables_of_view(statement, later, opened, cancel)?.iter().map(|table| table.schema()).collect();
            statement.program(&schemas, &Known::default())?;
            Ok(())
        };
        check().map_err(|error| if let Error::Cancelled = error { error } else { Error::In { place, error: Box::new(error) } })
    }

    /// The error of a statement that has failed, with where the mistake is if that's in the [`Init`](compiler::Init). See [`Entry`].
    pub(crate) fn with_place(&self, error: Error, views: Vec<(String, Statement)>, is_first: bool, opened: &mut Opened, cancel: &Cancel) -> Error {
        if let Error::Cancelled = error {
            return error;
        }
        let mut mistake = |(place, statement): (String, Statement)| with_levels(statement.levels(), || self.check_view(place, &statement, &VecDeque::new(), opened, cancel)).err();
        match (views.into_iter().find_map(&mut mistake), &self.options.init) {
            (Some(mistake), _) => mistake,
            (None, Some(init)) if is_first => Error::In { place: init.name.clone(), error: Box::new(error) },
            _ => error,
        }
    }

    pub(crate) fn describe(&self, statement: &Statement, opened: &mut Opened, cancel: &Cancel) -> Result<QueryResult> {
        let schemas: Vec<_> = self.tables_of(statement, opened, cancel)?.iter().map(|table| table.schema()).collect();
        let program = statement.program(&schemas, &Known::default())?;
        if program.is_only_first() {
            return Err(compiler::Error::Unsupported("`DESCRIBE` of a `PIVOT` without a list of values, because its columns depend on the rows".into()).into());
        }
        let Program { queries, root, .. } = program;
        let rows = queries[root].result().into_iter().map(|(name, ty)| vec![name, ty.name()]).collect();
        self.texts(&["column_name", "column_type"], rows, cancel)
    }

    /// Says how a statement runs. If it `runs` for that, with the time of everything, and otherwise only what's planned.
    pub(crate) fn explain(&self, statement: Statement, to: Option<&CopyTo>, runs: bool, opened: &mut Opened, cancel: &Cancel) -> Result<QueryResult> {
        let lines = if runs {
            let start = Instant::now();
            let result = self.run_statement(statement, to, to.is_none() && self.can_spill(), Notes::WithPlans, opened, cancel)?;
            let Compiled { kernels, time } = result.compiled;
            let rows = if to.is_some() { result.rows.number() as usize } else { result.rows.len() };
            let total = format!("{} in total, and {} row{}. {} kernels were generated in {}, added up over all threads.", in_ms(start.elapsed()), grouped(rows), if rows == 1 { "" } else { "s" }, grouped(kernels), in_ms(time));
            let of_note = |note: Note| {
                // The time is only next to the first line.
                let times = std::iter::once(format!("{:>12}  ", in_ms(note.at))).chain(std::iter::repeat(" ".repeat(14)));
                times.zip(note.text.lines()).map(|(time, line)| time + line).collect::<Vec<String>>()
            };
            [total, String::new()].into_iter().chain(result.record.into_iter().flat_map(of_note)).collect()
        } else {
            let record = Arc::new(Record::new());
            let tables = self.tables_of(&statement, opened, &cancel.recording(record.clone()))?;
            let schemas: Vec<_> = tables.iter().map(|table| table.schema()).collect();
            let sources = tables.iter().zip(&schemas).zip(statement.tables()).map(|((table, schema), name)| table.source(name.clone()).with_columns(schema)).collect();
            let program = |known: &Known| {
                let program = statement.program(&schemas, known)?;
                Ok(if let Some(to) = to && !program.is_only_first() { to.rows(program)?.0 } else { program })
            };
            let mut lines = compiler::explain(&program, to, sources, &self.options.optimizer)?;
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
