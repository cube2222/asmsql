//! Finds the tables of a statement: those that were added to the engine, and otherwise all files that a path such as `hits_*.parquet` matches.
//!
//! With a filter about [folders or `filename`](crate::file_columns), files that nothing needs are never opened, and on S3, folders that nothing needs aren't even listed. Whether a file is
//! needed is only clear once the filters are next to the tables, and for that, the names and types of the columns have to be known. So then, the first files of each table are opened before all
//! others.
//!
//! Many queries don't have to wait until all files were found and opened, see `growing.rs`.

use crate::{
    Cancel, Engine, Error, FileFormat, LineTable, ParquetTable, Result, Table,
    file_columns::{self, Folders},
    found,
    growing::GrowingTable,
    lines::{FIRST_FILES, LineFile},
    s3::search::Search,
    parquet::{Opener, ParquetFile},
    storage::{Storage, in_background, open_all},
};
use compiler::{Command, Expr, Facts, Known, Schema, Statement, filters_of_files, grouped};
use futures_util::future::try_join_all;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, mpsc::unbounded_channel};

/// What earlier statements of the same call have found and opened, so that it doesn't have to be found and opened again.
#[derive(Default)]
pub struct Opened {
    /// By the names of the tables.
    tables: HashMap<String, Found>,
    /// The tables that later statements need.
    pub later: HashSet<String>,
}

impl Opened {
    /// They may have changed.
    pub fn clear(&mut self) {
        self.tables.clear();
    }
}

#[derive(Clone)]
enum Found {
    Table(Arc<Table>),
    Files(Arc<Files>),
}

#[derive(Clone)]
pub enum File {
    Local(PathBuf),
    Remote(Arc<dyn Storage>),
}

impl File {
    pub fn name(&self) -> String {
        match self {
            File::Local(path) => path.display().to_string(),
            File::Remote(file) => file.name(),
        }
    }

    /// See [`Storage::first_read`].
    pub fn first_read(&self) -> usize {
        if let File::Remote(file) = self { file.first_read() } else { 0 }
    }

    pub(crate) async fn open_parquet(self, opener: Arc<Opener>) -> Result<ParquetFile> {
        match self {
            File::Local(path) => in_background(move || opener.open_local(&path, &mut vec![])).await,
            File::Remote(file) => opener.open(file).await,
        }
    }

    pub async fn open_lines(self) -> Result<LineFile> {
        match self {
            File::Local(path) => in_background(move || LineFile::open_local(&path, &mut vec![])).await,
            File::Remote(file) => LineFile::open(file).await,
        }
    }
}

/// If all of them are local.
fn local_paths(files: &[File]) -> Option<Vec<PathBuf>> {
    files.iter().map(|file| if let File::Local(path) = file { Some(path.clone()) } else { None }).collect()
}

/// The files that a path matches, as far as they were found.
pub struct Files {
    name: String,
    pub(crate) format: FileFormat,
    /// Whether folders such as `year=2024` are columns.
    has_folders: bool,
    pub state: Mutex<State>,
}

pub struct State {
    /// `None` once all files were found.
    search: Option<Search>,
    /// First come the first ones by their names. Once all were found, they are in that order.
    pub files: Vec<File>,
    /// Some of the first ones as a table.
    first: Option<Arc<Table>>,
    /// The first file of all, if others are being searched for since then. It says what the columns are if there are none.
    before: Option<File>,
}

/// Which files a statement needs, by their names.
#[derive(Clone)]
pub struct Wanted {
    /// The types of the columns in the filters.
    folders: Folders,
    /// The number of the first one.
    first: usize,
    /// For each time that something reads the table, what has to be true.
    uses: Vec<Vec<Expr>>,
}

impl Wanted {
    pub fn all() -> Wanted {
        Wanted { folders: Folders::default(), first: 0, uses: vec![vec![]] }
    }

    pub fn is_all(&self) -> bool {
        self.uses.iter().any(|filters| filters.is_empty())
    }

    /// The columns of folders.
    pub fn folders(&self) -> &Folders {
        &self.folders
    }

    /// Whether it can need a file, or any file in a folder whose name ends with a slash. If its folders have other types than those in the filters, nobody knows that yet.
    pub fn has(&self, name: &str) -> bool {
        self.is_all() || !self.folders.can_be_in(name) || self.uses.iter().any(|filters| file_columns::is_needed(&self.folders, self.first, name, filters))
    }
}

/// All local files that a path matches, in any order. `None` if it can't be one.
fn local_files(path: &str) -> Option<Vec<PathBuf>> {
    // Without wildcards in the folder, listing it is enough. In general, there's a question to the system about each file.
    let is_plain = |folder: &str| !has_wildcard(folder) && !folder.is_empty() && Path::new(folder).components().collect::<PathBuf>().as_os_str() == folder && !folder.starts_with('.');
    let listed = path.rsplit_once('/').filter(|(folder, name)| is_plain(folder) && has_wildcard(name) && !name.contains("**"));
    let Some((folder, name)) = listed else { return Some(glob::glob(path).ok()?.flatten().collect()) };
    let (pattern, entries) = (glob::Pattern::new(name).ok()?, std::fs::read_dir(folder).ok()?);
    let names = entries.flatten().map(|entry| entry.file_name());
    Some(names.filter(|name| name.to_str().is_some_and(|name| pattern.matches(name))).map(|name| Path::new(folder).join(name)).collect())
}

/// Whether a path can stand for several files.
fn has_wildcard(path: &str) -> bool {
    path.contains(['*', '?', '['])
}

impl State {
    /// Some more files, or `None` if there are no others. If nobody waits for this until it's done, nothing gets lost.
    pub async fn more(&mut self) -> Result<Option<Range<usize>>> {
        let Some(search) = &mut self.search else { return Ok(None) };
        let start = self.files.len();
        match search.next().await? {
            Some(more) => self.files.extend(more.into_iter().map(File::Remote)),
            None => self.search = None,
        }
        // Without waiting, that's known sooner.
        if self.search.as_ref().is_some_and(|search| search.is_over()) {
            self.search = None;
        }
        Ok(if self.search.is_none() && self.files.len() == start { None } else { Some(start..self.files.len()) })
    }

    pub fn has_all(&self) -> bool {
        self.search.is_none()
    }

    /// From now on, all files are searched for as fast as possible, because all of them are needed.
    pub fn hurry(&mut self) {
        self.search.iter_mut().for_each(Search::hurry);
    }

    /// Searches for some more files, although nobody needs them yet.
    pub fn look_ahead(&mut self) {
        self.search.iter_mut().for_each(Search::look_ahead);
    }

    fn names(&self) -> Vec<String> {
        self.files.iter().map(File::name).collect()
    }
}

impl Files {
    fn unknown(&self) -> Error {
        Error::UnknownTable(self.name.clone())
    }

    fn folders(&self, names: &[String]) -> Folders {
        if self.has_folders { Folders::of(names.iter().map(|name| &name[..])) } else { Folders::default() }
    }

    /// Opens enough files to know the columns: only the first one, or as many of those that a statement wants as it takes. With `ahead`, others are still being searched for meanwhile.
    async fn first(&self, engine: &Engine, wanted: Option<&Wanted>, ahead: bool) -> Result<Arc<Table>> {
        let state = &mut *self.state.lock().await;
        let most = if let FileFormat::Parquet = self.format { 1 } else { wanted.map_or(1, |_| FIRST_FILES) };
        // Only the first page is known to have the first files.
        if state.files.is_empty() {
            state.more().await?;
        }
        let first = |state: &State| -> Vec<File> { state.files.iter().filter(|file| wanted.is_none_or(|wanted| wanted.has(&file.name()))).take(most).cloned().collect() };
        let mut files = first(state);
        if files.is_empty() && !state.has_all() {
            state.hurry();
            while state.more().await?.is_some() {}
            state.files.sort_by_cached_key(File::name);
            files = first(state);
        }
        // Even without any rows, it has columns.
        files.extend(state.files.first().or(state.before.as_ref()).filter(|_| files.is_empty()).cloned());
        if files.is_empty() {
            return Err(self.unknown());
        }
        let names: Vec<String> = files.iter().map(File::name).collect();
        if let Some(table) = state.first.iter().find(|table| table.names_of_files() == names) {
            return Ok(table.clone());
        }
        // If a filter is about folders, the search may start again with only some of them.
        let by_folder = wanted.is_none() && state.search.as_ref().is_some_and(Search::has_folders);
        let ahead = ahead && !by_folder;
        if ahead {
            state.hurry();
        }
        let folders = self.folders(&state.names());
        if by_folder && let Some(search) = &mut state.search {
            let (table, ()) = tokio::try_join!(engine.open_files(self.format, &files, folders), search.find_first_folders())?;
            let table = Arc::new(table);
            state.first = Some(table.clone());
            return Ok(table);
        }
        let mut opening = std::pin::pin!(engine.open_files(self.format, &files, folders));
        let table = loop {
            tokio::select! {
                biased;
                table = &mut opening => break Arc::new(table?),
                more = state.more(), if ahead && !state.has_all() => { more?; }
            }
        };
        state.first = Some(table.clone());
        Ok(table)
    }

    /// All files that a statement wants, as a table. If folders have other types than when the filters were planned, `filters` plans them again.
    async fn all(&self, engine: &Engine, wanted: &mut Wanted, mut filters: impl FnMut(&Folders) -> Vec<Vec<Expr>>) -> Result<Arc<Table>> {
        let state = &mut *self.state.lock().await;
        state.hurry();
        // Without a filter, Parquet files are opened while others are still being searched for.
        if let FileFormat::Parquet = self.format
            && state.first.is_none()
            && !state.has_all()
            && wanted.is_all()
        {
            let (sender, found) = unbounded_channel();
            let folders = (!self.has_folders).then(Folders::default);
            let open = ParquetTable::open(found, true, folders, engine.memory_for_files(), engine.options.time_zone, engine.options.parts.rows);
            // The others are done once this has dropped the sender.
            let search = async move {
                // Some may have been found before.
                let mut found = Some(0..state.files.len());
                while let Some(more) = found {
                    let remote = state.files[more].iter().filter_map(|file| if let File::Remote(file) = file { Some(file.clone()) } else { None });
                    // Nobody needs the others if opening one of them failed.
                    if remote.map(|file| sender.send(file)).any(|sent| sent.is_err()) {
                        break;
                    }
                    found = state.more().await?;
                }
                Ok(())
            };
            let (_, table) = tokio::try_join!(search, open).map_err(|error| if let Error::NoFiles = error { self.unknown() } else { error })?;
            return Ok(Arc::new(table.into()));
        }
        while state.more().await?.is_some() {}
        if state.files.is_empty() {
            state.files.extend(state.before.clone());
        }
        if state.files.is_empty() {
            return Err(self.unknown());
        }
        state.files.sort_by_cached_key(File::name);
        let names = state.names();
        let folders = self.folders(&names);
        if !wanted.is_all() && wanted.folders != folders {
            (wanted.uses, wanted.folders) = (filters(&folders), folders.clone());
        }
        let mut files: Vec<File> = state.files.iter().zip(&names).filter(|(_, name)| wanted.has(name)).map(|(file, _)| file.clone()).collect();
        // Even without any rows, it has columns.
        if files.is_empty() {
            files.push(state.files[0].clone());
        }
        if let Some(first) = &state.first {
            if first.count_files() == files.len() && first.folders() == folders && first.names_of_files().iter().eq(files.iter().map(File::name).collect::<Vec<_>>().iter()) {
                return Ok(first.clone());
            }
            if let Table::Lines(first) = &**first {
                let known: HashMap<String, &LineFile> = first.line_files().map(|file| (file.name(), file)).collect();
                let open = |file: &File| {
                    let (known, file) = (known.get(&file.name()).copied(), file.clone());
                    async move { if let Some(known) = known { Ok(known.clone()) } else { file.open_lines().await } }
                };
                let opened = try_join_all(files.iter().map(open)).await?;
                return Ok(Arc::new(first.with_files(opened, Some(folders)).into()));
            }
        }
        Ok(Arc::new(engine.open_files(self.format, &files, folders).await?))
    }

    /// Finds out which files a statement needs, given the ones that were found first. On S3, folders without any of them aren't listed. Can only be called once, and then, the files are only for
    /// this statement.
    async fn restrict(&self, wanted: &mut Wanted, mut filters: impl FnMut(&Folders) -> Vec<Vec<Expr>>) -> Result<()> {
        let state = &mut *self.state.lock().await;
        let Some(search) = state.search.as_mut().filter(|search| search.has_folders() && !wanted.is_all()) else { return Ok(()) };
        let are_needed = |names: &[String]| {
            // Now more is known about the types of the columns.
            let folders = wanted.folders.with(names.iter().map(|name| &name[..]));
            if folders != wanted.folders {
                wanted.uses = filters(&folders);
                wanted.folders = folders;
            }
            names.iter().map(|name| wanted.has(name)).collect()
        };
        search.only_folders(are_needed).await?;
        state.before = state.files.first().cloned();
        state.files.clear();
        Ok(())
    }
}

impl Engine {
    /// Opens the tables of a statement, in its order.
    pub(crate) fn tables_of(&self, statement: &Statement, opened: &mut Opened, cancel: &Cancel) -> Result<Vec<Arc<Table>>> {
        let found: Vec<Found> = statement.tables().iter().map(|name| self.find(name, opened, cancel)).collect::<Result<_>>()?;
        self.wait_for(self.tables_with_all_files(statement, &found, opened, cancel), cancel)
    }

    async fn tables_with_all_files(&self, statement: &Statement, found: &[Found], opened: &mut Opened, cancel: &Cancel) -> Result<Vec<Arc<Table>>> {
        let names = statement.tables();
        let mut wanted: Vec<Wanted> = names.iter().map(|_| Wanted::all()).collect();
        let mut first = vec![];
        if self.may_leave_out(statement, found) {
            let open = |found: &Found| {
                let found = found.clone();
                async move {
                    match found {
                        Found::Table(table) => Ok(table),
                        Found::Files(files) => files.first(self, None, true).await,
                    }
                }
            };
            first = try_join_all(found.iter().map(open)).await?;
            for (number, found) in found.iter().enumerate() {
                let Found::Files(files) = found else { continue };
                wanted[number] = self.wanted(statement, &first, number);
                if !files.state.lock().await.has_all() {
                    opened.tables.remove(&names[number]);
                }
                files.restrict(&mut wanted[number], |folders| self.filters_with(statement, &first, number, folders)).await?;
            }
        }
        let first = &first;
        let all = found.iter().zip(&mut wanted).enumerate().map(|(number, (found, wanted))| async move {
            match found {
                Found::Table(table) => Ok(table.clone()),
                Found::Files(files) => {
                    if !wanted.is_all() {
                        files.first(self, Some(wanted), true).await?;
                    }
                    files.all(self, wanted, |folders| self.filters_with(statement, first, number, folders)).await
                }
            }
        });
        let mut tables = try_join_all(all).await?;
        for (number, found) in found.iter().enumerate() {
            let Found::Files(files) = found else { continue };
            if wanted[number].is_all() {
                opened.tables.insert(names[number].clone(), Found::Table(tables[number].clone()));
                continue;
            }
            let state = files.state.lock().await;
            let (all, needed) = (state.files.len(), state.files.iter().filter(|file| wanted[number].has(&file.name())).count());
            let had_name = !first[number].schema().hidden.is_empty();
            drop(state);
            if needed < all {
                cancel.note(|| format!("only {} of {} files of {} are needed, going by their names. The others aren't opened", grouped(needed), grouped(all), names[number]));
                // Without the others, a column of the files can have that name.
                if had_name && tables[number].schema().hidden.is_empty() {
                    tables[number] = files.all(self, &mut Wanted::all(), |_| vec![vec![]]).await?;
                }
            }
        }
        Ok(tables)
    }

    /// Whether a filter can say that some files aren't needed.
    fn may_leave_out(&self, statement: &Statement, found: &[Found]) -> bool {
        let is_about_names = statement.mentions(&["filename"]);
        let is_about_folders = |files: &Files| {
            // The names of the folders can be in the files that match.
            let folders = files.name.rsplit_once('/').map_or("", |(folders, _)| folders);
            files.has_folders && (has_wildcard(folders) || folders.contains('='))
        };
        statement.has_filters() && found.iter().any(|found| matches!(found, Found::Files(files) if has_wildcard(&files.name) && (is_about_names || is_about_folders(files))))
    }

    /// What a statement needs of one of its tables. If there's a mistake in the statement, that's everything, and it comes up again later.
    fn wanted(&self, statement: &Statement, tables: &[Arc<Table>], number: usize) -> Wanted {
        let folders = tables[number].folders();
        let first = tables[number].schema().from_names().start;
        let is_about_files = statement.mentions(&["filename"]) || statement.mentions(&folders.names().collect::<Vec<_>>());
        let uses = if is_about_files { self.filters_with(statement, tables, number, &folders) } else { vec![vec![]] };
        Wanted { folders, first, uses }
    }

    /// For each time that something reads the table with this number, what has to be true about the names of its files, if the folders have these types.
    fn filters_with(&self, statement: &Statement, tables: &[Arc<Table>], number: usize, folders: &Folders) -> Vec<Vec<Expr>> {
        // The other files can have anything in them.
        let schema = |(other, table): (usize, &Arc<Table>)| {
            let schema = if other == number && *folders != table.folders() { table.with_folders(folders).schema() } else { table.schema() };
            Schema { facts: Facts::unknown(schema.facts.columns.iter().map(|column| column.ty)), ..schema }
        };
        let schemas: Vec<Schema> = tables.iter().enumerate().map(schema).collect();
        let columns: Vec<Range<usize>> = schemas.iter().map(Schema::from_names).collect();
        let statement = statement.clone();
        filters_of_files(&|known: &Known| statement.program(&schemas, known), &columns, &self.options.optimizer).map_or(vec![vec![]], |mut filters| filters.swap_remove(number))
    }

    /// The same as [`Self::tables_of`] for a view that's only checked. If no statement after it needs all files of a table, the first ones are enough to know the columns.
    pub(crate) fn tables_of_view(&self, statement: &Statement, later: &VecDeque<Command>, opened: &mut Opened, cancel: &Cancel) -> Result<Vec<Arc<Table>>> {
        let needs_all = |command: &&Command| command.returns_rows() && !command.statement().has_filters() && !command.statement().may_end_early();
        let needed: HashSet<&String> = later.iter().filter(needs_all).flat_map(|command| command.statement().tables()).collect();
        let mut open = |name: &String| match self.find(name, opened, cancel)? {
            Found::Table(table) => Ok(table),
            Found::Files(files) => self.wait_for(files.first(self, Some(&Wanted::all()), needed.contains(name)), cancel),
        };
        statement.tables().iter().map(&mut open).collect()
    }

    /// The files of the only table of a statement, if nothing else needs them. Then what the first ones are like, and which of them it needs.
    pub(crate) fn only_files(&self, statement: &Statement, opened: &mut Opened, cancel: &Cancel) -> Result<Option<GrowingTable>> {
        let [name] = statement.tables() else { return Ok(None) };
        let ends_early = statement.may_end_early();
        if !self.options.starts_early || self.tables.contains_key(name) || opened.later.contains(name) || !has_wildcard(name) {
            return Ok(None);
        }
        let Found::Files(files) = self.find(name, opened, cancel)? else { return Ok(None) };
        self.wait_for(
            async {
                let may_leave_out = self.may_leave_out(statement, &[Found::Files(files.clone())]);
                let is_worth_it = {
                    let state = &mut *files.state.lock().await;
                    // Opening large files doesn't take long compared to reading them, and then more is known about all of them. If the first one was opened alone, that would take longer.
                    if let FileFormat::Parquet = files.format && !ends_early && !may_leave_out && !state.has_all() {
                        state.hurry();
                        if state.files.is_empty() {
                            state.more().await?;
                        }
                        state.files.first().is_none_or(|file| matches!(file, File::Remote(file) if file.is_read_at_once()))
                    } else {
                        // The same goes for a few local files.
                        !state.has_all() || ends_early && state.files.len() > FIRST_FILES
                    }
                };
                if !is_worth_it {
                    return Ok(None);
                }
                let (mut wanted, mut had_name) = (Wanted::all(), false);
                if may_leave_out {
                    let first = [files.first(self, None, !ends_early).await?];
                    wanted = self.wanted(statement, &first, 0);
                    had_name = !first[0].schema().hidden.is_empty();
                    files.restrict(&mut wanted, |folders| self.filters_with(statement, &first, 0, folders)).await?;
                }
                opened.tables.remove(name);
                let first = files.first(self, Some(&wanted), !ends_early).await?;
                // Then a column of the files has that name, but only without those that the filter leaves out.
                if had_name && first.schema().hidden.is_empty() {
                    return Ok(None);
                }
                Ok(Some(GrowingTable::new(files.clone(), first, wanted).await))
            },
            cancel,
        )
    }

    /// All files that a statement needs, after it has started with only some of them.
    pub(crate) fn all_files(&self, statement: &Statement, growing: &GrowingTable, cancel: &Cancel) -> Result<Arc<Table>> {
        let first = [growing.first.clone()];
        let mut wanted = growing.wanted.clone();
        self.wait_for(growing.files.all(self, &mut wanted, |folders| self.filters_with(statement, &first, 0, folders)), cancel)
    }

    /// All files that a path matches, or a table that was added.
    pub(crate) fn table(&self, name: &str, opened: &mut Opened, cancel: &Cancel) -> Result<Arc<Table>> {
        match self.find(name, opened, cancel)? {
            Found::Table(table) => Ok(table),
            Found::Files(files) => {
                opened.tables.remove(name);
                self.wait_for(files.all(self, &mut Wanted::all(), |_| vec![vec![]]), cancel)
            }
        }
    }

    fn find(&self, name: &str, opened: &mut Opened, cancel: &Cancel) -> Result<Found> {
        if let Some(table) = self.tables.get(name) {
            return Ok(Found::Table(table.clone()));
        }
        if let Some(found) = opened.tables.get(name) {
            return Ok(found.clone());
        }
        let unknown = || Error::UnknownTable(name.into());
        let format = FileFormat::of(name).ok_or_else(unknown)?;
        let (search, files) = if name.starts_with("s3://") {
            (Some(self.wait_for(self.s3.search(name), cancel)?), vec![])
        } else {
            let mut files: Vec<File> = local_files(name).ok_or_else(unknown)?.into_iter().map(File::Local).collect();
            if files.is_empty() {
                return Err(unknown());
            }
            files.sort_by_cached_key(File::name);
            (None, files)
        };
        let found = Found::Files(Arc::new(Files { name: name.into(), format, has_folders: self.options.folders, state: Mutex::new(State { search, files, first: None, before: None }) }));
        opened.tables.insert(name.into(), found.clone());
        Ok(found)
    }

    /// Opens files as a table, with their rows in this order.
    async fn open_files(&self, format: FileFormat, files: &[File], folders: Folders) -> Result<Table> {
        let (zone, lines, threads) = (self.options.time_zone, &self.options.lines, self.options.threads);
        if let Some(paths) = local_paths(files) {
            return Ok(match format {
                FileFormat::Parquet => {
                    let opener = Opener::new(0);
                    let files = open_all(paths, threads, move |path, buffer| opener.open_local(path, buffer)).await?;
                    ParquetTable::of_files(files, Some(folders), 0, zone, self.options.parts.rows)?.into()
                }
                FileFormat::Lines(format) => LineTable::of_files(open_all(paths, threads, LineFile::open_local).await?, Some(folders), format, lines, zone).await?.into(),
            });
        }
        let files = found(files.iter().filter_map(|file| if let File::Remote(file) = file { Some(file.clone()) } else { None }).collect());
        Ok(match format {
            FileFormat::Parquet => ParquetTable::open(files, false, Some(folders), self.memory_for_files(), zone, self.options.parts.rows).await?.into(),
            FileFormat::Lines(format) => LineTable::open(files, false, Some(folders), format, lines, zone).await?.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Listing a folder finds the same files as asking for each of them.
    #[test]
    fn local_files_as_with_glob() {
        let root = std::env::temp_dir().join(format!("find-test-{}", std::process::id()));
        for name in ["a/1.csv", "a/2.csv", "a/.hidden.csv", "a/10.csv", "a/x[1].csv", "a/ż.csv", "a/2.parquet", "a/sub/3.csv", "b.csv/4.csv", "b.csv/5.txt"] {
            std::fs::create_dir_all(root.join(name).parent().unwrap()).unwrap();
            std::fs::write(root.join(name), "").unwrap();
        }
        let root_name = root.display().to_string();
        for (pattern, count) in [("a/*.csv", 6), ("a/?.csv", 3), ("a/[12].csv", 2), ("a/[!1].csv", 2), ("a/x[[]1].csv", 1), ("a/1*", 2), ("*.csv", 1), ("a/*", 8), ("*/*.csv", 7), ("a/**/3.csv", 1), ("a/1.csv", 1), ("a//*.csv", 6), ("a/../a/*.csv", 6), ("c/*.csv", 0), ("a/*.json", 0)] {
            let path = format!("{root_name}/{pattern}");
            let mut found = local_files(&path).unwrap_or_default();
            let mut expected: Vec<PathBuf> = glob::glob(&path).unwrap().flatten().collect();
            found.sort();
            expected.sort();
            assert_eq!((found.len(), &found), (count, &expected), "{pattern}");
        }
        assert!(local_files(&format!("{root_name}/a/[.csv")).is_none());
        std::fs::remove_dir_all(root).unwrap();
    }
}
