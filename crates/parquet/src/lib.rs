//! Tables in Parquet files.

mod answers;
mod arrow;
mod column;
mod content;
mod headers;
mod index;
mod item_texts;
mod key_first;
mod lists;
mod metadata;
mod pages;
mod parts;
mod present;
mod runs;
mod search;
mod strings;
mod text;
mod thrift;
mod vectors;
mod wide;

use answers::Questions;
use column::{Buffers as ColumnBuffers, ColumnReader};
use content::{PADDING, PageBuffer};
use item_texts::{ItemBuffers, ItemTexts};
use index::{GAP, Loaded, OfColumn, PageFilter, Stretch};
use key_first::{Blocks, KeyFirst};
pub use parts::PartOptions;
use parts::{Opening, Part, Sharing, Work};
use lists::{ListBuffers, ListReader, Values};
use metadata::{ColumnContent, FileColumn, HasLevels, Leaf, Metadata, Nesting, PartOfColumn, Page, Physical, Presence, RowGroup, Schemas, TAIL, footer_len};
use futures_util::{FutureExt, StreamExt, future, stream::{self, BoxStream, Stream}};
use present::{PresentBuffers, PresentReader, PresentValues};
use runs::Definition;
use search::Searches;
use kernels::generate::{decode::Conversion, lists::values_of};
use extension::{
    BATCH, BestPieces, BoxFuture, Chosen, ColumnBatch, Counted, End, Error, Facts, Fetch, Fetched, FileBytes, FileFormat, GivenOption, InPieces, ListPart, ListQuestion,
    ListValue, ListValues, Names, NeededFiles, NewTable, NumberDictionary, OpenFile, Opener, Other, PassOn, Piece, Pieces, Progress, ReadBatch, ReadMemory, ReadWith,
    Reader, Reading, Result, START_MEMORY, Schema, SeveralFiles, Start, Statistics, Storage, StoredColumn, StructFields, Table, TableColumns, Thread, Type, USUAL_END,
    UnsupportedColumn, Values as ColumnValues, Wanted, WantedColumn, WrongOption, Zone, grouped, reading, require, sample,
};
use std::{
    any::Any,
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    future::ready,
    ops::{Index, Range},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use text::{TextBuffers, TextReader};
use vectors::{VectorBuffers, VectorReader};
use wide::{WideKind, kind_of};

/// Buffers for reading a column, which are reused for all morsels.
#[derive(Default)]
pub struct Buffers {
    numbers: ColumnBuffers,
    text: TextBuffers,
    items: ItemBuffers,
    lists: ListBuffers,
    vectors: VectorBuffers,
    present: PresentBuffers,
    /// The dictionary, if somebody has looked at it before the column is read.
    dictionary: PageBuffer,
    /// For the headers of its pages, and for everything that doesn't depend on the file.
    pages: Counted,
    fixed: Counted,
}

/// About how much everything takes that a thread keeps for a column, whatever is in the file: the values of a batch in all forms that they have on the way.
const FIXED: usize = 100 << 10;

/// The same for a column with almost nothing in it. Buffers for pages have some room that nothing is ever written to, see [`PageBuffer`](content::PageBuffer).
const LEAST: usize = 512 << 10;

/// How much a thread has at the same time of a column that's larger than that. Most writers start a new page after 1 MB, there's usually a dictionary, and texts keep
/// their pages until the end of a batch.
const MOST_AT_ONCE: usize = 3 << 20;

/// What may say which parts of a file nobody needs, besides the smallest and largest values in its footer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SkipOptions {
    pub filters: bool,
    pub dictionaries: bool,
    pub indexes: bool,
    /// Reads what decides about the order before everything else, if only the best rows are needed.
    pub keys: bool,
    /// Asks them even if what they save is small, for tests with small files.
    pub always: bool,
}

impl Default for SkipOptions {
    fn default() -> Self {
        SkipOptions { filters: true, dictionaries: true, indexes: true, keys: true, always: false }
    }
}

impl SkipOptions {
    /// What [`SkipOptions::without`] knows.
    pub const NAMES: [&str; 4] = ["asking Bloom filters", "asking dictionaries", "reading page indexes", "reading keys first"];

    /// Leaves out one of them. Returns whether there's one with this name.
    pub fn without(&mut self, name: &str) -> bool {
        let Some(number) = Self::NAMES.iter().position(|other| *other == name) else { return false };
        *[&mut self.filters, &mut self.dictionaries, &mut self.indexes, &mut self.keys][number] = false;
        true
    }
}

/// How a scan finds out what it doesn't have to read.
#[derive(Clone, Default)]
struct Skipping {
    searches: Option<Arc<Searches>>,
    pages: Option<Arc<PageFilter>>,
    keys: Option<Arc<KeyFirst>>,
    /// Whether only the pages with needed rows are fetched, if the file isn't in memory.
    fetches_less: bool,
    always: bool,
    /// How many bytes that saved.
    unread: Arc<AtomicUsize>,
}

impl Skipping {
    /// A sample shouldn't have only the parts that have a match, and with chosen rows, everything is known. Somewhere else, reading one column after the other takes longer than what it saves. The key is
    /// read again with the other columns.
    pub fn new(table: &ParquetTable, ReadWith { wanted, chosen, is_sample, .. }: &ReadWith, is_remote: bool) -> Self {
        let (is_known, options) = (*is_sample || chosen.is_some(), table.options.skip);
        let searches = if is_known { None } else { Searches::new(table, &wanted.hints, options) };
        let pages = if is_known || !options.indexes { None } else { PageFilter::new(table, &wanted.hints) };
        let has_index = pages.as_ref().is_some_and(PageFilter::has_order);
        let reads_once = || table.files.iter().any(|file| !file.storage.is_repeatable());
        let keys = if is_known || !options.keys || !options.indexes || is_remote || has_index || reads_once() { None } else { KeyFirst::new(table, &wanted.hints, &numbers(wanted), options.always) };
        Skipping { searches: searches.map(Arc::new), pages: pages.map(Arc::new), keys: keys.map(Arc::new), fetches_less: options.indexes, always: options.always, unread: Arc::default() }
    }

    /// For the record of a statement: what it has found out.
    pub fn results(&self) -> impl Iterator<Item = String> {
        let of_searches = self.searches.as_ref().and_then(|searches| searches.result());
        let unread = self.unread.load(Relaxed);
        let unread = (unread > 0).then(|| format!("{:.1} MB weren't read, because it's known which pages have the rows", unread as f64 / 1e6));
        of_searches.into_iter().chain(self.pages.as_ref().and_then(|pages| pages.result())).chain(self.keys.as_ref().and_then(|keys| keys.result())).chain(unread)
    }
}

/// One or more files. They can have their columns in a different order.
#[derive(Clone)]
pub struct ParquetTable {
    /// See [`SeveralFiles::by_name`].
    by_name: bool,
    files: Arc<Vec<ParquetFile>>,
    /// Those of structs come right after each other, see [`Type::stored_types`].
    columns: Arc<Vec<TableColumn>>,
    /// What the table's columns are called, where a struct is a single one, and the types of these by their numbers.
    names: Vec<String>,
    composite: BTreeMap<usize, Type>,
    unsupported: Vec<UnsupportedColumn>,
    /// Its row groups, and the number of the first one in each file.
    pieces: Arc<[Piece]>,
    first_pieces: Arc<[usize]>,
    /// See [`PartOptions::rows`].
    rows_of_part: usize,
    options: ParquetOptions,
}

struct TableColumn {
    name: String,
    ty: Type,
    files: InFiles,
}

/// What a column is like in each file.
#[derive(Default)]
struct InFiles {
    /// One for each schema. Nearly always, that's a single one.
    kinds: Vec<InFile>,
    /// Which one a file has.
    of_file: Arc<[u32]>,
}

impl Index<usize> for InFiles {
    type Output = InFile;

    fn index(&self, file: usize) -> &InFile {
        &self.kinds[self.of_file[file] as usize]
    }
}

/// One file for each different schema, and which one each of them has.
fn schemas(files: &[ParquetFile]) -> (Vec<ParquetFile>, Arc<[u32]>) {
    let mut different: Vec<ParquetFile> = vec![];
    let of_file = files.iter().map(|file| {
        let known = different.iter().position(|other| other.metadata.schema.is_same(&file.metadata.schema));
        known.unwrap_or_else(|| {
            different.push(file.clone());
            different.len() - 1
        }) as u32
    });
    let of_file = of_file.collect();
    (different, of_file)
}

#[derive(Clone)]
enum InFile {
    Values {
        /// Its number among all columns of the file with values.
        leaf: usize,
        physical: Physical,
        conversion: Option<Conversion>,
        /// The definition level of a value, or 0 if there are no nulls. Writers may declare a column as required in just those files where that's the case.
        level: u8,
        /// Only for lists. The same goes for their values.
        nesting: Option<Nesting>,
    },
    /// Whether a struct is there. If it's in lists, these are lists of that.
    Presence(Presence),
    /// Values of one type that become the one of the table when they are read. They are never compared with anything before that.
    Converted { own: Box<InFile>, from: Type, to: Type },
    /// The file doesn't have it, so all of its values are null.
    Missing,
}

impl InFile {
    fn of_leaf(Leaf { number, physical, conversion, level, nesting, .. }: &Leaf) -> InFile {
        InFile::Values { leaf: *number, physical: *physical, conversion: *conversion, level: *level, nesting: nesting.clone() }
    }

    /// If the values become another type, the ones before that.
    fn own(&self) -> &InFile {
        if let InFile::Converted { own, .. } = self { own } else { self }
    }

    /// The column of the file with that. For whether a struct is there, it's one of these if possible.
    fn leaf_among(&self, read: &[usize]) -> Option<usize> {
        match self.own() {
            InFile::Values { leaf, .. } => Some(*leaf),
            InFile::Presence(presence) => Some(presence.leaf_among(read)),
            InFile::Missing => None,
            InFile::Converted { .. } => unreachable!("it's only converted once"),
        }
    }

    fn leaf(&self) -> Option<usize> {
        self.leaf_among(&[])
    }

    /// What the footer says about it in a row group, if the table has this type for it. This is always inlined, because every query needs that for all columns in all row groups.
    #[inline(always)]
    fn statistics<'f>(&self, group: &RowGroup, metadata: &'f Metadata, ty: Type) -> Statistics<'f> {
        let InFile::Values { leaf, level, .. } = self else { return self.other_statistics(group, metadata, ty) };
        let known = metadata.statistics(group, *leaf, ty);
        // Most writers declare all columns as optional, so the footer often knows better.
        if *level == 0 { Statistics { nulls: Some(0), ..known } } else { known }
    }

    fn other_statistics<'f>(&self, group: &RowGroup, metadata: &'f Metadata, ty: Type) -> Statistics<'f> {
        match self {
            InFile::Values { .. } => self.statistics(group, metadata, ty),
            InFile::Presence(presence) => {
                let nulls = (!presence.can_be_missing(group, metadata)).then_some(0);
                // Unless it's in lists, there's a single number for all that are there.
                let number = presence.lists.is_empty().then_some(1);
                Statistics { min: number, max: number, nulls, ..Statistics::default() }
            }
            InFile::Missing => Statistics::only_nulls(group.rows),
            InFile::Converted { own, from, to } => own.statistics(group, metadata, from.without_small()).converted(*from, *to),
        }
    }
}

impl Presence {
    /// Without a struct, all of its fields are null.
    fn can_be_missing(&self, group: &RowGroup, metadata: &Metadata) -> bool {
        if let Some(outermost) = self.lists.first() {
            return outermost.present > 0;
        }
        let can_be_null = |leaf: usize| metadata.statistics(group, leaf, Type::Boolean).can_have_nulls();
        self.level > 0 && self.leaves.iter().all(|(leaf, _, lists)| *lists > 0 || can_be_null(*leaf))
    }

    /// The number of the column that's the fastest to read. If one of them is read anyway, it's that one.
    fn leaf_among(&self, read: &[usize]) -> usize {
        self.leaves.iter().min_by_key(|(leaf, _, lists)| (*lists as usize > self.lists.len(), !read.contains(leaf))).expect("a struct has fields").0
    }
}

#[derive(Clone)]
pub struct ParquetFile {
    storage: Arc<dyn Storage>,
    metadata: Arc<Metadata>,
}

/// The columns of a file for [`SeveralFiles`], and all that are stored for them.
struct OfSchema {
    columns: Vec<extension::FileColumn>,
    stored: Vec<InFile>,
}

impl OfSchema {
    fn new(file: &ParquetFile, zone: Zone) -> Self {
        let mut stored = vec![];
        let columns = file.metadata.schema.columns.iter().map(|column| {
            let ty = column.content.as_ref().map(|content| content.ty(0, zone)).map_err(|reason| reason.to_string());
            if let Ok(content) = &column.content {
                content.add_stored(&mut stored);
            }
            extension::FileColumn { name: column.name.clone(), ty }
        });
        OfSchema { columns: columns.collect(), stored }
    }

    /// What a column of the table is in this file.
    fn of(&self, in_file: extension::InFile) -> InFile {
        match in_file {
            extension::InFile::Same(number) => self.stored[number].clone(),
            extension::InFile::Converted { number, from, to } => InFile::Converted { own: Box::new(self.stored[number].clone()), from, to },
            extension::InFile::Missing => InFile::Missing,
        }
    }
}

/// The schemas of some files, with the name of the first one that has each of them.
fn several<'s>(files: &[ParquetFile], schemas: &'s [OfSchema], by_name: bool) -> SeveralFiles<'s> {
    SeveralFiles { files: files.iter().zip(schemas).map(|(file, of)| (file.storage.name(), &of.columns[..])).collect(), by_name }
}

impl ColumnContent {
    /// Its type in SQL, without this many lists around it. Timestamps are shown in this time zone.
    fn ty(&self, outside: usize, zone: Zone) -> Type {
        let in_lists = |ty: Type, lists: usize| (outside..lists).fold(ty, |ty, _| Type::list(ty));
        match self {
            ColumnContent::Values(Leaf { ty, declared, .. }) => {
                let ty = if declared.without_small() == *ty { *declared } else { *ty };
                (0..outside).fold(ty.with_other_zone(zone), |ty, _| values_of(ty).expect("it's in as many lists"))
            }
            ColumnContent::Struct { is_there: Presence { lists, .. }, fields } => {
                let mut all = StructFields { fields: vec![], unsupported: vec![] };
                for FileColumn { name, content } in fields {
                    match content {
                        Ok(content) => all.fields.push((name.clone(), content.ty(lists.len(), zone))),
                        Err(reason) => all.unsupported.push((name.clone(), reason.to_string())),
                    }
                }
                in_lists(Type::of_fields(all), lists.len())
            }
            ColumnContent::Map { lists, entries } => {
                let [key, value] = [0, 1].map(|number| entries[number].content.as_ref().expect("it was checked before").ty(lists + 1, zone));
                in_lists(Type::map(key, value), *lists)
            }
        }
    }

    /// Adds everything that's [stored](Type::stored_types) for it.
    fn add_stored(&self, to: &mut Vec<InFile>) {
        let parts = match self {
            ColumnContent::Values(leaf) => return to.push(InFile::of_leaf(leaf)),
            ColumnContent::Struct { is_there, fields } => {
                to.push(InFile::Presence(is_there.clone()));
                fields
            }
            ColumnContent::Map { entries, .. } => entries,
        };
        parts.iter().filter_map(|part| part.content.as_ref().ok()).for_each(|content| content.add_stored(to));
    }
}

/// A row group, or some parts of it.
#[derive(Clone)]
pub struct Morsel {
    /// The number of its first part.
    number: usize,
    /// The number that this one has among all parts of the table, also those that are skipped.
    place: usize,
    pub file: usize,
    row_group: usize,
    /// If only some parts are left, and everything about them is known.
    parts: Option<VecDeque<Part>>,
    /// If that's known already, the only rows that are needed.
    places: Option<Vec<Stretch>>,
    is_sample: bool,
    /// What was fetched of each column of the file, unless that's all of them.
    fetched: Option<Arc<Vec<OfColumn>>>,
    /// See [`Fetch::least`].
    least: Vec<Start>,
    /// Whether none of its rows can pass, and it has no data. It still has its number, because others may wait for that.
    is_ruled_out: bool,
}

/// How many row groups have their Bloom filters read at the same time, ahead of the others.
const ASKED_AT_ONCE: usize = 64;

#[derive(Default)]
pub struct ParquetFormat {
    pub options: ParquetOptions,
}

#[derive(Clone, Copy, Default)]
pub struct ParquetOptions {
    pub parts: PartOptions,
    pub skip: SkipOptions,
}

const NAMES: Names = Names { name: "parquet", endings: &["parquet"], can_be_compressed: false, functions: &["read_parquet", "parquet_scan"], options: &[("binary_as_string", &[])] };

impl FileFormat for ParquetFormat {
    fn names(&self) -> &'static Names {
        &NAMES
    }

    fn recognizes(&self, start: &[u8]) -> bool {
        start.starts_with(b"PAR1")
    }

    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        let wrong = options.iter().position(|option| option.setting.as_bool() != Some(true));
        wrong.map_or(Ok(()), |number| Err(WrongOption { number, why: "Bytes are always read as text".into() }))
    }

    fn opener(&self, table: &NewTable) -> Arc<dyn Opener> {
        Arc::new(ParquetOpener { schemas: Schemas::default(), by_name: table.by_name, zone: table.zone, options: self.options })
    }
}

/// Opens the files of a table, and makes that.
struct ParquetOpener {
    schemas: Schemas,
    by_name: bool,
    /// The moments in the table are shown in this one.
    zone: Zone,
    options: ParquetOptions,
}

impl Opener for ParquetOpener {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<Result<OpenFile>> {
        Box::pin(async move {
            let error = |source| Error::Io { name: file.name(), source };
            let mut end = file.read_end(USUAL_END).await.map_err(error)?;
            let footer_len = footer_len(&end.bytes)?;
            if end.bytes.len() < footer_len + TAIL {
                end = file.read_end(footer_len + TAIL).await.map_err(error)?;
            }
            let End { size, bytes } = end;
            let metadata = self.parse(&file.name(), size, &bytes, footer_len)?;
            let index = metadata.indexes();
            Ok(OpenFile { file, size, content: Arc::new(metadata), again: (!index.is_empty()).then_some(index.start) })
        })
    }

    fn knows_columns(&self) -> bool {
        true
    }

    fn table(self: Arc<Self>, files: Vec<OpenFile>, _: Option<Arc<dyn Table>>) -> BoxFuture<Result<Arc<dyn Table>>> {
        let files = files.into_iter().map(ParquetFile::from).collect();
        Box::pin(ready(Ok(Arc::new(ParquetTable::of_files(files, self.by_name, self.zone, self.options)) as _)))
    }

    fn more(&self, files: Vec<OpenFile>, first: &dyn Table, reads: &BTreeSet<usize>) -> Result<Option<Arc<dyn Table>>> {
        let first: &ParquetTable = (first as &dyn Any).downcast_ref().expect("it has made that");
        let files = files.into_iter().map(ParquetFile::from).collect();
        Ok(first.with_files(files, reads, self.zone)?.map(|table| Arc::new(table) as _))
    }
}

impl ParquetOpener {
    fn parse(&self, name: &str, size: u64, bytes: &[u8], footer_len: usize) -> Result<Metadata> {
        reading(
            || name.into(),
            || {
                require(bytes.len() >= footer_len + TAIL, "the footer is longer than the file");
                Ok(Metadata::parse(&bytes[bytes.len() - footer_len - TAIL..bytes.len() - TAIL], size, &self.schemas))
            },
        )
    }
}

/// The columns of a table, given all different schemas, and which one each file has.
fn columns_in(stored: Vec<StoredColumn>, schemas: &[OfSchema], of_file: &Arc<[u32]>) -> Vec<TableColumn> {
    let column = |StoredColumn { name, ty, files }| {
        let kinds = schemas.iter().zip(files).map(|(schema, in_file)| schema.of(in_file)).collect();
        TableColumn { name, ty, files: InFiles { kinds, of_file: of_file.clone() } }
    };
    stored.into_iter().map(column).collect()
}

impl From<OpenFile> for ParquetFile {
    fn from(OpenFile { file, content, .. }: OpenFile) -> Self {
        ParquetFile { storage: file, metadata: (content as Arc<dyn Any + Send + Sync>).downcast().expect("`ParquetOpener` has opened it") }
    }
}

impl Pieces for ParquetTable {
    fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    fn statistics(&self, piece: usize, column: usize) -> Statistics<'_> {
        let file = self.pieces[piece].file;
        let (column, metadata) = (&self.columns[column], &self.files[file].metadata);
        column.files[file].statistics(&metadata.row_groups[piece - self.first_pieces[file]], metadata, column.ty)
    }

    fn bytes(&self, piece: usize, columns: &BTreeSet<usize>) -> u64 {
        let file = self.pieces[piece].file;
        let group = &self.files[file].metadata.row_groups[piece - self.first_pieces[file]];
        let ranges = columns.iter().filter_map(|column| self.columns.get(*column)?.files[file].leaf()).map(|leaf| group.range(leaf));
        ranges.map(|range| range.end - range.start).sum()
    }

    fn parts(&self) -> Box<dyn Iterator<Item = usize> + '_> {
        Box::new(self.row_groups().flat_map(|group| (0..group.rows).step_by(self.rows_of_part).map(|start| (group.rows - start).min(self.rows_of_part))))
    }
}

/// All row groups of some files, and the number of the first one in each of them.
fn pieces_of(files: &[ParquetFile]) -> (Arc<[Piece]>, Arc<[usize]>) {
    let (mut pieces, mut first) = (vec![], vec![]);
    for (number, file) in files.iter().enumerate() {
        first.push(pieces.len());
        pieces.extend(file.metadata.row_groups.iter().map(|group| Piece { rows: group.rows, file: number }));
    }
    (pieces.into(), first.into())
}

/// A morsel on its way, and what was fetched for it. Threads that get some of it share that.
struct OwnPart {
    morsel: Morsel,
    data: Option<Arc<Fetched>>,
}

/// See [`Reader`].
struct ParquetReader<'s> {
    table: Arc<ParquetTable>,
    skipping: Skipping,
    /// How many morsels there are.
    count: usize,
    with: ReadWith<'s>,
}

impl Reader for ParquetReader<'_> {
    fn run(&self, mut of: extension::Part, Thread { columns, own, memory, helping }: Thread, to: &mut dyn PassOn) -> Result<()> {
        let OwnPart { morsel, data: shared } = of.take_own();
        let data = shared.unwrap_or_else(|| Arc::new(of.data.take().expect("it was fetched")));
        let part = |morsel: Morsel| extension::Part { of_table: of.of_table.clone(), ..extension::Part::new(morsel.number, of.file, OwnPart { morsel, data: Some(data.clone()) }) };
        let sharing = Sharing { helping, part: &part, least: self.table.options.parts.least };
        let is_whole = morsel.parts.is_none();
        self.table.run(morsel, &data, self, columns, own.get(), memory, to, &sharing)?;
        if let Some(keys) = self.skipping.keys.as_ref().filter(|_| is_whole) {
            keys.count_done();
        }
        Ok(())
    }

    fn finish(&self, fetched: usize) {
        if self.with.wanted.hints.best.is_some() && fetched < self.count {
            self.with.progress.note(&|| format!("{fetched} of {} row groups were read, because the others have nothing that comes early enough", self.count));
        }
        self.skipping.results().for_each(|result| self.with.progress.note(&|| result.clone()));
    }
}

impl Table for ParquetTable {
    /// What it has in the files.
    fn schema(&self) -> Schema {
        let (names, composite) = (self.names.clone(), self.composite.clone());
        Schema { facts: self.facts(), names, composite, folders: vec![], unsupported: self.unsupported.clone(), hidden: vec![], numbers_rows: false, read_as: BTreeMap::new() }
    }

    fn read<'s>(self: Arc<Self>, NeededFiles { pieces, best, is_remote, .. }: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let ReadWith { wanted, chosen, finds_places, is_sample, is_alone, threads, most: room, first: number, progress, .. } = with;
        let mut morsels = self.morsels(wanted, &pieces, finds_places, chosen);
        let numbers = morsels.last().map_or(0, |(morsel, _)| morsel.number + self.parts_in(morsel).len());
        morsels.iter_mut().for_each(|(morsel, _)| morsel.number += number);
        if is_sample {
            self.only_some(wanted, &mut morsels);
        }
        let probably = best.map(|best| self.best_first(&pieces, &mut morsels, best));
        if is_alone && !is_sample {
            progress.note(&|| self.reading(wanted, &morsels));
        }
        let first = |count: usize| morsels.iter().take(count).map(|(_, fetch)| fetch.bytes()).sum::<usize>();
        // The network should be busy right away.
        let most = if is_remote { room } else { START_MEMORY.max(first(2 * threads)) };
        let can_end_early = wanted.hints.can_end_early;
        let start = match probably {
            // There are more files after these.
            _ if !is_alone => if can_end_early { room.min(threads << 20) } else { room },
            // At least these are read in any case.
            Some(probably) => first(probably.max(threads)).min(most),
            // The first morsel of each thread can be enough.
            None if can_end_early => first(threads).min(START_MEMORY),
            None => most,
        };
        let skipping = Skipping::new(&self, &with, is_remote);
        let (count, each) = (morsels.len(), self.usual_memory(wanted, &morsels));
        let table = self.clone();
        let part = move |(morsel, fetch): (Morsel, Fetch)| Ok((extension::Part { of_table: table.parts_in(&morsel), least: morsel.least.clone(), ..extension::Part::new(morsel.number, morsel.file, OwnPart { morsel, data: None }) }, fetch));
        let narrowed = self.narrowed(morsels, wanted, skipping.clone(), progress);
        let parts = match &skipping.keys {
            Some(keys) => self.narrowed_by_key(narrowed.boxed(), keys.clone(), wanted, skipping.clone(), progress).map(part).boxed(),
            None => narrowed.map(part).boxed(),
        };
        let reader = Box::new(ParquetReader { table: self.clone(), skipping, count, with });
        Reading { parts, reader, count: Some(count), may_share: true, numbers: Some(numbers), each, ahead: [start, room], in_order: false }
    }

    fn pieces(&self) -> Option<&dyn Pieces> {
        Some(self)
    }

    fn other_types(&self, file: usize, columns: &mut dyn Iterator<Item = usize>) -> Vec<Other> {
        let mut others: Vec<Other> = vec![];
        for number in columns {
            if let Some(column) = self.columns.get(number)
                && !others.iter().any(|(other, ..)| *other == number)
            {
                match &column.files[file] {
                    InFile::Converted { from, to, .. } => others.push((number, Some(*from), *to)),
                    InFile::Missing => others.push((number, None, column.ty)),
                    _ => {}
                }
            }
        }
        others
    }

    /// The places are the numbers of the rows.
    fn places_in_last(&self) -> usize {
        self.files.last().map_or(0, |file| file.metadata.row_groups.iter().map(|group| group.rows).sum())
    }
}

impl ParquetTable {
    /// With files that are open already. There has to be at least one. The table has the rows in their order, and its moments are shown in this zone.
    fn of_files(files: Vec<ParquetFile>, by_name: bool, zone: Zone, options: ParquetOptions) -> Self {
        let (different, of_file) = schemas(&files);
        let schemas: Vec<OfSchema> = different.iter().map(|file| OfSchema::new(file, zone)).collect();
        let TableColumns { names, types, unsupported, stored } = several(&different, &schemas, by_name).table();
        let composite = types.into_iter().enumerate().filter(|(_, ty)| ty.is_composite()).collect();
        let row_groups: Vec<usize> = files.iter().flat_map(|file| &file.metadata.row_groups).map(|group| group.rows).collect();
        let rows_of_part = parts::rows_of_part(&row_groups, options.parts.rows);
        let (pieces, first_pieces) = pieces_of(&files);
        ParquetTable { by_name, files: Arc::new(files), columns: Arc::new(columns_in(stored, &schemas, &of_file)), names, composite, unsupported, pieces, first_pieces, rows_of_part, options }
    }

    /// A table with other files, of which a scan only reads these columns. It's an error if one of them can't be read there. `None` if this can only be a part of what it is in all files.
    fn with_files(&self, files: Vec<ParquetFile>, reads: &BTreeSet<usize>, zone: Zone) -> Result<Option<ParquetTable>> {
        // These say what the columns should be like.
        let (first, _) = schemas(if self.by_name { &self.files[..] } else { &self.files[..1] });
        let (more, of_file) = schemas(&files);
        let [of_first, of_more] = [&first, &more].map(|files| files.iter().map(|file| OfSchema::new(file, zone)).collect::<Vec<_>>());
        let Some(stored) = several(&first, &of_first, self.by_name).in_more(several(&more, &of_more, self.by_name), reads)? else { return Ok(None) };
        let (pieces, first_pieces) = pieces_of(&files);
        Ok(Some(ParquetTable { files: Arc::new(files), columns: Arc::new(columns_in(stored, &of_more, &of_file)), pieces, first_pieces, ..self.clone() }))
    }

    /// Like [`Facts::of_pieces`], but faster: what's in memory next to each other comes one after the other, because there can be hundreds of thousands of row groups.
    fn facts(&self) -> Facts {
        let mut known = vec![InPieces::default(); self.columns.len()];
        for (i, file) in self.files.iter().enumerate() {
            let in_file: Vec<(&InFile, Type)> = self.columns.iter().map(|column| (&column.files[i], column.ty)).collect();
            for group in &file.metadata.row_groups {
                for ((in_file, ty), known) in in_file.iter().zip(&mut known) {
                    known.add(group.rows, *ty, &in_file.statistics(group, &file.metadata, *ty));
                }
            }
        }
        Facts::exact(self.row_groups().map(|group| group.rows).sum(), known.into_iter().zip(&self.columns[..]).map(|(known, column)| known.column(column.ty)).collect())
    }

    /// Makes morsels of the row groups that a scan needs, with the range of each column that they need.
    /// With `finds_places`, the parts that are skipped have a number as well, because somebody looks for the rows again.
    fn morsels(&self, wanted: &Wanted, needed: &[usize], finds_places: bool, chosen: Option<&dyn Chosen>) -> Vec<(Morsel, Fetch)> {
        let (mut morsels, stored) = (vec![], numbers(wanted));
        let mut next = 0;
        for (place, piece) in self.with_places(needed.iter().copied()) {
            let (file, row_group) = (self.pieces[piece].file, piece - self.first_pieces[self.pieces[piece].file]);
            let ParquetFile { storage, metadata } = &self.files[file];
            let rows = metadata.row_groups[row_group].rows;
            let count = self.parts_of(&metadata.row_groups[row_group]);
            if chosen.is_some_and(|chosen| !chosen.has_any(place..place + count)) {
                continue;
            }
            let ranges = self.leaves(&stored, file).0.into_iter().map(|leaf| metadata.row_groups[row_group].range(leaf)).collect();
            let number = if finds_places { place } else { next };
            next += count;
            let fetch = Fetch::new(storage.clone(), ranges, PADDING);
            let places = chosen.map(|chosen| chosen.stretches(place..place + count, rows).into_iter().map(Stretch::from).collect());
            morsels.push((Morsel { number, place, file, row_group, parts: None, places, is_sample: false, fetched: None, least: vec![], is_ruled_out: false }, fetch));
        }
        morsels
    }

    /// The same morsels, but without the data that nobody needs, according to Bloom filters and page indexes.
    fn narrowed(&self, morsels: Vec<(Morsel, Fetch)>, wanted: &Wanted, skipping: Skipping, progress: &Arc<dyn Progress>) -> impl Stream<Item = (Morsel, Fetch)> + Send + 'static + use<> {
        let (table, stored, progress) = (Arc::new(self.clone()), Arc::new(numbers(wanted)), progress.clone());
        let narrow = move |(morsel, fetch): (Morsel, Fetch)| {
            let can_fetch_less = skipping.fetches_less && (skipping.pages.is_some() || morsel.places.is_some());
            if skipping.searches.is_none() && !can_fetch_less {
                return future::ready((morsel, fetch)).left_future();
            }
            let mut narrowing = Box::pin(table.clone().narrow(morsel, fetch, stored.clone(), skipping.clone(), progress.clone()));
            // What's in memory already costs nothing, and the answer counts right away.
            match narrowing.as_mut().now_or_never() {
                Some(done) => future::ready(done).left_future(),
                None => tokio::spawn(narrowing).map(|done| done.expect("asking doesn't panic")).right_future(),
            }
        };
        stream::iter(morsels).map(narrow).buffered(ASKED_AT_ONCE)
    }

    /// The same once the [key](KeyFirst) of each morsel was read.
    fn narrowed_by_key(&self, morsels: BoxStream<'static, (Morsel, Fetch)>, keys: Arc<KeyFirst>, wanted: &Wanted, skipping: Skipping, progress: &Arc<dyn Progress>) -> BoxStream<'static, (Morsel, Fetch)> {
        let (table, stored, progress) = (Arc::new(self.clone()), Arc::new(numbers(wanted)), progress.clone());
        let look = {
            let (table, keys, progress) = (table.clone(), keys.clone(), progress.clone());
            move |(morsel, fetch): (Morsel, Fetch)| {
                let (table, keys, progress) = (table.clone(), keys.clone(), progress.clone());
                let mut looking = Box::pin(async move {
                    let blocks = keys.blocks(table, &morsel, &fetch, &*progress).await;
                    (morsel, fetch, blocks)
                });
                // That's right away if it's in memory already.
                match looking.as_mut().now_or_never() {
                    Some(done) => future::ready(done).left_future(),
                    None => tokio::spawn(looking).map(|done| done.expect("reading a key doesn't panic")).right_future(),
                }
            }
        };
        let wait = {
            let keys = keys.clone();
            move |looked: (Morsel, Fetch, Option<Blocks>)| {
                let keys = keys.clone();
                async move {
                    if looked.2.is_some() {
                        keys.wait().await;
                    }
                    looked
                }
            }
        };
        let narrow = move |(mut morsel, fetch, blocks): (Morsel, Fetch, Option<Blocks>)| {
            let Some(blocks) = blocks else { return future::ready((morsel, fetch)).left_future() };
            morsel.places = Some(keys.select(&blocks, &*progress));
            tokio::spawn(table.clone().narrow(morsel, fetch, stored.clone(), Skipping { searches: None, ..skipping.clone() }, progress.clone())).map(|done| done.expect("looking for pages doesn't panic")).right_future()
        };
        morsels.map(look).buffered(key_first::AT_ONCE).then(wait).map(narrow).buffered(key_first::AT_ONCE).boxed()
    }

    async fn narrow(self: Arc<Self>, mut morsel: Morsel, mut fetch: Fetch, stored: Arc<Vec<usize>>, skipping: Skipping, progress: Arc<dyn Progress>) -> (Morsel, Fetch) {
        let file = &*self.files[morsel.file].storage;
        let group = &self.files[morsel.file].metadata.row_groups[morsel.row_group];
        let mut questions = skipping.searches.as_ref().map_or(vec![], |searches| searches.questions(&self, morsel.file, group, fetch.bytes()));
        let has_questions = !questions.is_empty();
        let mut can_pass = true;
        questions.retain(|question| match question.ask_now(file) {
            Some(answer) => {
                can_pass &= answer;
                false
            }
            None => skipping.always || question.is_worth_reading(file),
        });
        if can_pass && !questions.is_empty() {
            can_pass = future::join_all(questions.iter().map(|question| question.ask(file))).await.into_iter().all(|can_pass| can_pass);
        }
        if let Some(searches) = skipping.searches.as_ref().filter(|_| has_questions) {
            searches.count_filter(!can_pass);
        }
        // If it's in memory, skipping pages while it's processed is faster.
        let is_in_memory = || fetch.ranges.iter().all(|range| file.cached(range.clone(), PADDING).is_some());
        if can_pass && skipping.fetches_less && (skipping.pages.is_some() || morsel.places.is_some()) && !is_in_memory() {
            can_pass = self.fetch_less(&mut morsel, &mut fetch, group, &stored, &skipping, &*progress).await;
        }
        if can_pass { (morsel, fetch) } else { (Morsel { is_ruled_out: true, ..morsel }, Fetch { ranges: vec![], ..fetch }) }
    }

    /// Finds out which pages are needed, and only fetches these. Returns whether there are any.
    async fn fetch_less(&self, morsel: &mut Morsel, fetch: &mut Fetch, group: &RowGroup, stored: &[usize], skipping: &Skipping, progress: &dyn Progress) -> bool {
        let file = self.files[morsel.file].storage.clone();
        let (leaves, places) = self.leaves(stored, morsel.file);
        // Pages of columns with lists don't say how many values their rows have.
        let mut are_flat = vec![true; leaves.len()];
        for (column, leaf) in stored.iter().zip(places) {
            let Some(leaf) = leaf else { continue };
            are_flat[leaf] &= match self.columns[*column].files[morsel.file].own() {
                InFile::Values { nesting, .. } => nesting.is_none(),
                InFile::Presence(presence) => presence.leaves.iter().any(|(other, _, lists)| *other == leaves[leaf] && *lists == 0),
                InFile::Converted { .. } | InFile::Missing => unreachable!("it's in the file, and only converted once"),
            };
        }
        let of_pages = |leaf: usize| group.index(leaves[leaf]).filter(|_| are_flat[leaf]).map(|index| index.places.clone());
        let filter = skipping.pages.as_ref().filter(|_| morsel.places.is_none());
        let mut asked = filter.map_or(vec![], |pages| pages.asks(self, morsel.file, group));
        if asked.is_empty() && morsel.places.is_none() {
            return true;
        }
        asked.extend((0..leaves.len()).filter_map(of_pages));
        let index = Loaded::read(&*file, asked, if skipping.always { usize::MAX } else { fetch.bytes() }).await;
        if let Some(pages) = filter {
            // Nobody has to ask again.
            let all = || vec![Stretch::from(0..group.rows)];
            morsel.places = Some(pages.select(self, morsel.file, group, progress, |range| index.get(&*file, range)).unwrap_or_else(all));
        }
        let rows: Vec<Range<usize>> = morsel.places.iter().flatten().map(|stretch| stretch.rows.clone()).collect();
        let gap = if skipping.always { 0 } else { GAP };
        // Without an index, headers can say where the pages are.
        let places: Vec<Option<FileBytes>> = (0..leaves.len()).map(|leaf| of_pages(leaf).and_then(|range| index.get(&*file, &range))).collect();
        let find = |leaf: usize| {
            let (file, rows, column) = (&*file, &rows, group.range(leaves[leaf]));
            let can_find = are_flat[leaf] && places[leaf].is_none() && !file.is_remote() && file.is_repeatable();
            async move { if can_find { headers::find(file, column, group.rows, rows, skipping.always).await } else { None } }
        };
        let found = future::join_all((0..leaves.len()).map(find)).await;
        let mut ranges = vec![];
        let columns = found.into_iter().enumerate().map(|(leaf, found)| match found {
            Some(found) => OfColumn::of_pages(found, &rows, gap, &mut ranges),
            None => OfColumn::new(places[leaf].as_deref(), group.range(leaves[leaf]), group.rows, &rows, gap, &mut ranges),
        });
        let columns = columns.collect();
        let before = fetch.bytes();
        let less = Fetch::new(file, ranges, fetch.padding);
        if less.bytes() < before {
            skipping.unread.fetch_add(before - less.bytes(), Relaxed);
            (*fetch, morsel.fetched) = (less, Some(Arc::new(columns)));
        }
        !rows.is_empty()
    }

    /// Which parts of the table a morsel is made of. Later, others can take some of them.
    fn parts_in(&self, morsel: &Morsel) -> Range<usize> {
        morsel.place..morsel.place + self.parts_of(&self.files[morsel.file].metadata.row_groups[morsel.row_group])
    }

    /// The columns of a file that some of these need, each of them once. Whether a struct is there comes from the same one as a field that's read anyway. Also returns
    /// which of them each one needs, if the file has it.
    fn leaves(&self, stored: &[usize], file: usize) -> (Vec<usize>, Vec<Option<usize>>) {
        let in_file = |number: usize| self.columns[number].files[file].own();
        let of_values = stored.iter().filter(|number| matches!(in_file(**number), InFile::Values { .. }));
        let mut leaves: Vec<usize> = of_values.filter_map(|number| in_file(*number).leaf()).collect();
        let mut places = vec![];
        for number in stored {
            let leaf = in_file(*number).leaf_among(&leaves);
            places.push(leaf.map(|leaf| leaves.iter().position(|other| *other == leaf).unwrap_or(leaves.len())));
            leaves.extend(leaf.filter(|leaf| !leaves.contains(leaf)));
        }
        (leaves, places)
    }

    /// What the columns of a file need, if the ones that the table should have decided about what was fetched. Usually, they are the same.
    fn needed<'k>(&self, columns: &'k [WantedColumn], wanted: &Wanted, file: usize) -> Needed<'k> {
        let leaves = self.leaves(&numbers(wanted), file).0;
        let place = |column: &WantedColumn| {
            let leaf = self.columns[column.number].files[file].leaf_among(&leaves).expect("columns that aren't there are constants");
            leaves.iter().position(|other| *other == leaf).expect("it was fetched")
        };
        Needed { places: columns.iter().map(place).collect(), columns, leaves }
    }

    /// For the record of a statement: how much of it a scan reads.
    fn reading(&self, wanted: &Wanted, morsels: &[(Morsel, Fetch)]) -> String {
        let bytes: u64 = morsels.iter().flat_map(|(_, fetch)| &fetch.ranges).map(|range| range.end - range.start).sum();
        let (columns, more) = (wanted.columns.len(), self.files.len() - 1);
        let files = if more > 0 { format!(" and {} more files", grouped(more)) } else { String::new() };
        format!("  reading {}{files}: {} of {} row groups, {columns} of {} columns, {:.1} MB", self.files[0].storage.name(), grouped(morsels.len()), grouped(self.row_groups().count()), self.columns.len(), bytes as f64 / 1e6)
    }

    fn parts_of(&self, group: &RowGroup) -> usize {
        group.rows.div_ceil(self.rows_of_part)
    }

    fn row_groups(&self) -> impl Iterator<Item = &RowGroup> {
        self.files.iter().flat_map(|file| &file.metadata.row_groups)
    }

    /// The number that the first part of each of these row groups has among those of all files. They have to be in order.
    fn with_places(&self, pieces: impl Iterator<Item = usize>) -> impl Iterator<Item = (usize, usize)> {
        let (mut before, mut place) = (0, 0);
        pieces.map(move |piece| {
            place += self.pieces[before..piece].iter().map(|piece| piece.rows.div_ceil(self.rows_of_part)).sum::<usize>();
            before = piece;
            (place, piece)
        })
    }

    /// About how much memory a thread needs for its columns while it reads these row groups. That's only a guess, so it doesn't look at all of them.
    fn usual_memory(&self, wanted: &Wanted, morsels: &[(Morsel, Fetch)]) -> usize {
        let of_column = |number: usize| {
            let len = |morsel: &Morsel| {
                let Some(leaf) = self.columns[number].files[morsel.file].leaf() else { return 0 };
                self.files[morsel.file].metadata.row_groups[morsel.row_group].uncompressed_len(leaf).unwrap_or(MOST_AT_ONCE)
            };
            // Buffers can have twice as much room as they need.
            LEAST + 2 * morsels.iter().take(100).map(|(morsel, _)| len(morsel)).max().unwrap_or(0).min(MOST_AT_ONCE)
        };
        wanted.columns.iter().map(|column| of_column(column.number)).sum()
    }

    /// Only keeps some of the rows, from many places.
    fn only_some(&self, wanted: &Wanted, morsels: &mut Vec<(Morsel, Fetch)>) {
        // Pages with text are always decompressed as a whole. Of others, that's only the start, but if they are somewhere else, all of
        // them have to get here.
        const START: usize = 64 << 10;
        let (stored, is_remote) = (numbers(wanted), self.files.iter().any(|file| file.storage.is_remote()));
        let most = |number: usize| if is_remote || self.columns[number].ty.is_text() { usize::MAX } else { START };
        let bytes = |range: &Range<u64>, number: usize| ((range.end - range.start) as usize).min(most(number));
        // Several columns can share a range, but then one of them only needs very little of it.
        let bytes = morsels.iter().flat_map(|(_, fetch)| fetch.ranges.iter().zip(&stored).map(|(range, number)| bytes(range, *number))).sum();
        let all = std::mem::take(morsels);
        let mut wanted = sample::parts(all.len(), bytes).peekable();
        morsels.extend(all.into_iter().enumerate().filter(|(i, _)| wanted.next_if_eq(i).is_some()).map(|(_, morsel)| morsel));
        let parts = morsels.len();
        for (morsel, _) in morsels {
            let places = sample::places(self.files[morsel.file].metadata.row_groups[morsel.row_group].rows, parts);
            (morsel.places, morsel.is_sample) = (Some(places.into_iter().map(Stretch::from).collect()), true);
        }
    }

    /// Puts the morsels first that can have the best rows, and returns how many of them that probably are. Each piece has at most one of them, in the same order.
    fn best_first(&self, pieces: &[usize], morsels: &mut Vec<(Morsel, Fetch)>, BestPieces { order, least, probably }: BestPieces) -> usize {
        let mut rest = std::mem::take(morsels).into_iter().peekable();
        let of_piece = |(piece, least): (&usize, Vec<Start>)| {
            let (mut morsel, fetch) = rest.next_if(|(morsel, _)| self.first_pieces[morsel.file] + morsel.row_group == *piece)?;
            morsel.least = least;
            Some((morsel, fetch))
        };
        let mut all: Vec<Option<(Morsel, Fetch)>> = pieces.iter().zip(least).map(of_piece).collect();
        morsels.extend(order.into_iter().filter_map(|place| all[place].take()));
        assert!(rest.next().is_none() && all.iter().all(Option::is_none), "each row group is there once");
        probably
    }

    /// Passes the needed rows of a morsel on, with the columns as its file has them. `sharing` can give parts of them to other threads.
    fn run(
        &self,
        mut morsel: Morsel,
        data: &Fetched,
        ParquetReader { skipping, with: ReadWith { wanted: of_table, progress, .. }, .. }: &ParquetReader,
        columns: &[WantedColumn],
        buffers: &mut Vec<Buffers>,
        memory: &ReadMemory,
        to: &mut dyn PassOn,
        sharing: &Sharing,
    ) -> Result<()> {
        if progress.is_stopped() || !progress.needs(morsel.number) || !progress.is_needed(&morsel.least) {
            return Ok(());
        }
        let row_group = &self.files[morsel.file].metadata.row_groups[morsel.row_group];
        let count = self.parts_of(row_group);
        let wanted = self.needed(columns, of_table, morsel.file);
        buffers.resize_with(wanted.columns.len(), Buffers::default);
        let mut searched = BTreeMap::new();
        let parts = match morsel.parts.take() {
            Some(parts) => Some(parts),
            None if morsel.is_ruled_out => None,
            None => {
                let filter = skipping.pages.as_deref();
                let key = filter.and_then(PageFilter::only_key).or_else(|| skipping.keys.as_ref()?.only_key());
                let read = |range: &Range<u64>| self.files[morsel.file].storage.cached(range.clone(), 0);
                let selected = morsel.places.take().or_else(|| filter?.select(self, morsel.file, row_group, &***progress, read));
                let stretches = selected.unwrap_or_else(|| vec![Stretch::from(0..row_group.rows)]);
                let is_needed = !stretches.is_empty() && !self.is_ruled_out_by_dictionary(&morsel, skipping, data, &wanted, buffers, memory, &mut searched)?;
                is_needed.then(|| parts::split(stretches, count, self.rows_of_part, key))
            }
        };
        let Some(parts) = parts else {
            // Others may wait for these numbers.
            for number in morsel.number..morsel.number + count {
                to.start_morsel(number);
                to.end_morsel();
            }
            return Ok(());
        };
        let mut work = Work::new(parts, count);
        // Usually, the parts are in order, and this only happens once.
        while !work.parts.is_empty() {
            let mut batch = self.readers(&morsel, data, &wanted, buffers, memory, std::mem::take(&mut searched))?;
            let mut next = 0;
            while let Some(part) = work.next(next) {
                next = part.number + 1;
                let is_done = || progress.is_stopped() || !progress.needs(morsel.number + part.number) || !progress.is_needed(&morsel.least);
                if is_done() {
                    continue;
                }
                to.start_morsel(morsel.number + part.number);
                let mut passed = part.number * self.rows_of_part;
                for Stretch { rows: all, least } in part.stretches {
                    for start in all.clone().step_by(BATCH) {
                        if is_done() || !progress.is_needed(&least) {
                            break;
                        }
                        let rows = BATCH.min(all.end - start);
                        // Also those of stretches that were ruled out in the meantime.
                        to.skip_rows(start - std::mem::replace(&mut passed, start + rows));
                        batch.start(start, rows);
                        unsafe { to.batch(&mut batch, start..start + rows)? };
                        sharing.share(&mut work, rows, || self.opening(&morsel, data, &wanted, memory), |given| Morsel { parts: Some(given), ..morsel.clone() })?;
                    }
                }
                to.end_morsel();
            }
            to.end_dictionaries()?;
        }
        Ok(())
    }

    /// Whether the dictionary of a column doesn't have any of the values that a query looks for. The pages of the columns that were asked are kept in `searched`, because their
    /// dictionary is decompressed now.
    fn is_ruled_out_by_dictionary<'d>(
        &self,
        morsel: &'d Morsel,
        skipping: &Skipping,
        data: &'d Fetched,
        wanted: &Needed,
        buffers: &mut [Buffers],
        memory: &ReadMemory,
        searched: &mut BTreeMap<usize, Vec<Page<'d>>>,
    ) -> Result<bool> {
        let Some(searches) = &skipping.searches else { return Ok(false) };
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        let Needed { columns, leaves, places } = wanted;
        for ((column, range), buffers) in columns.iter().zip(places).zip(buffers).filter(|((column, _), _)| searches.is_about(column.number)) {
            let number = &column.number;
            let column = &self.columns[*number];
            let InFile::Values { physical, conversion, level, nesting: None, .. } = &column.files[morsel.file] else { continue };
            let has = HasLevels { repetition: false, definition: *level > 0 };
            let place = Place { file, column };
            let mut pages = reading(|| place.to_string(), || row_group.pages(leaves[*range], has, morsel.pieces(*range, data), &mut buffers.pages, memory))?;
            if reading(|| place.to_string(), || Ok(searches.rules_out(*number, (*physical, *conversion), &mut pages, &mut buffers.dictionary, memory)))? {
                return Ok(true);
            }
            searched.insert(*number, pages);
        }
        Ok(false)
    }

    /// See [`Opening`].
    fn opening(&self, morsel: &Morsel, data: &Fetched, wanted: &Needed, memory: &ReadMemory) -> Result<Opening> {
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        // How much of each page belongs to levels doesn't matter here.
        let pages = wanted.leaves.iter().enumerate().map(|(range, leaf)| {
            reading(|| file.storage.name(), || row_group.pages(*leaf, HasLevels::default(), morsel.pieces(range, data), &mut Counted::default(), memory))
        });
        let pages: Vec<Vec<Page>> = pages.collect::<Result<_>>()?;
        Ok(Opening::new(pages.iter().map(|pages| &pages[..])))
    }

    /// Readers for all columns, which start before the first row.
    fn readers<'b>(
        &'b self,
        morsel: &'b Morsel,
        data: &'b Fetched,
        wanted: &Needed<'b>,
        buffers: &'b mut [Buffers],
        memory: &'b ReadMemory,
        mut searched: BTreeMap<usize, Vec<Page<'b>>>,
    ) -> Result<RowGroupBatch<'b>> {
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        let Needed { columns: wanted, leaves, places } = wanted;
        let mut readers = vec![];
        for ((WantedColumn { number, ty, needs }, range), buffers) in wanted.iter().zip(places.iter().copied()).zip(buffers) {
            let (column, ty) = (&self.columns[*number], *ty);
            let place = Place { file, column };
            let Buffers { numbers, text, items, lists, vectors, present, pages: counted, fixed, .. } = buffers;
            fixed.grow_to(FIXED, memory);
            let mut pages = |has: HasLevels, is_sampled: bool| -> Result<Vec<Page>> {
                if let Some(pages) = searched.remove(number) {
                    return Ok(pages);
                }
                let mut pages = reading(|| place.to_string(), || row_group.pages(leaves[range], has, morsel.pieces(range, data), counted, memory))?;
                pages.iter_mut().for_each(|page| page.is_sampled = is_sampled);
                Ok(pages)
            };
            let kind = match column.files[morsel.file].own() {
                InFile::Converted { .. } | InFile::Missing => unreachable!("it's in the file, and only converted once"),
                InFile::Presence(Presence { level, lists: around, leaves: all }) if !around.is_empty() => {
                    let (_, most, deepest) = *all.iter().find(|(leaf, ..)| *leaf == leaves[range]).expect("it's one of them");
                    let pages = pages(HasLevels { repetition: true, definition: true }, true)?;
                    let nesting = Nesting { value: *level, lists: around.clone() };
                    let values = Values::Present(Box::new(PresentValues::new(pages, present, memory)));
                    let (lists, answers) = lists.both();
                    let of = values_of(ty).expect("it's a list");
                    let questions = if nesting.lists.len() == 1 { Questions::new(of, &needs.questions, answers) } else { None };
                    ReaderKind::Lists(Box::new(ListReader::new(ty, &nesting, [deepest, most], values, lists, questions, needs.lists, memory)))
                }
                InFile::Presence(presence) => {
                    let (_, most, lists) = *presence.leaves.iter().find(|(leaf, ..)| *leaf == leaves[range]).expect("it's one of them");
                    let pages = if presence.level > 0 { pages(HasLevels { repetition: lists > 0, definition: true }, true)? } else { vec![] };
                    let repetition = (lists > 0).then(|| (u8::BITS - lists.leading_zeros()) as usize);
                    ReaderKind::Presence(Box::new(PresentReader::new(Definition { present: presence.level, most }, repetition, pages, present, memory)))
                }
                InFile::Values { physical, conversion, nesting: Some(nesting), .. } => {
                    let of = std::iter::successors(values_of(ty), |ty| values_of(*ty)).last().expect("it's a list");
                    // How many values a list has is at the start of each page.
                    let pages = pages(HasLevels { repetition: true, definition: true }, morsel.is_sample || needs.lists == ListPart::Count)?;
                    if let ([list], None) = (&nesting.lists[..], conversion)
                        && ListQuestion::are_about_vectors(&needs.questions)
                    {
                        let width = of.stored().width();
                        let numbers = ColumnReader::new(of.stored(), *physical, None, None, pages, numbers, memory);
                        readers.push(OpenColumn { kind: ReaderKind::Vectors(Box::new(VectorReader::new(numbers, width, *list, nesting.value, &needs.questions, vectors, memory))), next: 0, place });
                        continue;
                    }
                    let (lists, answers) = lists.both();
                    // The values can be lists as well.
                    let questions = if nesting.lists.len() == 1 { Questions::new(of, &needs.questions, answers) } else { None };
                    let values = if of.is_text() {
                        let text_of = |value: &ListValue| if let ListValue::Text(text) = value { text.clone() } else { unreachable!("it's compared with texts") };
                        let asked = questions.iter().flat_map(|questions| questions.wanted.iter().map(text_of)).collect();
                        Values::Text(Box::new(ItemTexts::new(TextReader::new(None, kind_of(of, *conversion, true), pages, text, memory), asked, items, memory)))
                    } else {
                        Values::Numbers(Box::new(ColumnReader::new(of.stored(), *physical, *conversion, None, pages, numbers, memory)))
                    };
                    ReaderKind::Lists(Box::new(ListReader::new(ty, nesting, [nesting.lists.len() as u8, nesting.value], values, lists, questions, needs.lists, memory)))
                }
                InFile::Values { physical, conversion, level, nesting: None, .. } => {
                    let levels = (*level > 0).then_some(Definition { present: *level, most: *level });
                    let pages = pages(HasLevels { repetition: false, definition: levels.is_some() }, morsel.is_sample)?;
                    if ty.is_text() {
                        let wide = if ty.is_large() { Some(WideKind::Decimals(*physical)) } else { kind_of(ty, *conversion, !needs.only_parts) };
                        ReaderKind::Text(Box::new(TextReader::new(levels, wide, pages, text, memory)))
                    } else {
                        ReaderKind::Numbers(Box::new(ColumnReader::new(ty.stored(), *physical, *conversion, levels, pages, numbers, memory)))
                    }
                }
            };
            readers.push(OpenColumn { kind, next: 0, place });
        }
        Ok(RowGroupBatch { readers, row_groups: &file.metadata.row_groups, row_group: morsel.row_group, before: None, start: 0, rows: 0 })
    }
}

impl Morsel {
    /// What was read of a column, given by its number among those that were.
    fn pieces<'d, 'm>(&'m self, column: usize, data: &'d Fetched) -> Vec<PartOfColumn<'d>>
    where
        'm: 'd,
    {
        match &self.fetched {
            Some(fetched) => fetched[column].pieces(&data.ranges),
            None => vec![PartOfColumn::Pages { data: &data.ranges[column], starts: None }],
        }
    }
}

/// The numbers of the columns.
fn numbers(wanted: &Wanted) -> Vec<usize> {
    wanted.columns.iter().map(|column| column.number).collect()
}

/// What a morsel needs from its file.
struct Needed<'k> {
    columns: &'k [WantedColumn],
    /// Those of the file that were fetched, and which of them each one needs.
    leaves: Vec<usize>,
    places: Vec<usize>,
}

/// A column that's being read.
struct OpenColumn<'a> {
    kind: ReaderKind<'a>,
    /// The first row that it hasn't looked at.
    next: usize,
    place: Place<'a>,
}

/// Where a reader is, for error messages.
#[derive(Clone, Copy)]
struct Place<'a> {
    file: &'a ParquetFile,
    column: &'a TableColumn,
}

impl fmt::Display for Place<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}, column `{}`", self.file.storage.name(), self.column.name)
    }
}

enum ReaderKind<'a> {
    Presence(Box<PresentReader<'a>>),
    Numbers(Box<ColumnReader<'a>>),
    Text(Box<TextReader<'a>>),
    Lists(Box<ListReader<'a>>),
    Vectors(Box<VectorReader<'a>>),
}

/// The current batch of a row group.
struct RowGroupBatch<'a> {
    readers: Vec<OpenColumn<'a>>,
    /// All row groups of its file, and the number of its own.
    row_groups: &'a [RowGroup],
    row_group: usize,
    /// How many rows are in those before it, once something needs that.
    before: Option<usize>,
    /// Its first row in the row group, and how many it has.
    start: usize,
    rows: usize,
}

impl<'a> RowGroupBatch<'a> {
    /// Moves on to other rows, after all that it had before.
    fn start(&mut self, start: usize, rows: usize) {
        (self.start, self.rows) = (start, rows);
    }

    /// Panics if the file is broken.
    fn read_trusted(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<ColumnValues>> {
        let OpenColumn { kind, next, .. } = &mut self.readers[column];
        if matches!(kind, ReaderKind::Presence(_)) && rows.is_some() {
            // Picking some of the rows wouldn't be faster.
            return Ok(None);
        }
        assert!(*next <= self.start, "nothing is read twice");
        let skipped = self.start - std::mem::replace(next, self.start + self.rows);
        Ok(Some(match kind {
            ReaderKind::Presence(reader) => {
                reader.skip(skipped);
                ColumnValues::Rows(reader.read(self.rows))
            }
            ReaderKind::Numbers(reader) => {
                reader.skip(skipped);
                let Some(rows) = rows else { return Ok(Some(ColumnValues::Rows(reader.read(self.rows)))) };
                let Some(some) = reader.read_some(self.rows, rows) else {
                    *next = self.start;
                    return Ok(None);
                };
                ColumnValues::Rows(some)
            }
            ReaderKind::Text(reader) => {
                reader.skip(skipped);
                reader.load(self.rows, rows);
                ColumnValues::Texts(reader.texts())
            }
            ReaderKind::Lists(reader) => {
                reader.skip(skipped)?;
                ColumnValues::Texts(reader.load(self.rows, rows)?)
            }
            ReaderKind::Vectors(_) => unreachable!("it only has answers"),
        }))
    }

    /// A reader of lists, how many rows it has to skip, or `None` if it's done with this batch already, and where it is.
    fn lists(&mut self, column: usize) -> (&mut ListReader<'a>, Option<usize>, Place<'a>) {
        let OpenColumn { kind: ReaderKind::Lists(reader), next, place } = &mut self.readers[column] else { unreachable!("it has lists") };
        let before = std::mem::replace(next, self.start + self.rows);
        (reader, self.start.checked_sub(before), *place)
    }
}

impl ReadBatch for RowGroupBatch<'_> {
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<ColumnValues>> {
        let place = self.readers[column].place;
        Ok(reading(|| place.to_string(), || self.read_trusted(column, rows))?)
    }

    fn dictionary(&mut self, column: usize) -> Result<Option<NumberDictionary>> {
        let (start, all) = (self.start, self.rows);
        let OpenColumn { kind, next, place } = &mut self.readers[column];
        let ReaderKind::Numbers(reader) = kind else { return Ok(None) };
        let place = *place;
        let find = || {
            reader.skip(start - std::mem::replace(next, start));
            Ok(reader.dictionary(all))
        };
        Ok(reading(|| place.to_string(), find)?)
    }

    fn read_as(&mut self, column: usize, rows: Option<&[u32]>, numbers: Option<&[u32]>) -> Result<ColumnBatch> {
        let (start, all) = (self.start, self.rows);
        let OpenColumn { kind, next, place } = &mut self.readers[column];
        let ReaderKind::Numbers(reader) = kind else { unreachable!("only numbers have a dictionary") };
        assert_eq!(*next, start, "it was asked for its dictionary, and nothing is read twice");
        *next = start + all;
        let place = *place;
        Ok(reading(|| place.to_string(), || Ok(reader.read_as(all, rows, numbers)))?)
    }

    /// They are the numbers of the rows.
    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        let before = *self.before.get_or_insert_with(|| self.row_groups[..self.row_group].iter().map(|group| group.rows).sum());
        let first = (before + self.start) as i64;
        match rows {
            None => places.extend(first..first + self.rows as i64),
            Some(rows) => places.extend(rows.iter().map(|row| first + *row as i64)),
        }
    }

    fn answers(&self, column: usize) -> bool {
        match &self.readers[column].kind {
            ReaderKind::Lists(reader) => reader.has_questions(),
            ReaderKind::Vectors(_) => true,
            _ => false,
        }
    }

    fn answer(&mut self, column: usize, output: usize, rows: Option<&[u32]>, are_last: bool) -> Result<ColumnBatch> {
        let (all, start) = (self.rows, self.start);
        if let OpenColumn { kind: ReaderKind::Vectors(reader), next, place } = &mut self.readers[column] {
            // It's done with this batch already if somebody has asked before.
            let before = std::mem::replace(next, start + all);
            let answer = || {
                if let Some(skipped) = start.checked_sub(before) {
                    reader.skip(skipped)?;
                    reader.read(all, rows.filter(|_| are_last))?;
                }
                Ok(reader.found(output, rows))
            };
            return Ok(reading(|| place.to_string(), answer)?);
        }
        let (reader, skipped, place) = self.lists(column);
        let answer = || {
            if let Some(skipped) = skipped {
                reader.skip(skipped)?;
                reader.answer(all, rows, are_last)?;
            }
            reader.answered(output, all, rows)
        };
        Ok(reading(|| place.to_string(), answer)?)
    }

    fn has_list_values(&self, column: usize) -> bool {
        matches!(&self.readers[column].kind, ReaderKind::Lists(_))
    }

    fn list_values(&mut self, column: usize, rows: Option<&mut [u32]>) -> Result<ListValues> {
        let all = self.rows;
        let (reader, skipped, place) = self.lists(column);
        let read = || {
            if let Some(skipped) = skipped {
                reader.skip(skipped)?;
                reader.start_values(all);
            }
            reader.next_values(rows)
        };
        Ok(reading(|| place.to_string(), read)?)
    }

    fn has_items(&self, column: usize) -> bool {
        matches!(&self.readers[column].kind, ReaderKind::Lists(reader) if reader.has_values_at_places())
    }

    fn items(&mut self, column: usize, places: &[Vec<i64>], rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        let all = self.rows;
        let (reader, skipped, place) = self.lists(column);
        let read = || {
            reader.skip(skipped.expect("nothing is read twice"))?;
            reader.values_at(places, all, rows)
        };
        Ok(reading(|| place.to_string(), read)?)
    }
}

/// For tests that aren't about memory.
#[cfg(test)]
fn unlimited() -> &'static ReadMemory<'static> {
    Box::leak(Box::new(ReadMemory::new(&extension::Unlimited)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use runtime::{Cancel, Engine, Options, SQL_TYPES};
    use std::{fs::File, io, os::unix::fs::FileExt, path::PathBuf};

    /// A file that's read whenever something is needed of it, because some are too large to have all of them in memory.
    struct OnDisk(String, File);

    impl Storage for OnDisk {
        fn name(&self) -> String {
            self.0.clone()
        }

        fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
            let size = self.1.metadata().unwrap().len();
            let mut bytes = vec![0; len.min(size as usize)];
            let start = size - bytes.len() as u64;
            self.1.read_exact_at(&mut bytes, start).unwrap();
            Box::pin(ready(Ok(End { size, bytes: FileBytes::from(bytes) })))
        }

        fn read(&self, _: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
            unreachable!("only the footers are needed")
        }
    }

    /// What's known about whole columns is the same as from the statistics of all row groups, for files with all kinds of columns, and with other ones in each file.
    #[test]
    fn facts_from_pieces() {
        let folder = std::env::temp_dir().join(format!("facts-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let engine = Engine::new(Options::default());
        let first = "i AS a, i * 1.5::DOUBLE AS b, CASE WHEN i % 3 = 0 THEN 'text ' || i END AS c, DATE '2024-01-01' + i::INTEGER AS d, [i, NULL] AS e, {'x': i, 'y': NULL::VARCHAR} AS f, \
                     i::DECIMAL(38, 2) AS g, NULL::INTEGER AS h, i % 2 = 0 AS k, i::FLOAT AS m";
        let second = "i::SMALLINT AS a, 'other' AS c, {'x': i::INTEGER} AS f, i::DECIMAL(9, 1) AS g, i AS n, 2 * i AS m";
        let mut files: Vec<PathBuf> = [("first", first), ("second", second)].into_iter().map(|(name, columns)| {
            let path = folder.join(format!("{name}.parquet"));
            engine.run_all(&format!("COPY (SELECT {columns} FROM generate_series(-500, 500) AS s(i)) TO '{}' (ROW_GROUP_SIZE 100)", path.display()), &Cancel::new(), |_| {}).unwrap();
            path
        }).collect();
        // Those of other programs, if they are there.
        let others = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/../../local/data/bench"));
        files.extend(others.into_iter().flatten().map(|file| file.unwrap().path()).filter(|path| path.extension().is_some_and(|ending| ending == "parquet")));
        let opener = ParquetFormat::default().opener(&NewTable { path: String::new(), options: &[], by_name: true, zone: Zone::utc(), types: SQL_TYPES });
        let single = files.iter().map(|file| vec![file]);
        for files in single.chain([files[..2].iter().collect()]) {
            let open = |path: &&PathBuf| opener.clone().open(Arc::new(OnDisk(path.display().to_string(), File::open(path).unwrap()))).now_or_never().expect("nothing waits").unwrap();
            let table = opener.clone().table(files.iter().map(open).collect(), None).now_or_never().expect("nothing waits").unwrap();
            let table: &ParquetTable = (&*table as &dyn Any).downcast_ref().expect("it has made that");
            let types: Vec<Type> = table.columns.iter().map(|column| column.ty).collect();
            let facts = Facts::of_pieces(Pieces::pieces(table), &types, |piece, column| table.statistics(piece, column));
            assert_eq!(table.facts(), facts, "{files:?}");
        }
        std::fs::remove_dir_all(folder).unwrap();
    }
}
