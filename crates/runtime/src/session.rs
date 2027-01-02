//! Sessions: statements that can use what those before them have made, such as views, temporary tables and what was attached. Each call of [`Session::run`] is a script with any number of
//! statements. A single call of `asmsql` is the same with a single script, and doesn't keep anything for others.
//!
//! **Only statements that have worked change anything for those after them.** So if the third of five statements fails, whatever the first two have made is there, and nothing of the others. Mistakes in
//! the syntax are found before the first one starts.
//!
//! **Files can change between two scripts, but not within one.** So each script finds them again, and then what was [kept](crate::kept) of those that are still the same is used again.

use crate::{
    Cancel, Engine, Error, QueryResult, Result, Table,
    attach::Call,
    find::Opened,
    kept::Kept,
    pipes::is_pipe,
    record::{Entry as Step, Record},
};
use compiler::{Command, FileSource, InSource, ScriptOptions, Entry, Init, Names, Statement, with_levels};
use std::{collections::{HashMap, VecDeque}, sync::Arc};

/// Nobody likes to read longer lines.
const WIDTH: usize = 100;

pub struct Session<'e> {
    engine: &'e Engine,
    /// Whether it can have more than one script.
    is_lasting: bool,
    /// Whether results say how they came about. At first, that's as in the [`Options`](crate::Options).
    pub records: bool,
    /// The same for the last statement, if it has failed.
    record: Vec<Step>,
    /// How wide the lines of `EXPLAIN` can be.
    pub width: usize,
    names: Names,
    opened: Opened,
}

impl Engine {
    /// A session where nothing was made yet.
    pub fn session(&self) -> Session<'_> {
        self.new_session(true)
    }

    /// The same for a single script, with nothing after it.
    pub fn single_call(&self) -> Session<'_> {
        self.new_session(false)
    }

    fn new_session(&self, is_lasting: bool) -> Session<'_> {
        let kept = Kept::new(if is_lasting { self.options.kept_files } else { 0 });
        Session { engine: self, is_lasting, records: self.options.record, record: vec![], width: WIDTH, names: Names::default(), opened: Opened::new(Arc::new(kept)) }
    }

    /// Runs a single query in a session of its own. There can be statements before it that return nothing, such as `CREATE VIEW`.
    pub fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_with(sql, &Cancel::new())
    }

    /// Runs a query that can be cancelled from another thread.
    pub fn query_with(&self, sql: &str, cancel: &Cancel) -> Result<QueryResult> {
        self.single_call().query_with(sql, cancel)
    }

    /// The same as [`Session::run`] in a session of its own.
    pub fn run_all(&self, sql: &str, cancel: &Cancel, pass_on: impl FnMut(QueryResult)) -> Result<()> {
        self.single_call().run(sql, cancel, pass_on)
    }
}

impl<'e> Session<'e> {
    /// Whether what doesn't fit into memory goes to a disk.
    pub fn can_spill(&self) -> bool {
        self.engine.can_spill()
    }

    /// How far the last statement got before it failed. Only if it [records](Self::records) that.
    pub fn take_record(&mut self) -> Vec<Step> {
        std::mem::take(&mut self.record)
    }

    /// For another thread, while this one waits for the next script.
    pub fn beside(&self) -> Beside<'e> {
        Beside { engine: self.engine, names: self.names.clone(), temporary: self.opened.temporary.clone(), kept: self.opened.kept.clone() }
    }
}

impl Session<'_> {
    /// Runs a file that comes before everything else. It can have `ATTACH` and `CREATE VIEW`. This doesn't connect to anything, and a mistake in a view is only found once something uses it.
    pub fn start(&mut self, init: &Init) -> Result<()> {
        let entries = self.with_options(|options| compiler::commands_of_init(init, &self.names, options))?;
        self.run_entries(entries, &Cancel::new(), |_| unreachable!("none of its statements returns anything"))
    }

    /// The only result of a script.
    pub fn query_with(&mut self, sql: &str, cancel: &Cancel) -> Result<QueryResult> {
        let entries = self.entries(sql)?;
        if entries.iter().filter(|entry| entry.command.returns_rows()).count() != 1 {
            return Err(Error::NotASingleQuery);
        }
        let mut result = None;
        self.run_entries(entries, cancel, |only| result = Some(only))?;
        Ok(result.expect("one of them returns something"))
    }

    /// Runs any number of statements, one after the other, until one of them fails. Each result is passed on before the next statement starts.
    pub fn run(&mut self, sql: &str, cancel: &Cancel, pass_on: impl FnMut(QueryResult)) -> Result<()> {
        self.run_entries(self.entries(sql)?, cancel, pass_on)
    }

    /// What its scripts can have in them.
    fn with_options<T>(&self, run: impl FnOnce(ScriptOptions) -> compiler::Result<T>) -> Result<T> {
        let Engine { sources, options, formats, .. } = self.engine;
        let functions: Vec<&str> = sources.iter().filter_map(|kind| kind.names().query).collect();
        Ok(run(ScriptOptions { zone: options.time_zone, formats, functions: &functions, is_session: self.is_lasting })?)
    }

    fn entries(&self, sql: &str) -> Result<Vec<Entry>> {
        self.with_options(|options| compiler::commands(sql, &self.names, options))
    }

    fn run_entries(&mut self, entries: Vec<Entry>, cancel: &Cancel, pass_on: impl FnMut(QueryResult)) -> Result<()> {
        if !self.opened.attached.is_empty() {
            self.opened.call = Some(Call::new(cancel));
        }
        let result = self.run_each(entries, cancel, pass_on);
        let tables = self.opened.end_script();
        // They can have files that take a while to close, and nobody has to wait for that.
        self.engine.io.spawn_blocking(move || drop(tables));
        if let Some(call) = self.opened.call.take()
            && call.is_last()
        {
            // The process only waits for the call, so this comes first.
            self.engine.finish_sources(std::mem::take(&mut self.opened.attached));
        }
        result
    }

    fn run_each(&mut self, entries: Vec<Entry>, cancel: &Cancel, mut pass_on: impl FnMut(QueryResult)) -> Result<()> {
        let mut entries = VecDeque::from(entries);
        while let Some(Entry { command, views, file }) = entries.pop_front() {
            self.opened.later = entries.iter().filter_map(|entry| entry.command.statement()).flat_map(|statement| statement.tables()).cloned().collect();
            match with_levels(command.statement().map_or(0, Statement::levels), || self.run_command(&command, &entries, cancel)) {
                Ok(result) => {
                    self.names.apply(&command);
                    result.into_iter().for_each(&mut pass_on);
                }
                // Those before the one with the mistake have worked.
                Err(error) if let Command::Views { views, .. } = &command && views.len() > 1 && !matches!(error, Error::Cancelled) => {
                    let each = self.with_options(|options| compiler::one_by_one(views, &self.names, options))?;
                    each.into_iter().rev().for_each(|entry| entries.push_front(entry));
                }
                Err(error) => return Err(self.engine.with_place(error, views, file, &mut self.opened, cancel)),
            }
        }
        Ok(())
    }

    fn run_command(&mut self, command: &Command, later: &VecDeque<Entry>, cancel: &Cancel) -> Result<Option<QueryResult>> {
        let record = (self.records && matches!(command, Command::Query(_) | Command::Copy { .. })).then(Record::new);
        let recording = record.clone().map(|record| cancel.recording(record));
        let result = self.run_recorded(command, later, recording.as_ref().unwrap_or(cancel));
        let steps = record.map_or(vec![], |record| record.take());
        match result {
            Ok(result) => Ok(result.map(|result| QueryResult { record: steps, ..result })),
            Err(error) => {
                self.record = steps;
                Err(error)
            }
        }
    }

    fn run_recorded(&mut self, command: &Command, later: &VecDeque<Entry>, cancel: &Cancel) -> Result<Option<QueryResult>> {
        let (engine, opened) = (self.engine, &mut self.opened);
        match command {
            Command::Query(statement) => engine.run_statement(statement, None, engine.can_spill(), None, opened, cancel).map(Some),
            Command::Copy { statement, to } => engine.run_statement(statement, Some(to), false, None, opened, cancel).map(|result| Some(result).filter(|_| !to.is_output())),
            Command::Views { check, .. } => check.as_ref().map_or(Ok(()), |check| engine.check_view(check, later, opened, cancel)).map(|()| None),
            Command::DropView(_) => Ok(None),
            Command::Table { name, columns, statement } => engine.store_table(name, columns, statement, opened, cancel).map(|()| None),
            Command::DropTable(name) => {
                opened.temporary.remove(name);
                Ok(None)
            }
            Command::Attach(attach) => engine.attach(attach, opened, cancel).map(|()| None),
            Command::Detach(name) => {
                engine.finish_sources(opened.attached.remove_entry(name).into_iter().collect());
                Ok(None)
            }
            Command::ShowTables { views, of } => engine.show_tables(views, of.as_deref(), opened, cancel).map(Some),
            Command::Describe(statement) => engine.describe(statement, opened, cancel).map(Some),
            Command::Explain { statement, to, runs } => engine.explain(statement, to.as_ref(), (*runs, self.width), opened, cancel).map(Some),
        }
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let attached: HashMap<_, _> = std::mem::take(&mut self.opened.attached);
        // A signal still waits for them.
        let _call = (!attached.is_empty()).then(|| Call::new(&Cancel::new()));
        self.engine.finish_sources(attached);
    }
}

/// What another thread can find out about tables while a session waits for its next script. It knows everything that the session has made so far, except for what was attached. Both share what's
/// [kept](crate::kept) of files, so the next script doesn't have to open those again.
pub struct Beside<'e> {
    engine: &'e Engine,
    names: Names,
    temporary: HashMap<String, (Arc<Table>, usize)>,
    kept: Arc<Kept>,
}

impl Beside<'_> {
    /// The names of all views, temporary tables, and things that were attached, in their order.
    pub fn tables(&self) -> Vec<String> {
        let mut names: Vec<String> = self.names.all().cloned().collect();
        names.sort();
        names
    }

    /// The functions in `FROM` that read a file or send a query somewhere.
    pub fn table_functions(&self) -> Vec<&'static str> {
        let of_formats = self.engine.formats.iter().flat_map(|format| format.names().functions).copied();
        of_formats.chain(self.engine.sources.iter().filter_map(|kind| kind.names().query)).collect()
    }

    /// Whether the end of a path says what's in the file.
    pub fn is_file(&self, path: &str) -> bool {
        FileSource::of(path, &self.engine.formats).is_some()
    }

    /// Opens a table with all of its files, and returns the names of its columns. It's called as in `FROM`, also with quotes or as a function. `None` if that doesn't work, or if it isn't only about
    /// this machine: each request can cost money, and what comes out of a pipe is gone after that.
    pub fn columns(&self, table: &str, cancel: &Cancel) -> Option<Vec<String>> {
        let mut opened = Opened::new(self.kept.clone());
        opened.temporary = self.temporary.clone();
        let mut session = Session { engine: self.engine, is_lasting: true, records: false, record: vec![], width: WIDTH, names: self.names.clone(), opened };
        let entries = session.entries(&format!("DESCRIBE FROM {table}")).ok()?;
        if !entries.iter().filter_map(|entry| entry.command.statement()).flat_map(|statement| statement.tables()).all(|table| self.is_here(table)) {
            return None;
        }
        let mut columns = vec![];
        session.run_entries(entries, cancel, |result| columns.extend(result.rows.iter().filter_map(|mut row| Some(row.next()??.to_string())))).ok()?;
        Some(columns)
    }

    fn is_here(&self, table: &str) -> bool {
        let is_local = |path: &str| !path.contains("://") && !is_pipe(path);
        let source = FileSource::of(table, &self.engine.formats);
        InSource::of(table).is_none() && source.map_or_else(|| is_local(table), |source| source.paths.iter().all(|path| is_local(path)))
    }
}
