//! Finds the tables of a statement: those that were added to the engine, and otherwise all files that a path such as `hits_*.parquet` matches.
//!
//! With a filter about [folders or `filename`](crate::file_columns), files that nothing needs are never opened, and on S3, folders that nothing needs aren't even listed. Whether a file is
//! needed is only clear once the filters are next to the tables, and for that, the names and types of the columns have to be known. So then, the first files of each table are opened before all
//! others.
//!
//! Many queries don't have to wait until all files were found and opened, see `growing.rs`.

use crate::{
    Cancel, Engine, Error, Result, Table,
    attach::{Attached, Call, shown},
    decompress::START,
    file_columns::{self, Folders},
    growing::GrowingTable,
    kept::{Kept, KeptOf},
    file_table::{FileTable, NewFiles},
    s3::search::Search,
    web::files::is_url,
    opening::Opening,
    storage::Storage,
};
use compiler::{Command, Entry, Expr, Facts, FileOptions, FileSource, Known, Schema, Statement, InSource, filters_of_files, without_query};
use futures_util::future::try_join_all;
use extension::{OpenFile, Opener, grouped, sample::FIRST_FILES};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::{Mutex, mpsc::unbounded_channel};

/// What earlier statements have found and opened, so that it doesn't have to be found and opened again.
pub struct Opened {
    /// By the names of the tables, only for the current script. Files may have changed until the next one.
    tables: HashMap<String, Found>,
    /// What's known about files longer than that.
    pub kept: Arc<Kept>,
    /// Temporary tables by their names in lowercase, and how much memory each one takes.
    pub temporary: HashMap<String, (Arc<Table>, usize)>,
    /// The tables that later statements need.
    pub later: HashSet<String>,
    /// By their names in lowercase.
    pub attached: HashMap<String, Attached>,
    /// If anything was, and only while a script runs.
    pub call: Option<Call>,
}

impl Opened {
    pub fn new(kept: Arc<Kept>) -> Opened {
        Opened { tables: HashMap::new(), kept, temporary: HashMap::new(), later: HashSet::new(), attached: HashMap::new(), call: None }
    }

    /// Returns the tables that nobody needs anymore.
    pub fn end_script(&mut self) -> impl Send + use<> {
        self.kept.end_script();
        std::mem::take(&mut self.tables)
    }

    /// Files may have changed.
    pub fn clear(&mut self) {
        self.tables.clear();
    }

    /// How much memory all temporary tables take. It counts for each statement, whether it uses them or not.
    pub fn stored_bytes(&self) -> usize {
        self.temporary.values().map(|(_, bytes)| bytes).sum()
    }

    /// The same for the disk.
    pub fn bytes_on_disk(&self) -> u64 {
        self.temporary.values().map(|(table, _)| if let Table::Memory(table) = &**table { table.bytes_on_disk() } else { 0 }).sum()
    }
}

#[derive(Clone)]
enum Found {
    Table(Arc<Table>),
    Files(Arc<Files>),
    /// A table of something that was attached, or a query for it.
    InSource(InSource),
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
}

/// The files of a table, as far as they were found.
pub struct Files {
    source: FileSource,
    pub(crate) format: Arc<dyn Opener>,
    /// Whether folders such as `year=2024` are columns.
    has_folders: bool,
    by_name: bool,
    pub(crate) kept: KeptOf,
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
    pub(crate) first: Option<First>,
    /// The first file of all, if others are being searched for since then. It says what the columns are if there are none.
    before: Option<File>,
}

pub(crate) struct First {
    table: Arc<Table>,
    /// As they were opened.
    pub(crate) files: Vec<OpenFile>,
    in_memory: usize,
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
        self.by_name
    }

    fn can_be_several(&self) -> bool {
        self.source.paths.len() > 1 || has_wildcard(&self.source.paths[0])
    }

    fn folders(&self, names: &[String]) -> Folders {
        let folders = if self.has_folders { Folders::of(names.iter().map(|name| &name[..])) } else { Folders::default() };
        folders.showing(self.source.options.file_name.as_deref())
    }

    /// Opens files in this order, and returns how much memory they take.
    async fn open(&self, engine: &Engine, files: Vec<File>) -> Result<(Vec<OpenFile>, usize)> {
        let opening = Opening::new(self.format.clone(), engine.memory_for_files(), self.kept.clone());
        let files = opening.open_all(files, engine.options.threads).await?;
        Ok((files, engine.memory_for_files() - opening.left()))
    }

    /// Opens enough files to know the columns: only the first one, or as many of those that a statement wants as it takes. With `ahead`, others are still being searched for meanwhile.
    async fn first(&self, engine: &Engine, wanted: Option<&Wanted>, ahead: bool) -> Result<Arc<Table>> {
        let state = &mut *self.state.lock().await;
        let most = if self.format.knows_columns() { 1 } else { wanted.map_or(1, |_| FIRST_FILES) };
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
        if let Some(first) = state.first.iter().find(|first| first.table.as_files().names_of_files() == names) {
            return Ok(first.table.clone());
        }
        // If a filter is about folders, the search may start again with only some of them.
        let by_folder = wanted.is_none() && state.search_of_folders().is_some();
        let ahead = ahead && !by_folder;
        if ahead {
            state.hurry();
        }
        let folders = self.folders(&state.names());
        if by_folder && let Some(search) = state.search_of_folders() {
            let (first, ()) = tokio::try_join!(self.open_first(engine, files, folders), search.find_first_folders())?;
            return Ok(state.first.insert(first).table.clone());
        }
        let mut opening = std::pin::pin!(self.open_first(engine, files, folders));
        let first = loop {
            tokio::select! {
                biased;
                first = &mut opening => break first?,
                more = state.more(), if ahead && !state.has_all() => { more?; }
            }
        };
        Ok(state.first.insert(first).table.clone())
    }

    async fn open_first(&self, engine: &Engine, files: Vec<File>, folders: Folders) -> Result<First> {
        let (files, in_memory) = self.open(engine, files).await?;
        let table = self.table(files.clone(), in_memory, folders, None).await?;
        Ok(First { table, files, in_memory })
    }

    /// Makes a table of these files. `like` says what the columns are.
    async fn table(&self, files: Vec<OpenFile>, in_memory: usize, folders: Folders, like: Option<&Arc<Table>>) -> Result<Arc<Table>> {
        let new = NewFiles { files: files.clone(), in_memory, folders: Some(folders.clone()) };
        let make = async { FileTable::open(&self.format, new, like.map(|like| like.as_files())).await.map(Table::from) };
        self.kept.table(&self.source, &files, &folders, like, make).await
    }

    /// All files that a statement wants, as a table. If folders have other types than when the filters were planned, `filters` plans them again.
    async fn all(&self, engine: &Engine, wanted: &mut Wanted, mut filters: impl FnMut(&Folders) -> Vec<Vec<Expr>>) -> Result<Arc<Table>> {
        let state = &mut *self.state.lock().await;
        state.hurry();
        // Without a filter, files are opened while others are still being searched for.
        if state.first.is_none()
            && !state.has_all()
            && wanted.is_all()
            && self.source.paths.len() == 1
        {
            let (sender, found) = unbounded_channel();
            let opening = Opening::new(self.format.clone(), engine.memory_for_files(), self.kept.clone());
            // The others are done once this has dropped the sender.
            let search = async move {
                // Some may have been found before.
                let mut found = Some(0..state.files.len());
                while let Some(more) = found {
                    // Nobody needs the others if opening one of them failed.
                    if state.files[more].iter().any(|file| sender.send(file.clone()).is_err()) {
                        break;
                    }
                    found = state.more().await?;
                }
                Ok(())
            };
            let (_, mut files) = tokio::try_join!(search, opening.open_found(found))?;
            if files.is_empty() {
                return Err(self.unknown());
            }
            files.sort_by_cached_key(|file| file.file.name());
            let folders = self.folders(&files.iter().map(|file| file.file.name()).collect::<Vec<_>>());
            let in_memory = engine.memory_for_files() - opening.left();
            return self.table(files, in_memory, folders, None).await;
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
        let (mut known, mut in_memory, mut like) = (HashMap::new(), 0, None);
        if let Some(first) = &state.first {
            let table = first.table.as_files();
            if table.folders() == folders && table.names_of_files().iter().eq(files.iter().map(File::name).collect::<Vec<_>>().iter()) {
                return Ok(first.table.clone());
            }
            known = first.files.iter().map(|file| (file.file.name(), file)).collect();
            in_memory = first.in_memory;
            // By their names, the others can also change what the columns are.
            like = (!self.are_by_name()).then(|| first.table.clone());
        }
        let others = files.iter().filter(|file| !known.contains_key(&file.name())).cloned().collect();
        let (others, of_others) = self.open(engine, others).await?;
        let mut others = others.into_iter();
        let files = files.iter().map(|file| known.get(&file.name()).map_or_else(|| others.next().expect("the others were opened"), |known| (*known).clone())).collect();
        self.table(files, in_memory + of_others, folders, like.as_ref()).await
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
        let (mut found, mut in_sources) = (found.to_vec(), HashMap::new());
        if self.may_leave_out(statement, &found) {
            // Planning needs to know the columns of all tables.
            for (number, table) in self.open_in_sources(&found, &opened.attached).await? {
                found[number] = Found::Table(table);
            }
            let open = |found: &Found| {
                let found = found.clone();
                async move {
                    match found {
                        Found::Table(table) => Ok(table),
                        Found::Files(files) => files.first(self, None, true).await,
                        Found::InSource(..) => unreachable!("it was opened first"),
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
        let (found, first) = (&found, &first);
        let all = found.iter().zip(&mut wanted).enumerate().map(|(number, (found, wanted))| async move {
            match found {
                Found::Table(table) => Ok(Some(table.clone())),
                Found::InSource(..) => Ok(None),
                Found::Files(files) => {
                    if !wanted.is_all() {
                        files.first(self, Some(wanted), true).await?;
                    }
                    files.all(self, wanted, |folders| self.filters_with(statement, first, number, folders)).await.map(Some)
                }
            }
        });
        let others = async { in_sources.extend(self.open_in_sources(found, &opened.attached).await?); Ok(()) };
        let (tables, ()) = tokio::try_join!(try_join_all(all), others)?;
        let mut tables: Vec<Arc<Table>> = tables.into_iter().enumerate().map(|(number, table)| table.unwrap_or_else(|| in_sources[&number].clone())).collect();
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

    /// Opens the tables that are in something that was attached, by their numbers. Each source gets all of its own ones at once, and all sources at the same time.
    async fn open_in_sources(&self, found: &[Found], attached: &HashMap<String, Attached>) -> Result<Vec<(usize, Arc<Table>)>> {
        let mut by_source = BTreeMap::<&String, Vec<(usize, &InSource)>>::new();
        for (number, found) in found.iter().enumerate() {
            if let Found::InSource(of) = found {
                by_source.entry(&of.source).or_default().push((number, of));
            }
        }
        let open = |(source, tables): (&String, Vec<(usize, &InSource)>)| {
            let opening = attached[source].source.clone().open(tables.iter().map(|(_, of)| of.asked.clone()).collect(), self.options.time_zone);
            let tables: Vec<(usize, String)> = tables.into_iter().map(|(number, of)| (number, shown(of))).collect();
            async move {
                let opened = opening.await?;
                assert_eq!(opened.len(), tables.len(), "a source opens all of its tables, or none");
                Ok::<_, Error>(tables.into_iter().zip(opened).map(|((number, name), table)| (number, Arc::new(FileTable::without_files(&name, table).into()))).collect::<Vec<_>>())
            }
        };
        Ok(try_join_all(by_source.into_iter().map(open)).await?.concat())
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
        let folders = tables[number].as_files().folders();
        let first = tables[number].schema().from_names().start;
        let is_about_files = statement.mentions(&[folders.file_name()]) || statement.mentions(&folders.names().collect::<Vec<_>>());
        let uses = if is_about_files { self.filters_with(statement, tables, number, &folders) } else { vec![vec![]] };
        Wanted { folders, first, uses }
    }

    /// For each time that something reads the table with this number, what has to be true about the names of its files, if the folders have these types.
    fn filters_with(&self, statement: &Statement, tables: &[Arc<Table>], number: usize, folders: &Folders) -> Vec<Vec<Expr>> {
        // The other files can have anything in them.
        let schema = |(other, table): (usize, &Arc<Table>)| {
            let schema = if other == number && *folders != table.as_files().folders() { table.as_files().with_folders(folders.clone()).schema() } else { table.schema() };
            Schema { facts: Facts::unknown(schema.facts.columns.iter().map(|column| column.ty)), ..schema }
        };
        let schemas: Vec<Schema> = tables.iter().enumerate().map(schema).collect();
        let columns: Vec<Range<usize>> = schemas.iter().map(Schema::from_names).collect();
        let statement = statement.clone();
        filters_of_files(&|known: &Known| statement.program(&schemas, known), &columns, &self.options.optimizer).map_or(vec![vec![]], |mut filters| filters.swap_remove(number))
    }

    /// The same as [`Self::tables_of`] for a view that's only checked. If no statement after it needs all files of a table, the first ones are enough to know the columns.
    pub(crate) fn tables_of_view(&self, statement: &Statement, later: &VecDeque<Entry>, opened: &mut Opened, cancel: &Cancel) -> Result<Vec<Arc<Table>>> {
        let reads_all = |command: &&Command| command.returns_rows() || matches!(command, Command::Table { .. });
        let statements = later.iter().map(|entry| &entry.command).filter(reads_all).filter_map(Command::statement);
        let needed: HashSet<&String> = statements.filter(|statement| !statement.has_filters() && !statement.may_end_early()).flat_map(|statement| statement.tables()).collect();
        let mut open = |name: &String| match self.find(name, opened, cancel)? {
            Found::Table(table) => Ok(table),
            found @ Found::InSource(..) => self.open_one(found, opened, cancel),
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
        let is_uncertain = !files.format.knows_columns() && !ends_early;
        if files.are_by_name() && (statement.uses_all_columns() || is_uncertain) {
            return Ok(None);
        }
        self.wait_for(
            async {
                let may_leave_out = self.may_leave_out(statement, &[Found::Files(files.clone())]);
                let is_worth_it = {
                    let state = &mut *files.state.lock().await;
                    // Opening large files doesn't take long compared to reading them, and then more is known about all of them. If the first one was opened alone, that would take longer.
                    if files.format.knows_columns() && !ends_early && !may_leave_out && !state.has_all() {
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
                if had_name && first.schema().hidden.is_empty() || files.are_by_name() && !statement.only_uses(&first.as_files().certain_names()) {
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
            found @ Found::InSource(..) => self.open_one(found, opened, cancel),
            Found::Files(files) => {
                opened.tables.remove(name);
                self.wait_for(files.all(self, &mut Wanted::all(), |_| vec![vec![]]), cancel)
            }
        }
    }

    /// A single table of something that was attached.
    fn open_one(&self, found: Found, opened: &Opened, cancel: &Cancel) -> Result<Arc<Table>> {
        let tables = self.wait_for(self.open_in_sources(&[found], &opened.attached), cancel)?;
        Ok(tables.into_iter().next().expect("it has asked for one").1)
    }

    fn find(&self, name: &str, opened: &mut Opened, cancel: &Cancel) -> Result<Found> {
        if let Some(of) = InSource::of(name)
            && let Some(attached) = opened.attached.get(&of.source)
        {
            attached.check(&of)?;
            return Ok(Found::InSource(of));
        }
        let temporary = opened.temporary.get(&name.to_lowercase()).map(|(table, _)| table);
        if let Some(table) = temporary.or_else(|| self.added(name)) {
            return Ok(Found::Table(table.clone()));
        }
        if let Some(found) = opened.tables.get(name) {
            return Ok(found.clone());
        }
        let (source, known) = match FileSource::of(name, &self.formats) {
            Some(source) => (source, None),
            None => {
                let (file, format) = self.of_unknown_format(name, cancel)?.ok_or_else(|| self.unknown(name))?;
                let format = format.ok_or_else(|| Error::File(format!("{name}: this file starts like none that we can read")))?;
                (FileSource { format, paths: vec![name.into()], options: FileOptions::default() }, Some(file))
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
        let by_name = source.options.by_name.unwrap_or(self.options.by_name);
        let kept = KeptOf::new(opened.kept.clone(), &source, by_name);
        let found = Found::Files(Arc::new(Files { format: self.opener_for(&source), source, has_folders, by_name, kept, state: Mutex::new(state) }));
        opened.tables.insert(name.into(), found.clone());
        Ok(found)
    }

    /// The error if something is neither a table nor a file with a format that we have.
    fn unknown(&self, name: &str) -> Error {
        if !Path::new(name).is_file() {
            // A view can be about something that was detached since then.
            return Error::UnknownTable(InSource::of(name).map_or(name.into(), |of| shown(&of)));
        }
        let endings: Vec<String> = self.formats.iter().flat_map(|format| format.names().endings).map(|ending| format!(".{ending}")).collect();
        if endings.is_empty() {
            return Error::File(format!("`{name}` is a file, but this engine has no file formats"));
        }
        Error::File(format!("`{name}` is a file, but there's no format for its ending. There are some for {}", endings.join(", ")))
    }

    /// A file whose name doesn't say what's in there. Its first bytes do, if there's a format for them.
    fn of_unknown_format(&self, name: &str, cancel: &Cancel) -> Result<Option<(Arc<dyn Storage>, Option<&'static str>)>> {
        if !is_url(name) {
            return Ok(self.pipe(name)?.map(|pipe| (pipe.storage, pipe.format)));
        }
        let file = self.web.file(name)?;
        let start = async {
            let size = file.size().await?.min(START as u64);
            Ok(file.read(vec![(0..size, vec![0; size as usize])]).await?.swap_remove(0))
        };
        let start = self.wait_for(async { start.await.map_err(|source: std::io::Error| Error::Io { name: name.into(), source }) }, cancel)?;
        Ok(Some((file, self.recognize(&start))))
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
