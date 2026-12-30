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
    pipes::{START, kind_of},
    s3::search::Search,
    web::files::is_url,
    parquet::{ColumnsOf, Opener, ParquetFile},
    storage::{Storage, in_background, open_all},
};
use compiler::{Command, Expr, Facts, FileKind, FileOptions, FileSource, Known, Schema, Statement, filters_of_files, grouped, without_query};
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
    /// Temporary tables by their names in lowercase, and how much memory each one takes.
    pub temporary: HashMap<String, (Arc<Table>, usize)>,
    /// The tables that later statements need.
    pub later: HashSet<String>,
}

impl Opened {
    /// Files may have changed.
    pub fn clear(&mut self) {
        self.tables.clear();
    }

    /// How much memory all temporary tables take. It counts for each statement, whether it uses them or not.
    pub fn stored_bytes(&self) -> usize {
        self.temporary.values().map(|(_, bytes)| bytes).sum()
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

/// The files of a table, as far as they were found.
pub struct Files {
    source: FileSource,
    pub(crate) format: FileFormat,
    /// Whether folders such as `year=2024` are columns.
    has_folders: bool,
    pub state: Mutex<State>,
}

pub struct State {
    /// The paths that have to be searched for, in their order.
    searches: VecDeque<Matches>,
    /// First come the first ones by their names, for each path. Once all were found, they are in that order.
    pub files: Vec<File>,
    /// Where those of each path start.
    starts: Vec<usize>,
    /// Some of the first ones as a table.
    first: Option<Arc<Table>>,
    /// The first file of all, if others are being searched for since then. It says what the columns are if there are none.
    before: Option<File>,
}

/// What a path stands for.
enum Matches {
    /// Files on this machine are found at once.
    Local(Vec<File>),
    Remote(String, Search),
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
    !is_url(path) && path.contains(['*', '?', '['])
}

impl State {
    fn new(searches: impl IntoIterator<Item = Matches>) -> State {
        let mut state = State { searches: searches.into_iter().collect(), files: vec![], starts: vec![0], first: None, before: None };
        state.add_local();
        state
    }

    /// Adds the files of the next paths, up to one that has to be searched for.
    fn add_local(&mut self) {
        while let Some(Matches::Local(files)) = self.searches.front_mut() {
            self.files.append(files);
            self.next_path();
        }
    }

    fn has_one_path(&self) -> bool {
        self.searches.len() + self.starts.len() == 2
    }

    fn next_path(&mut self) {
        self.searches.pop_front();
        self.starts.push(self.files.len());
    }

    /// Some more files, or `None` if there are no others. If nobody waits for this until it's done, nothing gets lost.
    pub async fn more(&mut self) -> Result<Option<Range<usize>>> {
        let (start, is_only) = (self.files.len(), self.has_one_path());
        while let Some(Matches::Remote(path, search)) = self.searches.front_mut() {
            let more = search.next().await?;
            // Without waiting, that's known sooner.
            let is_over = more.is_none() || search.is_over();
            self.files.extend(more.into_iter().flatten().map(File::Remote));
            if is_over {
                let is_empty = self.starts.last() == Some(&self.files.len());
                // A path on its own may find something elsewhere.
                if is_empty && !is_only {
                    return Err(Error::File(format!("there are no files like `{path}`")));
                }
                self.next_path();
                self.add_local();
            }
            if self.files.len() > start {
                return Ok(Some(start..self.files.len()));
            }
        }
        Ok(None)
    }

    pub fn has_all(&self) -> bool {
        self.searches.is_empty()
    }

    fn remote(&mut self) -> impl Iterator<Item = &mut Search> {
        self.searches.iter_mut().filter_map(|search| if let Matches::Remote(_, search) = search { Some(search) } else { None })
    }

    /// From now on, all files are searched for as fast as possible, because all of them are needed.
    pub fn hurry(&mut self) {
        self.remote().for_each(Search::hurry);
    }

    /// Searches for some more files, although nobody needs them yet.
    pub fn look_ahead(&mut self) {
        self.remote().take(1).for_each(Search::look_ahead);
    }

    /// If there's a single path with folders, whoever searches for it can leave out some of these.
    fn search_of_folders(&mut self) -> Option<&mut Search> {
        let is_only = self.has_one_path();
        self.remote().next().filter(|search| is_only && search.has_folders())
    }

    /// Puts the files of each path in the order of their names. All of them have to be there.
    fn sort(&mut self) {
        let ends = self.starts[1..].iter().copied().chain([self.files.len()]);
        for (start, end) in self.starts.iter().copied().zip(ends) {
            self.files[start..end].sort_by_cached_key(File::name);
        }
    }

    fn names(&self) -> Vec<String> {
        self.files.iter().map(File::name).collect()
    }
}

impl Files {
    fn unknown(&self) -> Error {
        nothing(&self.source)
    }

    /// Whether all files say together what the columns are.
    pub(crate) fn are_by_name(&self) -> bool {
        self.source.options.by_name == Some(true)
    }

    fn columns_of(&self) -> ColumnsOf {
        if self.are_by_name() { ColumnsOf::All } else { ColumnsOf::First }
    }

    fn can_be_several(&self) -> bool {
        self.source.paths.len() > 1 || has_wildcard(&self.source.paths[0])
    }

    fn folders(&self, names: &[String]) -> Folders {
        let folders = if self.has_folders { Folders::of(names.iter().map(|name| &name[..])) } else { Folders::default() };
        folders.showing(self.source.options.file_name.as_deref())
    }

    /// Opens files with lines, in this order.
    pub(crate) async fn open_lines(&self, engine: &Engine, files: Vec<File>) -> Result<Vec<LineFile>> {
        let files = match local_paths(&files) {
            Some(paths) => open_all(paths, engine.options.threads, LineFile::open_local).await?,
            None => try_join_all(files.into_iter().map(File::open_lines)).await?,
        };
        try_join_all(files.into_iter().map(|file| file.without_lines(self.source.options.skip))).await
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
            state.sort();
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
        let by_folder = wanted.is_none() && state.search_of_folders().is_some();
        let ahead = ahead && !by_folder;
        if ahead {
            state.hurry();
        }
        let folders = self.folders(&state.names());
        if by_folder && let Some(search) = state.search_of_folders() {
            let (table, ()) = tokio::try_join!(engine.open_files(self, &files, folders), search.find_first_folders())?;
            let table = Arc::new(table);
            state.first = Some(table.clone());
            return Ok(table);
        }
        let mut opening = std::pin::pin!(engine.open_files(self, &files, folders));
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
            && self.source.paths.len() == 1
        {
            let (sender, found) = unbounded_channel();
            let folders = (!self.has_folders).then(Folders::default);
            let open = ParquetTable::open(found, true, self.columns_of(), folders, engine.memory_for_files(), engine.options.time_zone, engine.options.parts.rows);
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
            let shown = self.source.options.file_name.as_deref();
            return Ok(Arc::new(if shown.is_some() { table.with_folders(table.folders().showing(shown)) } else { table }.into()));
        }
        while state.more().await?.is_some() {}
        if state.files.is_empty() {
            state.files.extend(state.before.clone());
        }
        if state.files.is_empty() {
            return Err(self.unknown());
        }
        state.sort();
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
            // By their names, the others can also change what the columns are.
            if let Table::Lines(first) = &**first && !self.are_by_name() {
                let known: HashMap<String, &LineFile> = first.line_files().map(|file| (file.name(), file)).collect();
                let others = files.iter().filter(|file| !known.contains_key(&file.name())).cloned().collect();
                let mut others = self.open_lines(engine, others).await?.into_iter();
                let opened = files.iter().map(|file| known.get(&file.name()).map_or_else(|| others.next().expect("the others were opened"), |known| (*known).clone())).collect();
                return Ok(Arc::new(first.with_files(opened, Some(folders)).into()));
            }
        }
        Ok(Arc::new(engine.open_files(self, &files, folders).await?))
    }

    /// Finds out which files a statement needs, given the ones that were found first. On S3, folders without any of them aren't listed. Can only be called once, and then, the files are only for
    /// this statement.
    async fn restrict(&self, wanted: &mut Wanted, mut filters: impl FnMut(&Folders) -> Vec<Vec<Expr>>) -> Result<()> {
        let state = &mut *self.state.lock().await;
        let Some(search) = state.search_of_folders().filter(|_| !wanted.is_all()) else { return Ok(()) };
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
                // Without the others, a column of the files can have that name. And if it's about a column that these don't have, one of the others can have it.
                let names = tables[number].schema();
                if had_name && names.hidden.is_empty() || files.are_by_name() && !statement.only_uses(&names.stored_names()) {
                    tables[number] = files.all(self, &mut Wanted::all(), |_| vec![vec![]]).await?;
                }
            }
        }
        Ok(tables)
    }

    /// Whether a filter can say that some files aren't needed.
    fn may_leave_out(&self, statement: &Statement, found: &[Found]) -> bool {
        let is_about_names = |files: &Files| statement.mentions(&[Folders::default().showing(files.source.options.file_name.as_deref()).file_name()]);
        let is_about_folders = |files: &Files| {
            // The names of the folders can be in the files that match.
            let has_folders = |path: &String| without_query(path).rsplit_once('/').is_some_and(|(folders, _)| has_wildcard(folders) || folders.contains('='));
            files.has_folders && files.source.paths.iter().any(has_folders)
        };
        statement.has_filters() && found.iter().any(|found| matches!(found, Found::Files(files) if files.can_be_several() && (is_about_names(files) || is_about_folders(files))))
    }

    /// What a statement needs of one of its tables. If there's a mistake in the statement, that's everything, and it comes up again later.
    fn wanted(&self, statement: &Statement, tables: &[Arc<Table>], number: usize) -> Wanted {
        let folders = tables[number].folders();
        let first = tables[number].schema().from_names().start;
        let is_about_files = statement.mentions(&[folders.file_name()]) || statement.mentions(&folders.names().collect::<Vec<_>>());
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
        let reads_all = |command: &&Command| command.returns_rows() || matches!(command, Command::Table { .. });
        let statements = later.iter().filter(reads_all).filter_map(Command::statement);
        let needed: HashSet<&String> = statements.filter(|statement| !statement.has_filters() && !statement.may_end_early()).flat_map(|statement| statement.tables()).collect();
        let mut open = |name: &String| match self.find(name, opened, cancel)? {
            Found::Table(table) => Ok(table),
            Found::Files(files) if files.are_by_name() => self.table(name, opened, cancel),
            Found::Files(files) => self.wait_for(files.first(self, Some(&Wanted::all()), needed.contains(name)), cancel),
        };
        statement.tables().iter().map(&mut open).collect()
    }

    /// The files of the only table of a statement, if nothing else needs them. Then what the first ones are like, and which of them it needs.
    pub(crate) fn only_files(&self, statement: &Statement, opened: &mut Opened, cancel: &Cancel) -> Result<Option<GrowingTable>> {
        let [name] = statement.tables() else { return Ok(None) };
        let ends_early = statement.may_end_early();
        if !self.options.starts_early || self.added(name).is_some() || opened.later.contains(name) || !has_wildcard(name) {
            return Ok(None);
        }
        let Found::Files(files) = self.find(name, opened, cancel)? else { return Ok(None) };
        // Footers say what the types are. In other files, they can depend on values that the query doesn't need, so that nobody would notice if they are different.
        let is_uncertain = matches!(files.format, FileFormat::Lines(_)) && !ends_early;
        if files.are_by_name() && (statement.uses_all_columns() || is_uncertain) {
            return Ok(None);
        }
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
                if had_name && first.schema().hidden.is_empty() || files.are_by_name() && !statement.only_uses(&first.certain_names()) {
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
        let temporary = opened.temporary.get(&name.to_lowercase()).map(|(table, _)| table);
        if let Some(table) = temporary.or_else(|| self.added(name)) {
            return Ok(Found::Table(table.clone()));
        }
        if let Some(found) = opened.tables.get(name) {
            return Ok(found.clone());
        }
        let (mut source, known) = match FileSource::of(name) {
            Some(source) => (source, None),
            None => {
                let (file, kind) = self.of_unknown_kind(name, cancel)?.ok_or_else(|| Error::UnknownTable(name.into()))?;
                (FileSource { kind, paths: vec![name.into()], options: FileOptions::default() }, Some(file))
            }
        };
        let search = |path: &String| {
            if let Some(file) = &known {
                return Ok(Matches::Local(vec![File::Remote(file.clone())]));
            }
            if is_url(path) {
                return Ok(Matches::Local(vec![File::Remote(self.web.file(path)?)]));
            }
            if path.starts_with("s3://") {
                return self.wait_for(self.s3.search(path), cancel).map(|search| Matches::Remote(path.clone(), search));
            }
            if !has_wildcard(path) && let Some(pipe) = self.pipe(path)? {
                return Ok(Matches::Local(vec![File::Remote(pipe.storage)]));
            }
            let mut files: Vec<File> = local_files(path).unwrap_or_default().into_iter().map(File::Local).collect();
            // All paths in a list have to be there.
            if files.is_empty() {
                return Err(nothing(&FileSource { paths: vec![path.clone()], ..source.clone() }));
            }
            files.sort_by_cached_key(File::name);
            Ok(Matches::Local(files))
        };
        let state = State::new(source.paths.iter().map(search).collect::<Result<Vec<_>>>()?);
        let has_folders = source.options.folders.unwrap_or(self.options.folders);
        source.options.by_name.get_or_insert(self.options.by_name);
        let found = Found::Files(Arc::new(Files { format: FileFormat::of(&source), source, has_folders, state: Mutex::new(state) }));
        opened.tables.insert(name.into(), found.clone());
        Ok(found)
    }

    /// A file whose name doesn't say what's in there. Its first bytes do.
    fn of_unknown_kind(&self, name: &str, cancel: &Cancel) -> Result<Option<(Arc<dyn Storage>, FileKind)>> {
        if !is_url(name) {
            return Ok(self.pipe(name)?.map(|pipe| (pipe.storage, pipe.kind)));
        }
        let file = self.web.file(name)?;
        let start = async {
            let size = file.size().await?.min(START as u64);
            Ok(file.read(vec![(0..size, vec![0; size as usize])]).await?.swap_remove(0))
        };
        let start = self.wait_for(async { start.await.map_err(|source: std::io::Error| Error::Io { name: name.into(), source }) }, cancel)?;
        Ok(Some((file, kind_of(&start))))
    }

    /// Opens files as a table, with their rows in this order.
    async fn open_files(&self, of: &Files, files: &[File], folders: Folders) -> Result<Table> {
        let zone = self.options.time_zone;
        if let FileFormat::Lines(format) = of.format {
            let opened = of.open_lines(self, files.to_vec()).await?;
            return Ok(LineTable::of_files(opened, Some(folders), format, &self.options.lines, &of.source.options, zone).await?.into());
        }
        if let Some(paths) = local_paths(files) {
            let opener = Opener::new(0);
            let files = open_all(paths, self.options.threads, move |path, buffer| opener.open_local(path, buffer)).await?;
            return Ok(ParquetTable::of_files(files, of.columns_of(), Some(folders), 0, zone, self.options.parts.rows)?.into());
        }
        let remote: Vec<Arc<dyn Storage>> = files.iter().filter_map(|file| if let File::Remote(file) = file { Some(file.clone()) } else { None }).collect();
        if remote.len() < files.len() {
            let opener = Opener::new(self.memory_for_files());
            let files = try_join_all(files.iter().map(|file| file.clone().open_parquet(opener.clone()))).await?;
            return Ok(ParquetTable::of_files(files, of.columns_of(), Some(folders), 0, zone, self.options.parts.rows)?.into());
        }
        let files = found(remote);
        Ok(ParquetTable::open(files, false, of.columns_of(), Some(folders), self.memory_for_files(), zone, self.options.parts.rows).await?.into())
    }
}

/// The error if no file matches.
fn nothing(source: &FileSource) -> Error {
    match &source.paths[..] {
        [path] => Error::UnknownFile(path.clone()),
        paths => Error::File(format!("there are no files like {}", paths.iter().map(|path| format!("`{path}`")).collect::<Vec<_>>().join(", "))),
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
