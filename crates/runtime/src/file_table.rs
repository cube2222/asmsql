//! Tables that are made of files. Everything about the files as a whole is here, once for all formats: the [columns that come from their names](crate::file_columns), which files and pieces a
//! scan needs, the numbers of the rows, and [casts](crate::converted) if a file has other types than the table. A format only knows [what's in them](Contents).

use crate::{
    ColumnBuffers, Error, Result, Storage,
    batch::TextKernels,
    chosen::ChosenRows,
    converted::{Casts, Other},
    file_columns::{self, FileColumns, Folders},
    formats::TableOpener,
    from_file::FromFile,
    limit::ReadMemory,
    lines::{LineFile, LineTable},
    parquet::ParquetTable,
    reader::{Helping, Part, ReadWith, Reader, Reading},
    sink::Sink,
    skipping::{Known, Pieces},
    union::SideSink,
    wanted::InFiles,
};
use compiler::{Facts, Scan, Schema, Type};
use extension::OpenFile;
use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};

/// One or more files with the same columns.
#[derive(Clone)]
pub struct FileTable {
    pub contents: Contents,
    files: Arc<[Arc<dyn Storage>]>,
    columns: FileColumns,
    /// How much memory the files take that were read as a whole.
    pub in_memory: usize,
    /// Pieces that no scan reads, because everything about them is known.
    left_out: Arc<HashSet<usize>>,
    /// Only once somebody asks for it.
    schema: OnceLock<Schema>,
}

/// What a format has made of the files. Columns that come from their names aren't a part of it.
#[derive(Clone)]
pub enum Contents {
    Parquet(ParquetTable),
    Lines(LineTable),
}

/// Files that become a table, with their rows in this order. There's at least one.
pub struct NewFiles {
    pub files: Vec<OpenFile>,
    /// How much memory these take, because they were read as a whole.
    pub in_memory: usize,
    /// The columns that come from their names. Without them, that's up to the names.
    pub folders: Option<Folders>,
}

impl Contents {
    /// What its columns are, and what's known about them.
    fn schema(&self) -> Schema {
        match self {
            Contents::Parquet(table) => table.schema(),
            Contents::Lines(table) => table.schema(),
        }
    }

    /// The columns that come from the names of files, given these.
    fn columns_of(&self, folders: Option<Folders>, files: &[Arc<dyn Storage>]) -> FileColumns {
        let names = files.iter().map(|file| file.name()).collect::<Vec<_>>();
        let (count, own, unsupported) = match self {
            Contents::Parquet(table) => table.names(),
            Contents::Lines(table) => (table.names().len(), table.names(), &[][..]),
        };
        FileColumns::new(count, own.iter().map(|name| &name[..]), unsupported, folders, &names)
    }

    /// Of one of its own columns.
    pub fn name_of(&self, column: usize) -> &str {
        match self {
            Contents::Parquet(table) => table.name_of(column),
            Contents::Lines(table) => &table.names()[column],
        }
    }

    /// The name of the file that says what the columns are.
    pub fn first(&self) -> &str {
        match self {
            Contents::Parquet(table) => table.first(),
            Contents::Lines(table) => table.first(),
        }
    }

    /// How many [places](extension::ReadBatch::places) for rows the last file has at most.
    fn places_in_last(&self) -> usize {
        match self {
            Contents::Parquet(table) => table.places_in_last(),
            Contents::Lines(table) => table.places_in_last(),
        }
    }

    /// Its pieces, if they are known.
    fn pieces(&self) -> Option<&dyn Pieces> {
        match self {
            Contents::Parquet(table) => Some(table),
            Contents::Lines(_) => None,
        }
    }

    /// Which of these columns have another type in a file, or aren't there.
    pub fn other_types(&self, file: usize, columns: impl Iterator<Item = usize>) -> Vec<Other> {
        match self {
            Contents::Parquet(table) => table.other_types(file, columns),
            // They're read as what the table says.
            Contents::Lines(_) => vec![],
        }
    }

    /// Whether finding and converting fields takes so much longer than everything else that this hardly matters.
    pub fn is_text(&self) -> bool {
        matches!(self, Contents::Lines(_))
    }

    /// Whether it can read decimals of 38 digits as numbers of 128 bits.
    pub fn has_large_decimals(&self) -> bool {
        matches!(self, Contents::Parquet(_))
    }

    /// The names of columns where only other files can say what they are.
    fn uncertain(&self) -> &[String] {
        match self {
            Contents::Parquet(_) => &[],
            Contents::Lines(table) => table.uncertain(),
        }
    }
}

impl FileTable {
    /// Lets a format make a table. `like` is one of some of these files that says what the columns are.
    pub async fn open(format: &Arc<dyn TableOpener>, NewFiles { files, in_memory, folders }: NewFiles, like: Option<&FileTable>) -> Result<FileTable> {
        let storages: Arc<[Arc<dyn Storage>]> = files.iter().map(|file| file.file.clone()).collect();
        let contents = format.clone().table(files, like.map(|like| like.contents.clone())).await?;
        let columns = contents.columns_of(folders, &storages);
        Ok(FileTable { contents, files: storages, columns, in_memory, left_out: Default::default(), schema: OnceLock::new() })
    }

    /// The same with other files, of which a format has made this.
    pub fn with_contents(&self, contents: Contents, files: Arc<[Arc<dyn Storage>]>) -> FileTable {
        let names: Vec<String> = files.iter().map(|file| file.name()).collect();
        FileTable { contents, files, columns: self.columns.of_files(&names), in_memory: 0, left_out: Default::default(), schema: OnceLock::new() }
    }

    /// The same files, if the columns of their folders have other types.
    pub fn with_folders(&self, folders: Folders) -> FileTable {
        FileTable { columns: self.contents.columns_of(Some(folders), &self.files), schema: OnceLock::new(), ..self.clone() }
    }

    /// The table without these pieces.
    pub fn without(&self, pieces: HashSet<usize>) -> FileTable {
        FileTable { left_out: Arc::new(pieces), ..self.clone() }
    }

    fn known_schema(&self) -> &Schema {
        self.schema.get_or_init(|| {
            let mut schema = self.contents.schema();
            schema.facts.columns.extend(self.columns.facts().chain([file_columns::row_numbers(self.files.len(), self.contents.places_in_last())]));
            Schema { folders: self.columns.folders(), hidden: self.columns.hidden(), numbers_rows: true, ..schema }
        })
    }

    pub fn schema(&self) -> Schema {
        self.known_schema().clone()
    }

    pub fn facts(&self) -> Facts {
        self.known_schema().facts.clone()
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

    /// See [`Storage::held`].
    pub fn held(&self) -> usize {
        self.files.iter().map(|file| file.held()).sum()
    }

    pub fn is_remote(&self) -> bool {
        self.files.iter().any(|file| file.is_remote())
    }

    pub fn is_repeatable(&self) -> bool {
        self.files.iter().all(|file| file.is_repeatable())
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

    /// For each file, whether a scan can need some of its rows, going by their names.
    pub fn needed_files(&self, scan: &Scan) -> Vec<bool> {
        self.columns.needed_files(scan)
    }

    /// Starts to read the files.
    pub(crate) fn start<'s>(&self, with: ReadWith<'s>) -> Reading<'s> {
        match &self.contents {
            Contents::Parquet(table) => table.read(self, with),
            Contents::Lines(table) => table.read(self, with),
        }
    }

    /// Everything that's known about its pieces. `None` if nobody knows what they are.
    pub fn known(&self) -> Option<Known<'_>> {
        self.contents.pieces().map(|table| Known { table, of_files: &self.columns, left_out: &self.left_out })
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
        match &self.contents {
            Contents::Parquet(_) => self.needed(scan).nth(1).is_none(),
            Contents::Lines(table) => table.has_one_piece(&self.needed_files(scan)),
        }
    }

    /// If nobody knows where rows are, a small table with some of them, from many places.
    pub async fn sample(&self) -> Result<Option<FileTable>> {
        let Contents::Lines(table) = &self.contents else { return Ok(None) };
        let sample = table.sample().await?;
        let files = sample.line_files().iter().map(LineFile::storage).collect();
        Ok(Some(self.with_contents(Contents::Lines(sample), files)))
    }

    /// Lets a reader go through a part for a sink that wants the columns of the table. The reader is only asked for those that are in the file, with the types that they have there. `chosen` are
    /// the rows that are needed, if that's known.
    pub(crate) fn run(
        &self,
        (reader, part): (&dyn Reader, Part),
        (kernels, in_files, casts): (&TextKernels, &InFiles, &Casts),
        chosen: Option<&ChosenRows>,
        (ColumnBuffers { own, outputs }, memory): (&mut ColumnBuffers, &ReadMemory),
        sink: &mut dyn Sink,
        helping: &Helping,
    ) -> Result<()> {
        let (file, pieces) = (part.file, part.pieces.clone());
        let run = |kernels: &TextKernels, in_files: &InFiles, sink: &mut dyn Sink| {
            let chosen = chosen.map(|chosen| chosen.of_morsels(pieces, kernels.columns));
            reader.run(part, own, memory, &mut FromFile::new((kernels, in_files), (&self.columns, file), chosen, outputs, memory, sink), helping)
        };
        let Some(cast) = casts.of_file(self, file) else { return run(kernels, in_files, sink) };
        let explain = |column: usize, error: Error| cast.explained(casts.scan, self, file, column, error);
        run(&cast.kernels, &cast.in_files, &mut SideSink::new(&cast.shared, sink, Some(&explain)))
    }
}
