//! What happens while somebody types a statement: the tab key completes words, and files that the statement names are opened in the background. So the query starts with what's known about them
//! already, and the names of their columns are there for the tab key.

use crate::{session::{COMMANDS, is_command}, table::printable, words::Jumps};
use runtime::{
    Beside, Cancel,
    typing::{FUNCTIONS, KEYWORDS, NamedTable, Place, TABLE_FUNCTIONS, Typed, column_as_written, is_complete, table_as_written, typed},
};
use rustyline::{
    Changeset, Context, Helper,
    completion::{Completer, Pair},
    highlight::Highlighter,
    hint::Hinter,
    line_buffer::LineBuffer,
    validate::{ValidationContext, ValidationResult, Validator},
};
use std::{
    collections::{HashMap, HashSet},
    fs,
    sync::{Arc, Condvar, Mutex, mpsc::{self, Sender}},
    thread,
    time::Duration,
};

/// How long the tab key waits for the columns of tables that are still being opened.
const PATIENCE: Duration = Duration::from_millis(500);

/// More files than this aren't worth a list.
const MOST_FILES: usize = 1000;

/// Whoever types in a session. All of this is only about the current statement, because files and views can be different for the next one.
pub struct Typing {
    beside: Arc<Beside<'static>>,
    columns: Arc<Columns>,
    cancel: Cancel,
    /// To the thread that opens tables.
    opener: Sender<Opening>,
    jumps: Jumps,
}

/// The columns of the tables that a statement names, by how they're written. Those that aren't known yet are `None`.
#[derive(Default)]
struct Columns {
    of: Mutex<HashMap<String, Option<Vec<String>>>>,
    changed: Condvar,
}

/// A table that somebody has just typed.
struct Opening {
    table: String,
    beside: Arc<Beside<'static>>,
    columns: Arc<Columns>,
    cancel: Cancel,
}

impl Typing {
    pub fn new(beside: Beside<'static>, jumps: Jumps) -> Typing {
        let (opener, openings) = mpsc::channel::<Opening>();
        thread::spawn(move || {
            for Opening { table, beside, columns, cancel } in openings {
                let found = beside.columns(&table, &cancel).unwrap_or_default();
                columns.of.lock().unwrap().insert(table, Some(found));
                columns.changed.notify_all();
            }
        });
        Typing { beside: Arc::new(beside), columns: Arc::default(), cancel: Cancel::new(), opener, jumps }
    }

    /// For the next statement.
    pub fn start(&mut self, beside: Beside<'static>) {
        (self.beside, self.columns, self.cancel) = (Arc::new(beside), Arc::default(), Cancel::new());
    }

    /// Once the statement runs, it opens everything on its own.
    pub fn stop(&self) {
        self.cancel.cancel();
    }

    fn open(&self, tables: &[NamedTable]) {
        let mut columns = self.columns.of.lock().unwrap();
        for NamedTable { written, .. } in tables {
            if !columns.contains_key(written) {
                columns.insert(written.clone(), None);
                let opening = Opening { table: written.clone(), beside: self.beside.clone(), columns: self.columns.clone(), cancel: self.cancel.clone() };
                // If the thread has ended because of a mistake in the engine, only the tab key knows less.
                _ = self.opener.send(opening);
            }
        }
    }

    /// The columns of these tables. Those that take too long are missing.
    fn columns<'t>(&self, tables: impl Iterator<Item = &'t NamedTable>) -> Vec<String> {
        let tables: Vec<&String> = tables.map(|table| &table.written).collect();
        let is_missing = |columns: &mut HashMap<String, Option<Vec<String>>>| tables.iter().any(|table| columns[*table].is_none());
        let (columns, _) = self.columns.changed.wait_timeout_while(self.columns.of.lock().unwrap(), PATIENCE, is_missing).unwrap();
        tables.into_iter().filter_map(|table| columns[table].clone()).flatten().collect()
    }

    /// What can be at the cursor, and where it starts.
    fn candidates(&self, line: &str, cursor: usize) -> (usize, Vec<Pair>) {
        if is_command(line) {
            return match line[..cursor].split_once(' ') {
                Some((".read", path)) => (cursor - path.len(), files(path, |path, _| path)),
                Some(_) => (cursor, vec![]),
                None => (0, matching(&line[..cursor], COMMANDS.iter().map(|(name, ..)| Word::new(name)))),
            };
        }
        let Typed { place, tables, names } = typed(line, cursor);
        self.open(&tables);
        match place {
            Place::Text { start, text } => {
                let end = if line[cursor..].starts_with('\'') { "" } else { "'" };
                (start, files(&text, |path, is_folder| path.replace('\'', "''") + if is_folder { "" } else { end }))
            }
            Place::Table { start, word } => {
                let tables = self.beside.tables().into_iter().chain(names).map(|name| Word { written: table_as_written(&name), name });
                let functions = self.beside.table_functions().into_iter().chain(TABLE_FUNCTIONS.iter().copied()).filter(|_| !word.is_empty()).map(|name| Word::function(name, &word));
                let mut all = matching(&word, tables.chain(functions));
                let mut files = files(&word, |path, is_folder| format!("'{}{}", path.replace('\'', "''"), if is_folder { "" } else { "'" }));
                files.retain(|file| file.display.ends_with('/') || self.beside.is_file(&file.display));
                all.append(&mut files);
                (start, all)
            }
            Place::Word { start, before, word } => {
                let is_it = |table: &&NamedTable| before.last().is_none_or(|before| table.names.iter().any(|name| name.to_lowercase() == before.to_lowercase()));
                let columns = self.columns(tables.iter().filter(is_it));
                let others = tables.iter().flat_map(|table| &table.names).filter(|name| !name.contains(['/', '.'])).chain(&names).filter(|_| before.is_empty()).cloned();
                let own = columns.into_iter().chain(others).map(|name| Word { written: column_as_written(&name), name });
                let words = FUNCTIONS.iter().map(|name| Word::function(name, &word)).chain(KEYWORDS.iter().map(|name| Word::keyword(name, &word)));
                (start, matching(&word, own.chain(words.filter(|_| before.is_empty() && !word.is_empty()))))
            }
            Place::Other => (cursor, vec![]),
        }
    }
}

/// Something that could be at the cursor.
struct Word {
    name: String,
    /// With quotes if it needs them, for example.
    written: String,
}

impl Word {
    fn new(name: &str) -> Word {
        Word { name: name.into(), written: name.into() }
    }

    /// Small letters are usual, unless somebody types large ones.
    fn function(name: &str, typed: &str) -> Word {
        let is_large = typed.contains(char::is_uppercase) && !typed.contains(char::is_lowercase);
        Word { name: name.into(), written: if is_large { name.to_uppercase() } else { name.into() } + "(" }
    }

    /// The other way around.
    fn keyword(name: &str, typed: &str) -> Word {
        let is_small = typed.contains(char::is_lowercase) && !typed.contains(char::is_uppercase);
        Word { name: name.into(), written: if is_small { name.to_lowercase() } else { name.into() } }
    }
}

/// Those that start with what somebody has typed, in any case.
fn matching(typed: &str, words: impl Iterator<Item = Word>) -> Vec<Pair> {
    let (typed, mut seen) = (typed.to_lowercase(), HashSet::new());
    let words = words.filter(|word| word.name.to_lowercase().starts_with(&typed) && is_printable(&word.name) && seen.insert(word.written.clone()));
    words.map(|Word { written, .. }| Pair { display: written.clone(), replacement: written }).collect()
}

/// Names can come from files of others, and nobody types these.
fn is_printable(name: &str) -> bool {
    printable(name) == name
}

/// All files and folders whose path starts like this. Folders end with a slash, which `write` also gets to know.
fn files(path: &str, write: impl Fn(String, bool) -> String) -> Vec<Pair> {
    let (folder, start) = path.split_at(path.rfind('/').map_or(0, |at| at + 1));
    let Ok(entries) = fs::read_dir(if folder.is_empty() { "." } else { folder }) else { return vec![] };
    let mut names: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry)))
        .filter(|(name, _)| name.starts_with(start) && name.starts_with('.') == start.starts_with('.') && is_printable(name))
        .map(|(name, entry)| {
            let is_folder = entry.file_type().is_ok_and(|ty| ty.is_dir() || ty.is_symlink() && entry.path().is_dir());
            if is_folder { (name + "/", true) } else { (name, false) }
        })
        .collect();
    names.sort();
    // What all of them start with depends on the first and last one.
    if names.len() > MOST_FILES {
        names.drain(MOST_FILES - 1..names.len() - 1);
    }
    names.into_iter().map(|(name, is_folder)| Pair { replacement: write(format!("{folder}{name}"), is_folder), display: name }).collect()
}

impl Helper for Typing {}

impl Completer for Typing {
    type Candidate = Pair;

    fn complete(&self, line: &str, cursor: usize, _: &Context<'_>) -> rustyline::Result<(usize, Vec<Pair>)> {
        if self.jumps.is_asked() {
            // For a single candidate, it only calls `update`.
            return Ok((cursor, vec![Pair { display: String::new(), replacement: String::new() }]));
        }
        Ok(self.candidates(line, cursor))
    }

    fn update(&self, line: &mut LineBuffer, start: usize, chosen: &str, changes: &mut Changeset) {
        if !self.jumps.change(line, changes) {
            line.replace(start..line.pos(), chosen, changes);
        }
    }
}

/// This sees every change of the line.
impl Hinter for Typing {
    type Hint = String;

    fn hint(&self, line: &str, cursor: usize, _: &Context<'_>) -> Option<String> {
        if !is_command(line) {
            self.open(&typed(line, cursor).tables);
        }
        None
    }
}

impl Highlighter for Typing {}

/// The enter key starts a new line until a statement is complete.
impl Validator for Typing {
    fn validate(&self, context: &mut ValidationContext) -> rustyline::Result<ValidationResult> {
        let line = context.input();
        Ok(if is_command(line) || is_complete(line) { ValidationResult::Valid(None) } else { ValidationResult::Incomplete })
    }
}
