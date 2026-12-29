//! Finds the tables of a statement: those that were added to the engine, and otherwise all files that a path such as `hits_*.parquet` matches.
//!
//! With a filter about [folders or `filename`](crate::file_columns), files that nothing needs are never opened. Whether a file is needed is only clear once the filters are next to
//! the tables, and for that, the names and types of the columns have to be known. So then, one file of each table is opened before all others.

use crate::{
    Cancel, Engine, Error, FileFormat, LineTable, ParquetTable, Result, Table,
    file_columns::{self, Folders},
    found,
    storage::{self, Storage},
};
use compiler::{Command, Expr, Facts, Known, Schema, Statement, filters_of_files, grouped};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::PathBuf,
    sync::{Arc, OnceLock},
};
use tokio::sync::mpsc::unbounded_channel;

/// What earlier statements of the same call have found and opened, by the names of the tables. So they don't have to be found and opened again.
pub type Opened = HashMap<String, Found>;

#[derive(Clone)]
pub enum Found {
    Table(Arc<Table>),
    Files(Arc<Files>),
}

/// Files that aren't open yet, except for the first one.
pub struct Files {
    format: FileFormat,
    /// In the order of their names.
    files: Vec<File>,
    folders: Folders,
    first: OnceLock<Arc<Table>>,
}

#[derive(Clone)]
enum File {
    Local(PathBuf),
    Remote(Arc<dyn Storage>),
}

impl File {
    fn name(&self) -> String {
        match self {
            File::Local(path) => path.display().to_string(),
            File::Remote(file) => file.name(),
        }
    }
}

/// Whether a path can stand for several files.
fn has_wildcard(path: &str) -> bool {
    path.contains(['*', '?', '['])
}

impl Engine {
    /// Opens the tables of a statement, in its order.
    pub(crate) fn tables_of(&self, statement: &Statement, opened: &mut Opened, cancel: &Cancel) -> Result<Vec<Arc<Table>>> {
        let names = statement.tables();
        let is_about_names = statement.mentions(&["filename"]);
        // On S3, files are opened while others are still being searched for. So it's only worth it to find all of them first if some may not be needed.
        let can_leave_out = |name: &String| !name.starts_with("s3://") || is_about_names && has_wildcard(name) || name.rsplit_once('/').is_some_and(|(folders, _)| has_wildcard(folders));
        if !statement.has_filters() || !names.iter().any(|name| !self.tables.contains_key(name) && can_leave_out(name)) {
            return names.iter().map(|name| self.table(name, opened, cancel)).collect();
        }
        let find = |name: &String| if can_leave_out(name) { self.find(name, opened, cancel) } else { self.table(name, opened, cancel).map(Found::Table) };
        let found = names.iter().map(find).collect::<Result<Vec<_>>>()?;
        let has_filters = |found: &Found| match found {
            Found::Files(files) => files.files.len() > 1 && (is_about_names || statement.mentions(&files.folders.names().collect::<Vec<_>>())),
            Found::Table(_) => false,
        };
        if !found.iter().any(has_filters) {
            return names.iter().map(|name| self.table(name, opened, cancel)).collect();
        }
        let mut tables = found.iter().map(|found| self.first(found, cancel)).collect::<Result<Vec<_>>>()?;
        // If there's a mistake in the statement, it comes up again later.
        let filters = self.filters_of_files(statement, &tables).unwrap_or_else(|_| vec![vec![vec![]]; names.len()]);
        for (((table, found), uses), name) in tables.iter_mut().zip(&found).zip(filters).zip(names) {
            let Found::Files(found) = found else { continue };
            let Files { files, folders, .. } = &**found;
            let first = table.schema().names.len();
            let is_needed = |file: &&File| {
                let name = file.name();
                uses.iter().any(|filters: &Vec<Expr>| file_columns::is_needed(folders, first, &name, filters))
            };
            let mut needed: Vec<File> = files.iter().filter(is_needed).cloned().collect();
            if needed.len() < files.len() {
                cancel.note(|| format!("only {} of {} files of {name} are needed, going by their names. The others aren't opened", grouped(needed.len()), grouped(files.len())));
            }
            // Even without any rows, it has columns.
            if needed.is_empty() {
                needed.push(files[0].clone());
            }
            let had_name = !table.schema().hidden.is_empty();
            if files.len() > 1 {
                *table = self.open_files(found, &needed, cancel)?;
            }
            // Without the others, a column of the files can have that name.
            if needed.len() < files.len() && had_name && table.schema().hidden.is_empty() {
                *table = self.open_files(found, files, cancel)?;
            }
        }
        Ok(tables)
    }

    /// The same for a view that's only checked. If no statement after it needs all files of a table, one of them is enough to know the columns.
    pub(crate) fn tables_of_view(&self, statement: &Statement, later: &VecDeque<Command>, opened: &mut Opened, cancel: &Cancel) -> Result<Vec<Arc<Table>>> {
        let needs_all = |command: &&Command| command.returns_rows() && !command.statement().has_filters();
        let needed: HashSet<&String> = later.iter().filter(needs_all).flat_map(|command| command.statement().tables()).collect();
        let mut open = |name: &String| if needed.contains(name) { self.table(name, opened, cancel) } else { self.first(&self.find(name, opened, cancel)?, cancel) };
        statement.tables().iter().map(&mut open).collect()
    }

    /// See [`filters_of_files`](compiler::filters_of_files).
    fn filters_of_files(&self, statement: &Statement, tables: &[Arc<Table>]) -> Result<Vec<Vec<Vec<Expr>>>> {
        // The other files can have anything in them.
        let schema = |table: &Arc<Table>| {
            let schema = table.schema();
            Schema { facts: Facts::unknown(schema.facts.columns.iter().map(|column| column.ty)), ..schema }
        };
        let schemas: Vec<Schema> = tables.iter().map(schema).collect();
        let columns: Vec<Range<usize>> = schemas.iter().map(|schema| schema.names.len()..schema.facts.columns.len()).collect();
        let statement = statement.clone();
        Ok(filters_of_files(&|known: &Known| statement.program(&schemas, known), &columns, &self.options.optimizer)?)
    }

    fn find(&self, name: &str, opened: &mut Opened, cancel: &Cancel) -> Result<Found> {
        if let Some(table) = self.tables.get(name) {
            return Ok(Found::Table(table.clone()));
        }
        if let Some(found) = opened.get(name) {
            return Ok(found.clone());
        }
        let unknown = || Error::UnknownTable(name.into());
        let format = FileFormat::of(name).ok_or_else(unknown)?;
        let mut files: Vec<File> = if name.starts_with("s3://") {
            let (sender, mut found) = unbounded_channel();
            self.wait_for(self.s3.find(name, sender), cancel)?;
            std::iter::from_fn(|| found.try_recv().ok()).map(File::Remote).collect()
        } else {
            glob::glob(name).map_err(|_| unknown())?.flatten().map(File::Local).collect()
        };
        if files.is_empty() {
            return Err(unknown());
        }
        files.sort_by_cached_key(File::name);
        let names: Vec<String> = files.iter().map(File::name).collect();
        let folders = self.folders().unwrap_or_else(|| Folders::of(names.iter().map(|name| &name[..])));
        let found = Found::Files(Arc::new(Files { format, files, folders, first: OnceLock::new() }));
        opened.insert(name.into(), found.clone());
        Ok(found)
    }

    /// Only opens the first file, which is enough to know the columns.
    fn first(&self, found: &Found, cancel: &Cancel) -> Result<Arc<Table>> {
        match found {
            Found::Table(table) => Ok(table.clone()),
            Found::Files(found) => match found.first.get() {
                Some(table) => Ok(table.clone()),
                None => {
                    let table = self.open_files(found, &found.files[..1], cancel)?;
                    Ok(found.first.get_or_init(|| table).clone())
                }
            },
        }
    }

    /// Opens all files that a path matches, while others are still being searched for.
    fn table(&self, name: &str, opened: &mut Opened, cancel: &Cancel) -> Result<Arc<Table>> {
        let table = if name.starts_with("s3://") && !self.tables.contains_key(name) && !opened.contains_key(name) {
            Arc::new(self.open_s3(name, cancel).map_err(|error| if matches!(error, Error::NoFiles) { Error::UnknownTable(name.into()) } else { error })?)
        } else {
            let found = self.find(name, opened, cancel)?;
            match &found {
                Found::Table(table) => return Ok(table.clone()),
                Found::Files(files) if files.files.len() == 1 => self.first(&found, cancel)?,
                Found::Files(files) => self.open_files(files, &files.files, cancel)?,
            }
        };
        opened.insert(name.into(), Found::Table(table.clone()));
        Ok(table)
    }

    /// Opens some of the files of a table, with their rows in this order.
    fn open_files(&self, of: &Files, files: &[File], cancel: &Cancel) -> Result<Arc<Table>> {
        let open = |file: &File| match file {
            File::Local(path) => Ok(storage::local_files(&[path])?.remove(0)),
            File::Remote(file) => Ok(file.clone()),
        };
        let files = found(files.iter().map(open).collect::<Result<_>>()?);
        let (zone, lines, folders) = (self.options.time_zone, &self.options.lines, Some(of.folders.clone()));
        Ok(Arc::new(match of.format {
            FileFormat::Parquet => self.wait_for(ParquetTable::open(files, false, folders, self.memory_for_files(), zone), cancel)?.into(),
            FileFormat::Lines(format) => self.wait_for(LineTable::open(files, false, folders, format, lines, zone), cancel)?.into(),
        }))
    }
}
