//! Statements about others: `DESCRIBE` returns the columns of a result, without running anything, and `EXPLAIN` says how a query runs. `CREATE VIEW` only
//! looks for mistakes.

use crate::{
    Cancel, Compiled, Engine, Error, JoinedRows, Note, QueryMemory, QueryResult, Result, ResultKind,
    find::Opened,
    program::{Execution, Notes},
    record::{Record, in_ms},
};
use compiler::{ViewCheck, CopyTo, Entry, Known, Program, Statement, as_written, with_levels};
use extension::grouped;
use futures_util::future::join_all;
use std::{collections::VecDeque, sync::Arc, time::Instant};

impl Engine {
    /// Looks for mistakes in a view, such as columns that aren't there, without running anything. `later` are the statements after it.
    pub(crate) fn check_view(&self, ViewCheck { place, statement }: &ViewCheck, later: &VecDeque<Entry>, opened: &mut Opened, cancel: &Cancel) -> Result<()> {
        let mut check = || {
            let schemas: Vec<_> = self.tables_of_view(statement, later, opened, cancel)?.iter().map(|table| table.schema()).collect();
            statement.program(&schemas, &Known::default())?;
            Ok(())
        };
        check().map_err(|error| if let Error::Cancelled = error { error } else { Error::In { place: place.clone(), error: Box::new(error) } })
    }

    /// The error of a statement that has failed, with where the mistake is if that's in the [`Init`](compiler::Init). See [`Entry`].
    pub(crate) fn with_place(&self, error: Error, views: Vec<ViewCheck>, file: Option<String>, opened: &mut Opened, cancel: &Cancel) -> Error {
        if let Error::Cancelled = error {
            return error;
        }
        let mut mistake = |check: ViewCheck| with_levels(check.statement.levels(), || self.check_view(&check, &VecDeque::new(), opened, cancel)).err();
        match (views.into_iter().find_map(&mut mistake), file) {
            (Some(mistake), _) => mistake,
            (None, Some(place)) => Error::In { place, error: Box::new(error) },
            (None, None) => error,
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
        self.texts(ResultKind::Description, &["column_name", "column_type"], rows, cancel)
    }

    /// The names of all views and tables, as they have to be written in a query, and what they are. With `of`, it's only about something that was attached.
    pub(crate) fn show_tables(&self, views: &[String], of: Option<&str>, opened: &Opened, cancel: &Cancel) -> Result<QueryResult> {
        let mut rows: Vec<[String; 2]> = vec![];
        if of.is_none() {
            let [mut temporary, mut own] = [opened.temporary.keys().collect::<Vec<_>>(), self.tables.keys().collect()];
            temporary.sort();
            own.sort();
            for (names, kind) in [(views.iter().collect(), "view"), (temporary, "temporary table"), (own, "table")] {
                rows.extend(names.into_iter().map(|name| [as_written(name, true), kind.into()]));
            }
        }
        let mut attached: Vec<_> = opened.attached.iter().filter(|(name, _)| of.is_none_or(|of| of == *name)).collect();
        attached.sort_by_key(|(name, _)| *name);
        let found = self.wait_for(async { Ok(join_all(attached.iter().map(|(_, attached)| attached.source.clone().tables())).await) }, cancel)?;
        for ((source, _), tables) in attached.into_iter().zip(found) {
            match tables {
                Ok(tables) => rows.extend(tables.into_iter().map(|table| {
                    let names = [as_written(source, true)].into_iter().chain(table.name.iter().map(|name| as_written(name, false)));
                    [names.collect::<Vec<_>>().join("."), table.kind.into()]
                })),
                // Nobody should have to wait for a server to see everything else.
                Err(error) if of.is_none() => rows.push([as_written(source, true), format!("can't be read: {error}")]),
                Err(error) => return Err(error.into()),
            }
        }
        self.texts(ResultKind::Description, &["name", "kind"], rows.into_iter().map(Vec::from).collect(), cancel)
    }

    /// Says how a statement runs. If it `runs` for that, with the time of everything, and otherwise only what's planned.
    pub(crate) fn explain(&self, statement: &Statement, to: Option<&CopyTo>, runs: bool, opened: &mut Opened, cancel: &Cancel) -> Result<QueryResult> {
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
            let tables = self.tables_of(statement, opened, &cancel.recording(record.clone()))?;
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
        self.texts(ResultKind::Lines, &["plan"], lines.into_iter().map(|line| vec![line]).collect(), cancel)
    }

    /// A result with these rows.
    fn texts(&self, kind: ResultKind, names: &[&str], rows: Vec<Vec<String>>, cancel: &Cancel) -> Result<QueryResult> {
        let memory = QueryMemory::new(self.options.query_memory);
        let program = Program::of_texts(names, &rows);
        let (rows, names) = Execution::new(self, &[], &memory, Notes::None).run_program(&|_| Ok(program.clone()), cancel)?;
        Ok(QueryResult { kind, names, rows, compiled: Compiled::default(), joined: JoinedRows::default(), record: vec![] })
    }
}
