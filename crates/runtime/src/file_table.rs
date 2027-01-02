//! Tables that are made of files. Everything about the files as a whole is here, once for all formats: the [columns that come from their names](crate::file_columns), which files and pieces a
//! scan needs, the numbers of the rows, and [casts](crate::converted) if a file has other types than the table. A format only knows [what's in them](Table).

use crate::{
    ColumnBuffers, Error, Result, Storage,
    batch::TextKernels,
    chosen::ChosenRows,
    converted::Casts,
    file_columns::{self, FileColumns, Folders},
    from_file::{FromFile, RowLimit},
    late_columns::LateColumns,
    limit::ReadMemory,
    sink::Sink,
    skipping::Known,
    union::SideSink,
    wanted::InFiles,
};
use compiler::{Facts, Later, Scan, Schema, Type};
use extension::{BoxFuture, End, FirstRows, Grouping, Helping, Hints, Memory, NeededFiles, OpenFile, Opener, Other, Part, Preparing, ReadWith, Reader, Reading, Table, Thread};
use std::{
    collections::{BTreeSet, HashSet},
    io,
    ops::Range,
    sync::{Arc, OnceLock, atomic::AtomicUsize},
};

/// One or more files with the same columns.
#[derive(Clone)]
pub struct FileTable {
    contents: Arc<dyn Table>,
    /// The name of the one that says what the columns are.
    first: Arc<str>,
    files: Arc<[Arc<dyn Storage>]>,
    columns: FileColumns,
    /// If not, it's from a [source](Self::without_files).
    pub has_files: bool,
    /// How much memory the files take that were read as a whole.
    pub in_memory: usize,
    /// Pieces that no scan reads, because everything about them is known.
    left_out: Arc<HashSet<usize>>,
    /// Only once somebody asks for it.
    schema: OnceLock<Schema>,
}

/// Files that become a table, with their rows in this order. There's at least one.
pub struct NewFiles {
    pub files: Vec<OpenFile>,
    /// How much memory these take, because they were read as a whole.
    pub in_memory: usize,
    /// The columns that come from their names. Without them, that's up to the names.
    pub folders: Option<Folders>,
}

/// In place of the file of a table that has none.
struct NoFile(String);

impl Storage for NoFile {
    fn name(&self) -> String {
        self.0.clone()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn read_end(&self, _: usize) -> BoxFuture<io::Result<End>> {
        unreachable!("only the table knows how to read it")
    }

    fn read(&self, _: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        unreachable!("only the table knows how to read it")
    }
}

/// The columns that come from the names of files, given these.
fn columns_of(own: &Schema, folders: Option<Folders>, files: &[Arc<dyn Storage>]) -> FileColumns {
    let names = files.iter().map(|file| file.name()).collect::<Vec<_>>();
    FileColumns::new(own.facts.columns.len(), own.names.iter().map(|name| &name[..]), &own.unsupported, folders, &names)
}

impl FileTable {
    /// Lets a format make a table. `like` is one of some of these files that says what the columns are.
    pub async fn open(format: &Arc<dyn Opener>, NewFiles { files, in_memory, folders }: NewFiles, like: Option<&FileTable>) -> Result<FileTable> {
        let storages: Arc<[Arc<dyn Storage>]> = files.iter().map(|file| file.file.clone()).collect();
        let first = like.map_or_else(|| storages[0].name().into(), |like| like.first.clone());
        let contents = format.clone().table(files, like.map(|like| like.contents.clone())).await?;
        let own = contents.schema();
        let columns = columns_of(&own, folders, &storages);
        let table = FileTable { contents, first, files: storages, columns, has_files: true, in_memory, left_out: Default::default(), schema: OnceLock::new() };
        // Nobody has to find that out again.
        table.schema.get_or_init(|| table.with_columns_of_files(own));
        Ok(table)
    }

    /// A table that isn't made of files, such as one from a server. Everything here treats it like a single file with this name, which is somewhere else. `filename` isn't one of its columns.
    pub fn without_files(name: &str, contents: Arc<dyn Table>) -> FileTable {
        let columns = FileColumns::nothing(contents.schema().facts.columns.len());
        FileTable { contents, first: name.into(), files: Arc::new([Arc::new(NoFile(name.into()))]), columns, has_files: false, in_memory: 0, left_out: Default::default(), schema: OnceLock::new() }
    }

    /// More files with the same columns, of which a scan only needs some.
    pub fn more(&self, format: &Arc<dyn Opener>, files: Vec<OpenFile>, reads: &BTreeSet<usize>) -> Result<FileTable> {
        let storages = files.iter().map(|file| file.file.clone()).collect();
        Ok(self.with_contents(format.more(files, &*self.contents, reads)?.ok_or(Error::NeedsAllFiles)?, storages))
    }

    #[cfg(test)]
    pub fn contents<T: Table>(&self) -> Arc<T> {
        let contents: Arc<dyn std::any::Any + Send + Sync> = self.contents.clone();
        contents.downcast().expect("the format has made this")
    }

    /// The same with other files, of which a format has made this.
    fn with_contents(&self, contents: Arc<dyn Table>, files: Arc<[Arc<dyn Storage>]>) -> FileTable {
        let names: Vec<String> = files.iter().map(|file| file.name()).collect();
        FileTable { contents, first: self.first.clone(), files, columns: self.columns.of_files(&names), has_files: self.has_files, in_memory: 0, left_out: Default::default(), schema: OnceLock::new() }
    }

    /// The same files, if the columns of their folders have other types.
    pub fn with_folders(&self, folders: Folders) -> FileTable {
        FileTable { columns: columns_of(&self.contents.schema(), Some(folders), &self.files), schema: OnceLock::new(), ..self.clone() }
    }

    /// The table without these pieces.
    pub fn without(&self, pieces: HashSet<usize>) -> FileTable {
        FileTable { left_out: Arc::new(pieces), ..self.clone() }
    }

    fn known_schema(&self) -> &Schema {
        self.schema.get_or_init(|| self.with_columns_of_files(self.contents.schema()))
    }

    fn with_columns_of_files(&self, mut own: Schema) -> Schema {
        own.facts.columns.extend(self.columns.facts().chain([file_columns::row_numbers(self.files.len(), self.contents.places_in_last())]));
        Schema { folders: self.columns.folders(), hidden: self.columns.hidden(), numbers_rows: true, ..own }
    }

    pub fn schema(&self) -> Schema {
        self.known_schema().clone()
    }

    pub fn facts(&self) -> Facts {
        self.known_schema().facts.clone()
    }

    /// The name of the file that says what the columns are.
    pub fn first(&self) -> &str {
        &self.first
    }

    /// How many columns the files have themselves. The others come after them.
    pub fn count_in_files(&self) -> usize {
        self.columns.count_in_files()
    }

    /// What a scan wants of the files.
    pub fn wanted(&self, scan: &Scan) -> InFiles {
        let types: Vec<Type> = self.known_schema().facts.columns.iter().take(self.count_in_files()).map(|column| column.ty).collect();
        InFiles::new(scan, &types)
    }

    pub fn files(&self) -> &[Arc<dyn Storage>] {
        &self.files
    }

    pub fn names_of_files(&self) -> Vec<String> {
        self.files.iter().map(|file| file.name()).collect()
    }

    /// The names of its columns, but not of those where only other files can say what they are.
    pub fn certain_names(&self) -> Vec<String> {
        let (schema, uncertain) = (self.known_schema(), self.contents.uncertain());
        let own = schema.from_names().start;
        schema.stored_names().into_iter().enumerate().filter(|(number, name)| *number >= own || !uncertain.contains(name)).map(|(_, name)| name).collect()
    }

    /// See [`Storage::held`] and [`Table::held`].
    pub fn held(&self) -> usize {
        self.files.iter().map(|file| file.held()).sum::<usize>() + self.contents.held()
    }

    pub fn is_remote(&self) -> bool {
        self.files.iter().any(|file| file.is_remote())
    }

    pub fn is_repeatable(&self) -> bool {
        self.contents.is_repeatable() && self.files.iter().all(|file| file.is_repeatable())
    }

    /// See [`Options::late_from`](crate::Options::late_from).
    pub fn late_columns(&self, from: u64) -> Option<Arc<dyn Later>> {
        let later = || Arc::new(LateColumns { table: self.contents.clone(), is_remote: self.is_remote(), from });
        (self.known().is_some() && self.is_repeatable()).then(|| later() as _)
    }

    pub fn folders(&self) -> Folders {
        self.columns.all_folders()
    }

    pub fn is_folder(&self, column: usize) -> bool {
        self.columns.is_folder(column)
    }

    /// Whether a column has the [numbers of the rows](file_columns::first_number).
    pub fn numbers_rows(&self, column: usize) -> bool {
        self.columns.has(column) && self.columns.numbers_rows(column)
    }

    /// Which of these columns have another type in a file, or aren't there.
    pub fn other_types(&self, file: usize, mut columns: impl Iterator<Item = usize>) -> Vec<Other> {
        self.contents.other_types(file, &mut columns)
    }

    /// Whether nobody knows where its rows are before they are read, as in CSV and JSON. Finding and converting them takes so much longer than everything else that this hardly matters.
    pub fn is_text(&self) -> bool {
        self.contents.pieces().is_none()
    }

    pub fn most_keys(&self) -> usize {
        self.contents.most_keys()
    }

    /// See [`extension::Table::different`].
    pub fn different(&self, column: usize) -> Option<f64> {
        self.contents.different(column)
    }

    /// See [`extension::Table::is_exact`].
    pub fn is_exact(&self, conditions: &Hints) -> bool {
        self.contents.is_exact(conditions)
    }

    /// See [`extension::Table::grouped`]. Only for a table without files.
    pub fn grouped(&self, wanted: &Grouping) -> Option<FileTable> {
        let groups = self.contents.clone().grouped(wanted)?;
        Some(FileTable::without_files(&format!("groups of {}", self.first), groups))
    }

    /// See [`extension::Table::first_rows`]. Only for a table without files.
    pub fn first_rows(&self, wanted: &FirstRows) -> Option<FileTable> {
        Some(FileTable::without_files(&self.first, self.contents.clone().first_rows(wanted)?))
    }

    /// What one of its columns is called, and the file that says so.
    pub fn name_of(&self, column: usize) -> (String, &str) {
        (self.known_schema().stored_names().swap_remove(column), &self.first)
    }

    /// For each file, whether a scan can need some of its rows, going by their names.
    pub fn needed_files(&self, scan: &Scan) -> Vec<bool> {
        self.columns.needed_files(scan)
    }

    /// Has to be done before [`Self::start`].
    pub(crate) fn prepare<'s>(&self, hints: &'s Hints, memory: &'s dyn Memory) -> Preparing<'s> {
        self.contents.clone().prepare(hints, memory)
    }

    /// Starts to read what a scan needs of the files.
    pub(crate) fn start<'s>(&self, scan: &Scan, with: ReadWith<'s>) -> Reading<'s> {
        // Nobody knows where the first of the chosen rows are.
        let enough = scan.enough.filter(|_| with.chosen.is_none());
        let pieces: Vec<usize> = self.known().into_iter().flat_map(|known| known.needed(scan, enough)).collect();
        let best_pieces = scan.best_first.as_ref().zip(self.known()).map(|(best, known)| known.best_first(&pieces, best));
        if let Some(best) = &with.wanted.hints.best
            && best.is_certain
            && with.chosen.is_none()
        {
            let bounds = best_pieces.iter().flat_map(|(_, bounds)| bounds);
            bounds.enumerate().for_each(|(key, bound)| with.progress.tighten(key, bound.clone()));
        }
        let needed = NeededFiles { files: self.needed_files(scan), pieces, best: best_pieces.map(|(best, _)| best), is_remote: self.is_remote() };
        self.contents.clone().read(needed, with)
    }

    /// Everything that's known about its pieces. `None` if nobody knows what they are.
    pub fn known(&self) -> Option<Known<'_>> {
        self.contents.pieces().map(|table| Known { table, columns: &self.known_schema().facts.columns, of_files: &self.columns, left_out: &self.left_out })
    }

    /// The pieces that a scan can't leave out, if they are known.
    pub fn needed(&self, scan: &Scan) -> impl Iterator<Item = usize> {
        self.known().into_iter().flat_map(|known| known.needed(scan, scan.enough))
    }

    /// About how many rows there are in what a scan can't leave out.
    pub fn needed_rows(&self, scan: &Scan) -> usize {
        let Some(known) = self.known() else { return self.known_schema().facts.estimated_rows.0 };
        self.needed(scan).map(|piece| known.table.pieces()[piece].rows).sum()
    }

    pub fn type_of(&self, column: usize) -> Type {
        self.known_schema().facts.columns[column].ty
    }

    /// Whether several threads couldn't share the work of a scan.
    pub fn is_for_one_thread(&self, scan: &Scan) -> bool {
        if self.known().is_some() { self.needed(scan).nth(1).is_none() } else { self.contents.is_for_one_thread(&self.needed_files(scan)) }
    }

    /// If nobody knows where rows are, a small table with some of them, from many places.
    pub async fn sample(&self) -> Result<Option<FileTable>> {
        Ok(self.contents.clone().sample().await?.map(|(contents, files)| self.with_contents(contents, files)))
    }

    /// See [`RowLimit`].
    pub(crate) fn row_limit<'a>(&'a self, rows: &'a AtomicUsize) -> RowLimit<'a> {
        RowLimit { most: self.known_schema().facts.most_rows, rows, is_known: self.known().is_some(), name: Some(&self.first) }
    }

    /// Lets a reader go through a part for a sink that wants the columns of the table. The reader is only asked for those that are in the file, with the types that they have there. `chosen` are
    /// the rows that are needed, if that's known.
    pub(crate) fn run(
        &self,
        (reader, part): (&dyn Reader, Part),
        (kernels, in_files, casts): (&TextKernels, &InFiles, &Casts),
        chosen: Option<&ChosenRows>,
        (ColumnBuffers { own, outputs }, memory, limit): (&mut ColumnBuffers, &ReadMemory, RowLimit),
        sink: &mut dyn Sink,
        helping: &dyn Helping,
    ) -> Result<()> {
        let (file, of_table) = (part.file, part.of_table.clone());
        let run = |kernels: &TextKernels, in_files: &InFiles, sink: &mut dyn Sink| {
            let chosen = chosen.map(|chosen| chosen.of_morsels(of_table, kernels.columns));
            let thread = Thread { columns: &in_files.wanted.columns, own, memory, helping };
            let mut to = FromFile::new((kernels, in_files), (&self.columns, file), chosen, outputs, (memory, limit), sink);
            reader.run(part, thread, &mut to)?;
            to.finish()
        };
        let Some(cast) = casts.of_file(self, file) else { return run(kernels, in_files, sink) };
        let explain = |column: usize, error: Error| cast.explained(casts.scan, self, file, column, error);
        run(&cast.kernels, &cast.in_files, &mut SideSink::new(&cast.shared, sink, Some(&explain)))
    }
}
