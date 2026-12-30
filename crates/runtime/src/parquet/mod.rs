//! Tables in Parquet files.

mod answers;
mod column;
pub mod content;
mod converted;
mod index;
mod lists;
mod metadata;
mod pages;
pub mod parts;
mod present;
mod runs;
mod search;
mod strings;
mod text;
pub mod thrift;
mod wide;

use crate::{
    Bounds, Column, Error, Facts, Result, Schema, Type, Zone,
    batch::{Columns, ListValues, TextKernels, stored_columns},
    bound::{Bound, Start},
    broken::{reading, require},
    chosen::ChosenRows,
    extremes::Extremes,
    file_columns::{self, FileColumns, Folders, OfFile},
    limit::{Counted, ReadMemory},
    sample,
    schedule::{Fetch, Fetched, Stop},
    sink::{BATCH, Sink},
    storage::{End, InMemory, LocalFile, Storage, USUAL_FOOTER, WithEnd},
    union::SideSink,
};
use answers::Questions;
use column::{Buffers as ColumnBuffers, ColumnReader};
use compiler::{can_convert, common_in_files, BestFirst, ColumnBatch, ColumnType, Condition, Conversion, ExtremeColumn, FirstKey, PipelineColumn, ROWS_PER_STEP, Scan, StructFields, UnsupportedColumn, grouped, lists::{ConstantItem, Needs, values_of}};
use content::{PADDING, PageBuffer};
pub(crate) use converted::Casts;
pub(crate) use converted::{ADVICE, ADVICE_FOR_NAMES};
use index::{GAP, Loaded, OfColumn, PageFilter, Stretch};
use parts::{Opening, Part, Sharing, Work};
use lists::{ListBuffers, ListReader, Values};
use metadata::{find_column, ColumnContent, FileColumn, HasLevels, Leaf, Metadata, Nesting, Page, Physical, Piece, Presence, RowGroup, Schemas, TAIL, footer_len};
use futures_util::{FutureExt, StreamExt, future, stream::{self, Stream}};
use present::{PresentBuffers, PresentReader, PresentValues};
pub use runs::bits_at;
use runs::Definition;
use search::Searches;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet, VecDeque},
    fmt,
    ops::{Index, Range},
    path::Path,
    ptr::null,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use text::{TextBuffers, TextReader, outputs_of};
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinSet};
use wide::{WideKind, kind_of};

/// Buffers for reading a column, which are reused for all morsels.
#[derive(Default)]
pub struct Buffers {
    numbers: ColumnBuffers,
    text: TextBuffers,
    lists: ListBuffers,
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
    /// Asks them even if what they save is small, for tests with small files.
    pub always: bool,
}

impl Default for SkipOptions {
    fn default() -> Self {
        SkipOptions { filters: true, dictionaries: true, indexes: true, always: false }
    }
}

impl SkipOptions {
    /// What [`SkipOptions::without`] knows.
    pub const NAMES: [&str; 3] = ["asking Bloom filters", "asking dictionaries", "reading page indexes"];

    /// Leaves out one of them. Returns whether there's one with this name.
    pub fn without(&mut self, name: &str) -> bool {
        let Some(number) = Self::NAMES.iter().position(|other| *other == name) else { return false };
        *[&mut self.filters, &mut self.dictionaries, &mut self.indexes][number] = false;
        true
    }
}

/// How a scan finds out what it doesn't have to read.
#[derive(Clone, Default)]
pub(crate) struct Skipping {
    searches: Option<Arc<Searches>>,
    pages: Option<Arc<PageFilter>>,
    /// Whether only the pages with needed rows are fetched, if the file isn't in memory.
    fetches_less: bool,
    always: bool,
    /// How many bytes that saved.
    unread: Arc<AtomicUsize>,
}

impl Skipping {
    /// If it's known already which rows are needed, there's nothing to find out about them.
    pub fn new(table: &ParquetTable, scan: &Scan, is_known: bool, options: SkipOptions) -> Self {
        let searches = if is_known { None } else { Searches::new(table, scan, options) };
        let pages = if is_known || !options.indexes { None } else { PageFilter::new(table, scan) };
        Skipping { searches: searches.map(Arc::new), pages: pages.map(Arc::new), fetches_less: options.indexes, always: options.always, unread: Arc::default() }
    }

    /// For the record of a statement: what it has found out.
    pub fn results(&self) -> impl Iterator<Item = String> {
        let of_searches = self.searches.as_ref().and_then(|searches| searches.result());
        let unread = self.unread.load(Relaxed);
        let unread = (unread > 0).then(|| format!("{:.1} MB weren't read, because the page index says where the rows are", unread as f64 / 1e6));
        of_searches.into_iter().chain(self.pages.as_ref().and_then(|pages| pages.result())).chain(unread)
    }
}

/// Which files say what the columns are.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnsOf {
    /// It's an error if another one doesn't have them.
    First,
    /// Columns that a file doesn't have are null, and types get as large as they have to be.
    All,
}

/// One or more files. They can have their columns in a different order.
#[derive(Clone)]
pub struct ParquetTable {
    columns_of: ColumnsOf,
    files: Arc<Vec<ParquetFile>>,
    /// Those of structs come right after each other, see [`Type::stored_types`].
    columns: Arc<Vec<TableColumn>>,
    /// What the table's columns are called, where a struct is a single one, and the types of these by their numbers.
    names: Vec<String>,
    composite: BTreeMap<usize, Type>,
    unsupported: Vec<UnsupportedColumn>,
    file_columns: FileColumns,
    /// Row groups that no scan reads, because everything about them is known. Each has the number of its file.
    known: Arc<HashSet<(usize, usize)>>,
    /// The size of all files that are kept in memory.
    in_memory: usize,
    /// See [`PartOptions::rows`].
    rows_of_part: usize,
    /// The name of the file that says what the columns are.
    first: Arc<str>,
    /// Only once somebody asks for them.
    facts: OnceLock<Facts>,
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

    /// If the values become another type, whether that only changes how large the numbers can be. Then those in the footer mean the same.
    fn has_same_numbers(&self) -> bool {
        let is_whole = |ty: &Type| matches!(ty, Type::Int32 | Type::Int64 | Type::Small(_));
        !matches!(self, InFile::Converted { from, to, .. } if !is_whole(from) || !is_whole(to))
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

    fn can_have_nulls(&self, group: &RowGroup) -> bool {
        match self.own() {
            InFile::Converted { .. } => unreachable!("it's only converted once"),
            InFile::Values { level, leaf, .. } => *level > 0 && group.can_have_nulls(*leaf),
            InFile::Presence(Presence { lists, .. }) if let Some(outermost) = lists.first() => outermost.present > 0,
            // Without a struct, all of its fields are null.
            InFile::Presence(Presence { level, leaves, .. }) => *level > 0 && leaves.iter().all(|(leaf, _, lists)| *lists > 0 || group.can_have_nulls(*leaf)),
            InFile::Missing => true,
        }
    }

    /// How many nulls there are, if that's known.
    fn nulls(&self, group: &RowGroup) -> Option<usize> {
        match self.own() {
            _ if !self.can_have_nulls(group) => Some(0),
            InFile::Values { leaf, .. } => group.nulls(*leaf),
            InFile::Missing => Some(group.rows),
            _ => None,
        }
    }

    /// See [`RowGroup::values`].
    fn values(&self, group: &RowGroup, ty: Type) -> Option<(i64, i64)> {
        match self {
            InFile::Values { leaf, .. } => group.values(*leaf, ty),
            InFile::Presence(presence) => presence.value(),
            InFile::Converted { own, from, to } => {
                let (min, max) = own.values(group, from.without_small())?;
                let Bounds { min: least, max: most, .. } = to.limits();
                Some(if self.has_same_numbers() { (min.clamp(least, most), max.clamp(least, most)) } else { Column::widest(ty) })
            }
            InFile::Missing => None,
        }
    }

    /// See [`RowGroup::bounds`].
    fn bounds(&self, group: &RowGroup) -> Option<(i64, i64)> {
        match self {
            InFile::Values { leaf, .. } => group.bounds(*leaf),
            InFile::Presence(presence) => presence.value(),
            InFile::Converted { own, .. } => own.bounds(group).filter(|_| self.has_same_numbers()),
            InFile::Missing => None,
        }
    }

    /// See [`RowGroup::extremes`].
    fn extremes(&self, group: &RowGroup) -> Option<(i64, i64)> {
        match self {
            InFile::Values { leaf, .. } => group.extremes(*leaf),
            InFile::Presence(_) | InFile::Missing => None,
            // If one of them doesn't fit, that has to be an error.
            InFile::Converted { own, to, .. } => own.extremes(group).filter(|(min, max)| self.has_same_numbers() && *min >= to.limits().min && *max <= to.limits().max),
        }
    }

    /// See [`RowGroup::can_match`]. Nobody has conditions about whether a struct is there that depend on its value.
    fn can_match(&self, group: &RowGroup, can_match: impl Fn(usize) -> bool) -> bool {
        match self.own() {
            InFile::Values { leaf, .. } if self.has_same_numbers() => can_match(*leaf),
            InFile::Missing => false,
            _ => group.rows > 0,
        }
    }

    /// The same for a condition about texts.
    fn can_match_text(&self, group: &RowGroup, can_match: impl Fn(usize) -> bool) -> bool {
        match self {
            InFile::Values { leaf, .. } => can_match(*leaf),
            InFile::Missing => false,
            _ => group.rows > 0,
        }
    }

    /// See [`Metadata::texts`].
    fn texts<'f>(&self, group: &RowGroup, metadata: &'f Metadata) -> Option<[Option<&'f [u8]>; 2]> {
        metadata.texts(group, self.leaf()?).map(|texts| if let InFile::Converted { .. } = self { [None; 2] } else { texts })
    }
}

impl Presence {
    /// The number of the column that's the fastest to read. If one of them is read anyway, it's that one.
    fn leaf_among(&self, read: &[usize]) -> usize {
        self.leaves.iter().min_by_key(|(leaf, _, lists)| (*lists as usize > self.lists.len(), !read.contains(leaf))).expect("a struct has fields").0
    }

    /// The smallest and the largest one, unless it's in lists.
    fn value(&self) -> Option<(i64, i64)> {
        self.lists.is_empty().then_some((1, 1))
    }
}

#[derive(Clone)]
pub struct ParquetFile {
    storage: Arc<dyn Storage>,
    metadata: Arc<Metadata>,
}

pub(crate) const DIFFERENT: &str = "which isn't the same in all files";

/// The same, with the first file that has another column than the first one of all.
fn difference(name: &str, files: &[ParquetFile], columns: &[Option<&FileColumn>], columns_of: ColumnsOf, zone: Zone) -> String {
    let in_files = |columns: &[Option<&FileColumn>]| in_all_files(name, columns, 0, columns_of, zone, &mut vec![]);
    // With several files, they can also be fine one by one.
    let first = columns.iter().position(Option::is_some).unwrap_or(0);
    let other = (0..columns.len()).find(|other| in_files(&[columns[first], columns[*other]]).is_err()).or((0..columns.len()).find(|other| in_files(&columns[..*other + 1]).is_err())).unwrap_or(0);
    let what = |file: usize| match (columns[file], columns[file].and_then(|column| in_files(&[Some(column)]).ok())) {
        (None, _) => format!("{} doesn't have it", files[file].storage.name()),
        (_, None) => format!("nobody can read it in {}", files[file].storage.name()),
        (_, Some(ty)) => format!("it's {} in {}", ty.name(), files[file].storage.name()),
    };
    let advice = match columns_of {
        ColumnsOf::First => ADVICE,
        ColumnsOf::All => ADVICE_FOR_NAMES,
    };
    format!("{DIFFERENT}: {}, and {}. {advice}", what(first), what(other))
}

/// The columns of a table with these files, by their places in one of them, and their names.
fn columns_of_all(files: &[ParquetFile], columns_of: ColumnsOf) -> Vec<(usize, &str)> {
    let mut all: Vec<(usize, &str)> = vec![];
    let count = if columns_of == ColumnsOf::First { 1 } else { files.len() };
    for file in &files[..count] {
        let start = all.len();
        for (place, column) in file.metadata.schema.columns.iter().enumerate() {
            // A file can have the same name twice, but not one of an earlier file.
            if !all[..start].iter().any(|(_, name)| name.eq_ignore_ascii_case(&column.name)) {
                all.push((place, &column.name));
            }
        }
    }
    all
}

/// The type of a column that at least one of the files has, or why it can't be used, because it's missing in another one, or has a type that can't be [converted](can_convert). Adds the
/// ones that it consists of. In structs, that can be about single fields, and then only these can't be used. All of it is in so many lists already.
fn in_all_files<'f>(name: &str, files: &[Option<&'f FileColumn>], outside: usize, columns_of: ColumnsOf, zone: Zone, columns: &mut Vec<TableColumn>) -> std::result::Result<Type, &'static str> {
    let first = files.iter().copied().flatten().next().expect("one of them has it").content.as_ref().map_err(|reason| *reason)?;
    // `None` for the files that don't have it.
    let content = |file: &Option<&'f FileColumn>| match file {
        Some(file) => file.content.as_ref().map(Some).map_err(|_| DIFFERENT),
        None if columns_of == ColumnsOf::All => Ok(None),
        None => Err(DIFFERENT),
    };
    let contents: Vec<Option<&'f ColumnContent>> = files.iter().map(content).collect::<std::result::Result<_, _>>()?;
    let mut add = |name: &str, ty: Type, kinds: Vec<InFile>| columns.push(TableColumn { name: name.into(), ty, files: InFiles { kinds, ..InFiles::default() } });
    match first {
        ColumnContent::Values(Leaf { ty, declared, .. }) => {
            let in_sql = |ty: Type, declared: Type| if declared.without_small() == ty { declared } else { ty }.with_other_zone(zone);
            let leaf = |content: &Option<&'f ColumnContent>| match content {
                Some(ColumnContent::Values(leaf)) => Ok(Some((InFile::of_leaf(leaf), leaf.ty.with_other_zone(zone), in_sql(leaf.ty, leaf.declared)))),
                Some(_) => Err(DIFFERENT),
                None => Ok(None),
            };
            let leaves: Vec<Option<(InFile, Type, Type)>> = contents.iter().map(leaf).collect::<std::result::Result<_, _>>()?;
            let of_first = in_sql(*ty, *declared);
            let mut to = of_first;
            if columns_of == ColumnsOf::All {
                for (_, _, from) in leaves.iter().flatten() {
                    to = common_in_files(to, *from).ok_or(DIFFERENT)?;
                }
            }
            let ty = if to == of_first { ty.with_other_zone(zone) } else { to.without_small() };
            let kind = |leaf: Option<(InFile, Type, Type)>| match leaf {
                None => Ok(InFile::Missing),
                Some((own, stored, from)) if stored == ty && always_fits(from, to) => Ok(own),
                Some((own, _, from)) if can_convert(from, to) => Ok(InFile::Converted { own: Box::new(own), from, to }),
                Some(_) => Err(DIFFERENT),
            };
            add(name, ty, leaves.into_iter().map(kind).collect::<std::result::Result<_, _>>()?);
            Ok((0..outside).fold(to, |ty, _| values_of(ty).expect("it's in as many lists")))
        }
        ColumnContent::Struct { is_there: Presence { lists, .. }, .. } => {
            let depth = lists.len();
            let of_struct = |content: &Option<&'f ColumnContent>| match *content {
                Some(ColumnContent::Struct { is_there, fields }) if is_there.lists.len() == depth => Ok(Some((is_there, &fields[..]))),
                Some(_) => Err(DIFFERENT),
                None => Ok(None),
            };
            let structs: Vec<Option<(&'f Presence, &'f [FileColumn])>> = contents.iter().map(of_struct).collect::<std::result::Result<_, _>>()?;
            let in_lists = |ty: Type, count: usize| (0..count).fold(ty, |ty, _| Type::list(ty));
            add(name, in_lists(Type::Boolean, depth), structs.iter().map(|of| of.map_or(InFile::Missing, |(is_there, _)| InFile::Presence(is_there.clone()))).collect());
            let before = columns.len() - 1;
            let mut names: Vec<&str> = vec![];
            for (_, fields) in structs.iter().flatten().take(if columns_of == ColumnsOf::First { 1 } else { usize::MAX }) {
                let start = names.len();
                for field in *fields {
                    if !names[..start].iter().any(|known| known.eq_ignore_ascii_case(&field.name)) {
                        names.push(&field.name);
                    }
                }
            }
            let mut all = StructFields { fields: vec![], unsupported: vec![] };
            for field in names {
                let in_files: Vec<Option<&FileColumn>> = structs.iter().map(|of| of.and_then(|(_, fields)| find_column(fields, field))).collect();
                match in_all_files(&format!("{name}.{field}"), &in_files, depth, columns_of, zone, columns) {
                    Ok(ty) => all.fields.push((field.into(), ty)),
                    Err(reason) => all.unsupported.push((field.into(), reason.into())),
                }
            }
            if all.fields.is_empty() {
                columns.truncate(before);
                return Err(DIFFERENT);
            }
            Ok(in_lists(Type::of_fields(all), depth - outside))
        }
        ColumnContent::Map { lists: depth, .. } => {
            let of_map = |content: &Option<&'f ColumnContent>| match *content {
                Some(ColumnContent::Map { lists, entries }) if lists == depth => Ok(Some(&entries[..])),
                Some(_) => Err(DIFFERENT),
                None => Ok(None),
            };
            let maps: Vec<Option<&'f [FileColumn]>> = contents.iter().map(of_map).collect::<std::result::Result<_, _>>()?;
            let before = columns.len();
            let mut part = |number: usize| in_all_files(&format!("{name}.{}", ["key", "value"][number]), &maps.iter().map(|entries| entries.map(|entries| &entries[number])).collect::<Vec<_>>(), depth + 1, columns_of, zone, columns);
            let parts = part(0).and_then(|key| Ok((key, part(1)?)));
            if parts.is_err() {
                columns.truncate(before);
            }
            let (key, value) = parts?;
            Ok((outside..*depth).fold(Type::map(key, value), |ty, _| Type::list(ty)))
        }
    }
}

/// Whether a column has 128 bits, given what a scan needs of it. The planner decides that, and then functions can also take the place of the column.
fn is_large<'c>(ty: Type, mut outputs: impl Iterator<Item = &'c PipelineColumn>) -> bool {
    ty.can_be_large() && outputs.any(|output| output.ty == ColumnType::Text || output.function.is_some())
}

/// Whether nothing has to be done for a number of one type to be one of another, because they are stored in the same way.
fn always_fits(from: Type, to: Type) -> bool {
    let has_room = |from: Bounds, to: Bounds| from.min >= to.min && from.max <= to.max;
    from == to || from.without_small() == to || matches!((from, to), (Type::Small(from), Type::Small(to)) if has_room(from.limits(), to.limits()))
}

/// A row group, or some parts of it.
#[derive(Clone)]
pub struct Morsel {
    /// The number of its first part, see [`Fetch::number`].
    number: usize,
    /// The number that this one has among all parts of the table, also those that are skipped.
    place: usize,
    file: usize,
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

impl ParquetFile {
    pub fn name(&self) -> String {
        self.storage.name()
    }
}

/// Opens the files of a table.
pub(crate) struct Opener {
    /// How many bytes of small files can still be kept in memory.
    left: AtomicUsize,
    schemas: Schemas,
}

impl Opener {
    pub fn new(memory: usize) -> Arc<Self> {
        Arc::new(Opener { left: AtomicUsize::new(memory), schemas: Schemas::default() })
    }

    /// Reads the footer. If that takes the whole file, it's kept in memory, as long as there's some left.
    pub async fn open(self: Arc<Self>, mut storage: Arc<dyn Storage>) -> Result<ParquetFile> {
        let error = |source| Error::Io { name: storage.name(), source };
        let first = storage.first_read();
        let keep = first > 0 && self.left.try_update(Relaxed, Relaxed, |left| left.checked_sub(first)).is_ok();
        let first = if keep { first } else { USUAL_FOOTER };
        let mut end = storage.read_end(first).await.map_err(error)?;
        let footer_len = footer_len(&end.bytes)?;
        if end.bytes.len() < footer_len + TAIL {
            end = storage.read_end(footer_len + TAIL).await.map_err(error)?;
        }
        let End { size, bytes } = end;
        let metadata = self.parse(&storage.name(), size, &bytes, footer_len)?;
        if keep && bytes.len() as u64 == size {
            storage = Arc::new(InMemory::new(storage.name(), bytes, PADDING));
            return Ok(ParquetFile { metadata: Arc::new(metadata), storage });
        }
        if keep {
            self.left.fetch_add(first, Relaxed);
        }
        // On S3, an index that was read together with the footer saves another request later.
        let (start, index) = (size - bytes.len() as u64, metadata.indexes());
        if storage.is_remote() && index.start >= start && !index.is_empty() {
            let end = bytes[(index.start - start) as usize..].to_vec();
            if self.left.try_update(Relaxed, Relaxed, |left| left.checked_sub(end.len())).is_ok() {
                storage = Arc::new(WithEnd { storage, start: index.start, end: Arc::new(end) });
            }
        }
        Ok(ParquetFile { metadata: Arc::new(metadata), storage })
    }

    /// The same for a local file, but it may wait for the disk.
    pub fn open_local(&self, path: &Path, buffer: &mut Vec<u8>) -> Result<ParquetFile> {
        let file = LocalFile::open(path)?;
        let mut size = file.end(USUAL_FOOTER, buffer)?;
        let footer_len = footer_len(buffer)?;
        if buffer.len() < footer_len + TAIL {
            size = file.end(footer_len + TAIL, buffer)?;
        }
        let metadata = self.parse(&file.name(), size, buffer, footer_len)?;
        Ok(ParquetFile { metadata: Arc::new(metadata), storage: Arc::new(file) })
    }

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

impl ParquetTable {
    pub(crate) fn files(&self) -> impl Iterator<Item = &dyn Storage> {
        self.files.iter().map(|file| &*file.storage)
    }

    /// Opens files while others are still being searched for. Small files may take the given number of
    /// bytes in memory. The table has the rows in the order in which the files were found, or in the order of their names. Its moments are shown in this zone.
    pub(crate) async fn open(mut found: UnboundedReceiver<Arc<dyn Storage>>, are_sorted: bool, columns_of: ColumnsOf, folders: Option<Folders>, memory: usize, zone: Zone, rows_of_part: usize) -> Result<Self> {
        let opener = Opener::new(memory);
        // Dropping this stops opening the others, if one fails.
        let mut opening = JoinSet::new();
        let mut files: Vec<(usize, ParquetFile)> = vec![];
        let mut count = 0;
        while let Some(file) = found.recv().await {
            let (number, opened) = (count, opener.clone().open(file));
            opening.spawn(async move { opened.await.map(|file| (number, file)) });
            count += 1;
            while let Some(file) = opening.try_join_next() {
                files.push(file.expect("opening doesn't panic")?);
            }
        }
        while let Some(file) = opening.join_next().await {
            files.push(file.expect("opening doesn't panic")?);
        }
        if files.is_empty() {
            return Err(Error::NoFiles);
        }
        if are_sorted {
            files.sort_by_cached_key(|(_, file)| file.storage.name());
        } else {
            files.sort_unstable_by_key(|(number, _)| *number);
        }
        let in_memory = memory - opener.left.load(Relaxed);
        Self::of_files(files.into_iter().map(|(_, file)| file).collect(), columns_of, folders, in_memory, zone, rows_of_part)
    }

    /// The same with files that are open already, which take this much memory. There has to be at least one.
    pub(crate) fn of_files(files: Vec<ParquetFile>, columns_of: ColumnsOf, folders: Option<Folders>, in_memory: usize, zone: Zone, rows_of_part: usize) -> Result<Self> {
        let (mut columns, mut names, mut composite, mut unsupported) = (vec![], vec![], BTreeMap::new(), vec![]);
        let (different, of_file) = schemas(&files);
        for (place, name) in columns_of_all(&different, columns_of) {
            let in_files: Vec<Option<&FileColumn>> = different.iter().map(|file| file.metadata.schema.column(place, name)).collect();
            match in_all_files(name, &in_files, 0, columns_of, zone, &mut columns) {
                Ok(ty) => {
                    composite.extend(ty.is_composite().then_some((names.len(), ty)));
                    names.push(name.to_string());
                }
                Err(DIFFERENT) => unsupported.push(UnsupportedColumn { name: name.into(), reason: difference(name, &different, &in_files, columns_of, zone) }),
                Err(reason) => unsupported.push(UnsupportedColumn { name: name.into(), reason: reason.into() }),
            }
        }
        columns.iter_mut().for_each(|column: &mut TableColumn| column.files.of_file = of_file.clone());
        let of_files: Vec<String> = files.iter().map(|file| file.storage.name()).collect();
        let file_columns = FileColumns::new(columns.len(), names.iter().map(|name| &name[..]), &unsupported, folders, &of_files);
        let row_groups: Vec<usize> = files.iter().flat_map(|file| &file.metadata.row_groups).map(|group| group.rows).collect();
        let rows_of_part = parts::rows_of_part(&row_groups, rows_of_part);
        Ok(ParquetTable { columns_of, first: of_files[0].as_str().into(), files: Arc::new(files), columns: Arc::new(columns), names, composite, unsupported, file_columns, known: Default::default(), in_memory, rows_of_part, facts: OnceLock::new() })
    }

    pub(crate) fn folders(&self) -> Folders {
        self.file_columns.all_folders()
    }

    pub(crate) fn is_folder(&self, column: usize) -> bool {
        self.file_columns.is_folder(column)
    }

    pub(crate) fn with_folders(&self, folders: Folders) -> ParquetTable {
        let files: Vec<String> = self.files.iter().map(|file| file.storage.name()).collect();
        let file_columns = FileColumns::new(self.columns.len(), self.names.iter().map(|name| &name[..]), &self.unsupported, Some(folders), &files);
        ParquetTable { file_columns, facts: OnceLock::new(), ..self.clone() }
    }

    /// Whether a column has the [numbers of the rows](file_columns::first_number).
    pub(crate) fn numbers_rows(&self, column: usize) -> bool {
        self.file_columns.has(column) && self.file_columns.numbers_rows(column)
    }

    /// A table with other files, of which a scan only reads these columns. It's an error if one of them can't be read there, or if this can only be a part of what it is in all files.
    pub(crate) fn with_files(&self, files: Vec<ParquetFile>, reads: &BTreeSet<usize>, zone: Zone) -> Result<ParquetTable> {
        // These say what the columns should be like.
        let first = if self.columns_of == ColumnsOf::First { &self.files[..1] } else { &self.files[..] };
        let all: Vec<ParquetFile> = first.iter().chain(&files).cloned().collect();
        let ((all, of_file), (different, _)) = (schemas(&all), schemas(first));
        let of_file: Arc<[u32]> = of_file[first.len()..].into();
        let mut columns: Vec<TableColumn> = vec![];
        for (place, name) in columns_of_all(&different, self.columns_of) {
            let start = columns.len();
            let of = |files: &[ParquetFile], columns: &mut Vec<TableColumn>| {
                let in_files: Vec<Option<&FileColumn>> = files.iter().map(|file| file.metadata.schema.column(place, name)).collect();
                in_all_files(name, &in_files, 0, self.columns_of, zone, columns)
            };
            let Ok(ty) = of(&different, &mut columns) else { continue };
            let of_first = columns.split_off(start);
            let ty_in_all = of(&all, &mut columns);
            if self.columns_of == ColumnsOf::All && ty_in_all != Ok(ty) && reads.range(start..start + of_first.len()).next().is_some() {
                return Err(Error::NeedsAllFiles);
            }
            // Fields of structs can be missing, and there can be others.
            let mut found: Vec<Option<TableColumn>> = columns.split_off(start).into_iter().map(Some).collect();
            for own in of_first {
                let kinds = match found.iter_mut().find(|found| found.as_ref().is_some_and(|found| found.name == own.name)).and_then(Option::take) {
                    Some(found) => found.files.kinds,
                    None if reads.contains(&columns.len()) => {
                        let in_files: Vec<Option<&FileColumn>> = all.iter().map(|file| file.metadata.schema.column(place, name)).collect();
                        let reason = if own.name == name { difference(name, &all, &in_files, self.columns_of, zone) } else { format!("{DIFFERENT}. {ADVICE}") };
                        return Err(compiler::Error::Unsupported(format!("column `{}`, {reason}", own.name)).into());
                    }
                    // Nobody looks at it, but the others have to keep their numbers.
                    None => vec![],
                };
                columns.push(TableColumn { files: InFiles { kinds, of_file: of_file.clone() }, ..own });
            }
        }
        let names: Vec<String> = files.iter().map(|file| file.storage.name()).collect();
        Ok(ParquetTable { files: Arc::new(files), columns: Arc::new(columns), file_columns: self.file_columns.of_files(&names), known: Default::default(), in_memory: 0, facts: OnceLock::new(), ..self.clone() })
    }

    /// How much memory the table takes while nothing is read from it.
    pub(crate) fn in_memory(&self) -> usize {
        self.in_memory
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.files.iter().any(|file| file.storage.is_remote())
    }

    pub(crate) fn is_repeatable(&self) -> bool {
        self.files.iter().all(|file| file.storage.is_repeatable())
    }

    pub fn schema(&self) -> Schema {
        let (names, composite) = (self.names.clone(), self.composite.clone());
        Schema { facts: self.facts(), names, composite, folders: self.file_columns.folders(), unsupported: self.unsupported.clone(), hidden: self.file_columns.hidden(), numbers_rows: true, read_as: BTreeMap::new() }
    }

    pub(crate) fn facts(&self) -> Facts {
        self.facts.get_or_init(|| self.known_facts()).clone()
    }

    fn known_facts(&self) -> Facts {
        // For each column: its smallest and largest value, and whether there can be nulls.
        let mut known: Vec<(Option<(i64, i64)>, bool)> = vec![(None, false); self.columns.len()];
        // What's in memory next to each other comes one after the other, because there can be hundreds of thousands of these.
        for (i, file) in self.files.iter().enumerate() {
            let in_file: Vec<(&InFile, Type)> = self.columns.iter().map(|column| (&column.files[i], column.ty)).collect();
            for group in &file.metadata.row_groups {
                for ((in_file, ty), (bounds, nullable)) in in_file.iter().zip(&mut known) {
                    if let Some((min, max)) = in_file.values(group, *ty) {
                        let (least, most) = bounds.unwrap_or((min, max));
                        *bounds = Some((min.min(least), max.max(most)));
                    }
                    // Most writers declare all columns as optional, so the footer often knows better.
                    *nullable |= in_file.can_have_nulls(group);
                }
            }
        }
        let column = |(column, (bounds, nullable)): (&TableColumn, (Option<(i64, i64)>, bool))| {
            // Without any values, all bounds are right.
            let (min, max) = bounds.unwrap_or((0, 0));
            Column::new(column.ty, Bounds { min, max, nullable })
        };
        let in_last = self.files.last().map_or(0, |file| file.metadata.row_groups.iter().map(|group| group.rows).sum());
        let of_files = self.file_columns.facts().chain([file_columns::row_numbers(self.files.len(), in_last)]);
        Facts::exact(self.row_groups().map(|group| group.rows).sum(), self.columns.iter().zip(known).map(column).chain(of_files).collect())
    }

    pub(crate) fn type_of(&self, column: usize) -> Type {
        self.columns.get(column).map_or_else(|| self.file_columns.type_of(column), |column| column.ty)
    }

    /// Whether the footers have the smallest and largest value of a column, at least for some row groups.
    pub(crate) fn has_extremes(&self, column: usize) -> bool {
        let of_file = |column: &TableColumn, file: usize| self.files[file].metadata.row_groups.iter().any(|group| column.files[file].extremes(group).is_some());
        self.columns.get(column).map_or_else(|| !self.file_columns.type_of(column).is_text(), |column| (0..self.files.len()).any(|file| of_file(column, file)))
    }

    /// What the footers say about some columns, for each row group where these conditions are true for all rows. Then how many rows that are, and
    /// how many have to be read for the others, and the table without the first ones.
    pub(crate) fn extremes(&self, columns: &[ExtremeColumn], conditions: &[Condition]) -> (Vec<Extremes>, [usize; 2], ParquetTable) {
        let (mut all, mut rows, mut left, mut known) = (vec![], 0, 0, HashSet::new());
        let groups = self.files.iter().enumerate().flat_map(|(file, ParquetFile { metadata, .. })| metadata.row_groups.iter().enumerate().map(move |(number, group)| (file, number, group)));
        for (file, number, group) in groups {
            let in_file = |column: usize| &self.columns[column].files[file];
            // How many rows have a value in a column.
            let present = |column: usize| Some(group.rows - in_file(column).nulls(group)?);
            let of_file = |column: usize| self.file_columns.has(column);
            let always_holds = |condition: &Condition| {
                if of_file(condition.column) {
                    return !self.file_columns.numbers_rows(condition.column) && self.file_columns.can_match(file, condition);
                }
                let bounds = in_file(condition.column).bounds(group);
                present(condition.column) == Some(group.rows) && bounds.is_some_and(|(min, max)| condition.always_holds(min, max))
            };
            let extremes = |column: &ExtremeColumn| {
                let count = |rows: usize| [Some(rows as i64), Some(0)];
                match *column {
                    ExtremeColumn::Rows => Some(count(group.rows)),
                    ExtremeColumn::Present(number) | ExtremeColumn::Values(number) if of_file(number) => self.file_columns.extremes(file, column, group.rows),
                    ExtremeColumn::Present(number) => present(number).map(count),
                    ExtremeColumn::Values(number) if present(number) == Some(0) => Some([None; 2]),
                    ExtremeColumn::Values(number) => in_file(number).extremes(group).map(|(min, max)| [Some(min), Some(max)]),
                }
            };
            if conditions.iter().all(always_holds)
                && let Some(extremes) = columns.iter().map(extremes).collect()
            {
                all.push(extremes);
                rows += group.rows;
                known.insert((file, number));
            } else if conditions.iter().all(|condition| if of_file(condition.column) { self.file_columns.can_match(file, condition) } else { in_file(condition.column).can_match(group, |leaf| group.can_match(condition, leaf)) }) {
                left += group.rows;
            }
        }
        (all, [rows, left], ParquetTable { known: Arc::new(known), ..self.clone() })
    }

    /// The table with only those row groups that another version of it doesn't have.
    pub(crate) fn without_others(&self, others: &ParquetTable) -> ParquetTable {
        let all = self.files.iter().enumerate().flat_map(|(file, ParquetFile { metadata, .. })| (0..metadata.row_groups.len()).map(move |number| (file, number)));
        ParquetTable { known: Arc::new(all.filter(|group| !others.known.contains(group)).collect()), ..self.clone() }
    }

    /// Splits the table into morsels, with the range of each column that they need. Leaves out row
    /// groups where no row can pass the filter, according to the footer, and the last ones if the others
    /// have enough rows.
    pub(crate) fn morsels(&self, scan: &Scan, chosen: Option<&ChosenRows>) -> Vec<(Morsel, Fetch)> {
        let (mut morsels, stored) = (vec![], self.stored_columns(&scan.columns));
        // Nobody knows where the first of these rows are.
        let enough = scan.enough.filter(|_| chosen.is_none());
        let mut next = 0;
        for (place, file, row_group) in self.needed_for(scan, enough) {
            let ParquetFile { storage, metadata } = &self.files[file];
            let rows = metadata.row_groups[row_group].rows;
            let count = self.parts_of(&metadata.row_groups[row_group]);
            if chosen.is_some_and(|chosen| !chosen.has_any(place..place + count)) {
                continue;
            }
            let ranges = self.leaves(&stored, file).0.into_iter().map(|leaf| metadata.row_groups[row_group].range(leaf)).collect();
            let number = if scan.finds_places { place } else { next };
            next += count;
            let fetch = Fetch { number, file: storage.clone(), ranges, padding: PADDING, least: vec![] };
            let places = chosen.map(|chosen| chosen.stretches(place..place + count, rows).map(Stretch::from).collect());
            morsels.push((Morsel { number, place, file, row_group, parts: None, places, is_sample: false, fetched: None, least: vec![], is_ruled_out: false }, fetch));
        }
        morsels
    }

    /// The same morsels, but without the data that nobody needs, according to Bloom filters and page indexes.
    pub(crate) fn narrowed(&self, morsels: Vec<(Morsel, Fetch)>, scan: &Scan, skipping: Skipping, stop: &Stop) -> impl Stream<Item = (Morsel, Fetch)> + Send + 'static + use<> {
        let (table, stored, stop) = (Arc::new(self.clone()), Arc::new(self.stored_columns(&scan.columns)), stop.clone());
        let narrow = move |(morsel, fetch): (Morsel, Fetch)| {
            let can_fetch_less = skipping.fetches_less && (skipping.pages.is_some() || morsel.places.is_some());
            if skipping.searches.is_none() && !can_fetch_less {
                return future::ready((morsel, fetch)).left_future();
            }
            let mut narrowing = Box::pin(table.clone().narrow(morsel, fetch, stored.clone(), skipping.clone(), stop.clone()));
            // What's in memory already costs nothing, and the answer counts right away.
            match narrowing.as_mut().now_or_never() {
                Some(done) => future::ready(done).left_future(),
                None => tokio::spawn(narrowing).map(|done| done.expect("asking doesn't panic")).right_future(),
            }
        };
        stream::iter(morsels).map(narrow).buffered(ASKED_AT_ONCE)
    }

    async fn narrow(self: Arc<Self>, mut morsel: Morsel, mut fetch: Fetch, stored: Arc<Vec<(usize, Vec<usize>)>>, skipping: Skipping, stop: Stop) -> (Morsel, Fetch) {
        let file = &*fetch.file;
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
        let is_in_memory = || fetch.ranges.first().is_none_or(|range| file.cached(range.clone(), PADDING).is_some());
        if can_pass && skipping.fetches_less && (skipping.pages.is_some() || morsel.places.is_some()) && !is_in_memory() {
            can_pass = self.fetch_less(&mut morsel, &mut fetch, group, &stored, &skipping, &stop).await;
        }
        if can_pass { (morsel, fetch) } else { (Morsel { is_ruled_out: true, ..morsel }, Fetch { ranges: vec![], ..fetch }) }
    }

    /// Finds out which pages are needed, and only fetches these. Returns whether there are any.
    async fn fetch_less(&self, morsel: &mut Morsel, fetch: &mut Fetch, group: &RowGroup, stored: &[(usize, Vec<usize>)], skipping: &Skipping, stop: &Stop) -> bool {
        let file = fetch.file.clone();
        let (leaves, places) = self.leaves(stored, morsel.file);
        // Pages of columns with lists don't say how many values their rows have.
        let mut are_flat = vec![true; leaves.len()];
        for ((column, _), leaf) in stored.iter().zip(places) {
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
            morsel.places = Some(pages.select(self, morsel.file, group, stop, |range| index.get(&*file, range)).unwrap_or_else(all));
        }
        let rows: Vec<Range<usize>> = morsel.places.iter().flatten().map(|stretch| stretch.rows.clone()).collect();
        let mut ranges = vec![];
        let columns = (0..leaves.len()).map(|leaf| {
            let places = of_pages(leaf).and_then(|range| index.get(&*file, &range));
            OfColumn::new(places.as_deref(), group.range(leaves[leaf]), group.rows, &rows, if skipping.always { 0 } else { GAP }, &mut ranges)
        });
        let columns = columns.collect();
        let before = fetch.bytes();
        let less = Fetch { ranges, least: fetch.least.clone(), file, ..*fetch };
        if less.bytes() < before {
            skipping.unread.fetch_add(before - less.bytes(), Relaxed);
            (*fetch, morsel.fetched) = (less, Some(Arc::new(columns)));
        }
        !rows.is_empty()
    }

    /// The same with numbers that start here, if others come before this table. Also returns how many numbers they have.
    pub(crate) fn morsels_after(&self, first: usize, scan: &Scan) -> (Vec<(Morsel, Fetch)>, usize) {
        let mut morsels = self.morsels(scan, None);
        let count = morsels.last().map_or(0, |(morsel, _)| morsel.number + self.parts_of(&self.files[morsel.file].metadata.row_groups[morsel.row_group]));
        for (morsel, fetch) in &mut morsels {
            (morsel.number, fetch.number) = (morsel.number + first, fetch.number + first);
        }
        (morsels, count)
    }

    /// The columns of a file that some of these need, each of them once. Whether a struct is there comes from the same one as a field that's read anyway. Also returns
    /// which of them each one needs, if the file has it.
    fn leaves(&self, stored: &[(usize, Vec<usize>)], file: usize) -> (Vec<usize>, Vec<Option<usize>>) {
        let in_file = |number: usize| self.columns[number].files[file].own();
        let of_values = stored.iter().filter(|(number, _)| matches!(in_file(*number), InFile::Values { .. }));
        let mut leaves: Vec<usize> = of_values.filter_map(|(number, _)| in_file(*number).leaf()).collect();
        let mut places = vec![];
        for (number, _) in stored {
            let leaf = in_file(*number).leaf_among(&leaves);
            places.push(leaf.map(|leaf| leaves.iter().position(|other| *other == leaf).unwrap_or(leaves.len())));
            leaves.extend(leaf.filter(|leaf| !leaves.contains(leaf)));
        }
        (leaves, places)
    }

    /// What some columns need, if the columns of a scan decided about what was fetched. Usually, they are the same.
    fn wanted(&self, columns: &TextKernels, of_scan: &TextKernels, file: usize) -> Wanted {
        let leaves = self.leaves(&self.stored_columns(of_scan.columns), file).0;
        let columns = self.stored_columns(columns.columns);
        let place = |(number, _): &(usize, Vec<usize>)| {
            let leaf = self.columns[*number].files[file].leaf_among(&leaves).expect("columns that aren't there are constants");
            leaves.iter().position(|other| *other == leaf).expect("it was fetched")
        };
        Wanted { places: columns.iter().map(place).collect(), columns, leaves }
    }

    /// Those that have to be read from the files, see [`stored_columns`].
    fn stored_columns(&self, columns: &[PipelineColumn]) -> Vec<(usize, Vec<usize>)> {
        stored_columns(columns).into_iter().filter(|(number, _)| *number < self.columns.len()).collect()
    }

    /// For the record of a statement: how much of it a scan reads.
    pub(crate) fn reading(&self, scan: &Scan, morsels: &[(Morsel, Fetch)]) -> String {
        let bytes: u64 = morsels.iter().flat_map(|(_, fetch)| &fetch.ranges).map(|range| range.end - range.start).sum();
        let (columns, more) = (self.stored_columns(&scan.columns).len(), self.files.len() - 1);
        let files = if more > 0 { format!(" and {} more files", grouped(more)) } else { String::new() };
        format!("  reading {}{files}: {} of {} row groups, {columns} of {} columns, {:.1} MB", self.files[0].storage.name(), grouped(morsels.len()), grouped(self.row_groups().count()), self.columns.len(), bytes as f64 / 1e6)
    }

    /// How many rows each part of the table has.
    pub(crate) fn sizes(&self) -> impl Iterator<Item = usize> {
        self.row_groups().flat_map(|group| (0..group.rows).step_by(self.rows_of_part).map(|start| (group.rows - start).min(self.rows_of_part)))
    }

    fn parts_of(&self, group: &RowGroup) -> usize {
        group.rows.div_ceil(self.rows_of_part)
    }

    fn row_groups(&self) -> impl Iterator<Item = &RowGroup> {
        self.files.iter().flat_map(|file| &file.metadata.row_groups)
    }

    /// The row groups for that, each with the number of its file.
    fn needed(&self, scan: &Scan) -> impl Iterator<Item = (usize, usize)> {
        self.needed_for(scan, scan.enough).map(|(_, file, group)| (file, group))
    }

    /// The same if this many rows are enough. The first number is the one that the first part of a row group has among those of all files.
    fn needed_for(&self, scan: &Scan, enough: Option<usize>) -> impl Iterator<Item = (usize, usize, usize)> {
        let Scan { conditions, text_conditions, key_conditions, text_key_conditions, .. } = scan;
        let needed_files = self.file_columns.needed_files(scan);
        let groups = self.files.iter().enumerate().flat_map(|(i, file)| file.metadata.row_groups.iter().enumerate().map(move |(number, group)| (i, number, group)));
        let mut next = 0;
        let groups = groups.map(move |found| {
            let first = next;
            next += self.parts_of(found.2);
            (first, found)
        });
        let mut rows = 0;
        let has_enough = move |group: &RowGroup| {
            let has_enough = enough.is_some_and(|enough| rows >= enough);
            rows += group.rows;
            has_enough
        };
        let can_match = |file: usize, group: &RowGroup| {
            let in_file = |column: usize| &self.columns[column].files[file];
            // The others are about whole files.
            let in_files = |column: usize| !self.file_columns.has(column);
            conditions.iter().filter(|c| in_files(c.column)).all(|c| in_file(c.column).can_match(group, |leaf| group.can_match(c, leaf)))
                && key_conditions.iter().filter(|c| in_files(c.column)).all(|c| in_file(c.column).can_match(group, |leaf| group.can_match_key(c, leaf)))
                && text_conditions.iter().filter(|c| in_files(c.column)).all(|c| in_file(c.column).can_match_text(group, |leaf| self.files[file].metadata.can_match_text(group, c, leaf)))
                && text_key_conditions.iter().filter(|c| in_files(c.column)).all(|c| in_file(c.column).can_match_text(group, |leaf| self.files[file].metadata.can_match_text_key(group, c, leaf)))
        };
        let mut has_enough = has_enough;
        let is_known = |file: usize, number: usize| self.known.contains(&(file, number));
        groups.take_while(move |(_, (_, _, group))| !has_enough(group)).filter(move |(_, (file, number, group))| needed_files[*file] && can_match(*file, group) && !is_known(*file, *number)).map(|(place, (file, number, _))| (place, file, number))
    }

    /// About how much memory a thread needs for its columns while it reads these row groups. That's only a guess, so it doesn't look at all of them.
    pub(crate) fn usual_memory(&self, scan: &Scan, morsels: &[(Morsel, Fetch)]) -> usize {
        let of_column = |number: usize| {
            let len = |morsel: &Morsel| {
                let Some(leaf) = self.columns[number].files[morsel.file].leaf() else { return 0 };
                self.files[morsel.file].metadata.row_groups[morsel.row_group].uncompressed_len(leaf).unwrap_or(MOST_AT_ONCE)
            };
            // Buffers can have twice as much room as they need.
            LEAST + 2 * morsels.iter().take(100).map(|(morsel, _)| len(morsel)).max().unwrap_or(0).min(MOST_AT_ONCE)
        };
        self.stored_columns(&scan.columns).iter().map(|(number, _)| of_column(*number)).sum()
    }

    /// How many rows there are in the row groups that a scan can't leave out.
    pub(crate) fn needed_rows(&self, scan: &Scan) -> usize {
        self.needed(scan).map(|(file, group)| self.files[file].metadata.row_groups[group].rows).sum()
    }

    /// How many of these row groups there are, and how many bytes some columns have in them.
    pub(crate) fn needed_size(&self, scan: &Scan, columns: &BTreeSet<usize>) -> (usize, u64) {
        self.needed(scan).fold((0, 0), |(count, bytes), (file, group)| {
            let ranges = columns.iter().filter_map(|column| self.columns.get(*column)?.files[file].leaf()).map(|leaf| self.files[file].metadata.row_groups[group].range(leaf));
            (count + 1, bytes + ranges.map(|range| range.end - range.start).sum::<u64>())
        })
    }

    /// Only keeps some of the rows, from many places.
    pub(crate) fn sample(&self, scan: &Scan, morsels: &mut Vec<(Morsel, Fetch)>) {
        // Pages with text are always decompressed as a whole. Of others, that's only the start, but if they are somewhere else, all of
        // them have to get here.
        const START: usize = 64 << 10;
        let (stored, is_remote) = (self.stored_columns(&scan.columns), self.is_remote());
        let most = |number: usize| if is_remote || self.columns[number].ty.is_text() { usize::MAX } else { START };
        let bytes = |range: &Range<u64>, number: usize| ((range.end - range.start) as usize).min(most(number));
        // Several columns can share a range, but then one of them only needs very little of it.
        let bytes = morsels.iter().flat_map(|(_, fetch)| fetch.ranges.iter().zip(&stored).map(|(range, (number, _))| bytes(range, *number))).sum();
        let all = std::mem::take(morsels);
        let mut wanted = sample::parts(all.len(), bytes).peekable();
        morsels.extend(all.into_iter().enumerate().filter(|(i, _)| wanted.next_if_eq(i).is_some()).map(|(_, morsel)| morsel));
        let parts = morsels.len();
        for (morsel, _) in morsels {
            let places = sample::places(self.files[morsel.file].metadata.row_groups[morsel.row_group].rows, parts);
            (morsel.places, morsel.is_sample) = (Some(places.into_iter().map(Stretch::from).collect()), true);
        }
    }

    /// Puts the morsels first that can have the best rows by any of the keys, according to the footer. Returns a bound for the best rows by each of them, if
    /// there are as many as needed and all of them pass the filter. For groups, it's only a guess, as if the first morsel had enough of them.
    pub(crate) fn best_first(&self, morsels: &mut [(Morsel, Fetch)], BestFirst { keys, needed, are_groups }: &BestFirst) -> Vec<Bound> {
        // Where each morsel comes by any of the keys, by its number.
        let mut places = vec![usize::MAX; morsels.iter().map(|(morsel, _)| morsel.number + 1).max().unwrap_or(0)];
        let bounds = keys.iter().map(|key| {
            let bound = self.best_by(morsels, key, if *are_groups { 1 } else { *needed });
            morsels.iter().enumerate().for_each(|(place, (morsel, _))| places[morsel.number] = places[morsel.number].min(place));
            bound
        });
        let bounds = bounds.collect();
        morsels.sort_by_key(|(morsel, _)| places[morsel.number]);
        bounds
    }

    /// The same for one of the keys.
    fn best_by(&self, morsels: &mut [(Morsel, Fetch)], key: &FirstKey, needed: usize) -> Bound {
        let column = self.columns.get(key.column);
        let descending = key.text.is_some_and(|text| text.descending);
        let mut largest = vec![];
        for (morsel, fetch) in &mut *morsels {
            let metadata = &self.files[morsel.file].metadata;
            let group = &metadata.row_groups[morsel.row_group];
            let [least, most] = match column {
                Some(TableColumn { ty, files, .. }) => {
                    let in_file = &files[morsel.file];
                    ends_by(key, || in_file.values(group, *ty), || in_file.texts(group, metadata), in_file.can_have_nulls(group))
                }
                None => self.file_columns.first_by(morsel.file, key).map(start),
            };
            morsel.least.push(least.clone());
            fetch.least.push(least);
            largest.push((most, group.rows));
        }
        morsels.sort_by_cached_key(|(Morsel { least, .. }, _)| least.last().map(|least| (least.word, least.text_in_order(descending))));
        Bound::of_enough(largest, needed, descending)
    }

    /// Passes the needed rows of a morsel on. `sharing` can give parts of them to other threads.
    pub(crate) fn run(&self, morsel: Morsel, data: &Fetched, reading: &Reading, buffers: &mut Vec<Buffers>, memory: &ReadMemory, sink: &mut impl Sink, sharing: &Sharing) -> Result<()> {
        let file = morsel.file;
        let Some(cast) = reading.casts.of_file(self, file) else {
            return self.run_as_stored(morsel, data, reading, reading.columns, buffers, memory, sink, sharing);
        };
        let explain = |column: usize, error: Error| cast.explained(reading.casts.scan, self, file, column, error);
        let sink = &mut SideSink::new(&cast.shared, sink, Some(&explain));
        self.run_as_stored(morsel, data, reading, &cast.kernels, buffers, memory, sink, sharing)
    }

    /// The same with the columns as the file has them. What was fetched goes by those of the scan.
    fn run_as_stored(
        &self,
        mut morsel: Morsel,
        data: &Fetched,
        Reading { chosen, skipping, columns: of_scan, stop, .. }: &Reading,
        columns: &TextKernels,
        buffers: &mut Vec<Buffers>,
        memory: &ReadMemory,
        sink: &mut impl Sink,
        sharing: &Sharing,
    ) -> Result<()> {
        if stop.is_stopped() || !stop.needs(morsel.number) || !stop.is_needed(&morsel.least) {
            return Ok(());
        }
        let row_group = &self.files[morsel.file].metadata.row_groups[morsel.row_group];
        let count = self.parts_of(row_group);
        let wanted = self.wanted(columns, of_scan, morsel.file);
        buffers.resize_with(wanted.columns.len(), Buffers::default);
        let mut searched = BTreeMap::new();
        let parts = match morsel.parts.take() {
            Some(parts) => Some(parts),
            None if morsel.is_ruled_out => None,
            None => {
                let filter = skipping.pages.as_deref();
                let read = |range: &Range<u64>| self.files[morsel.file].storage.cached(range.clone(), 0);
                let selected = morsel.places.take().or_else(|| filter?.select(self, morsel.file, row_group, stop, read));
                let stretches = selected.unwrap_or_else(|| vec![Stretch::from(0..row_group.rows)]);
                let is_needed = !stretches.is_empty() && !self.is_ruled_out_by_dictionary(&morsel, skipping, data, &wanted, buffers, memory, &mut searched)?;
                is_needed.then(|| parts::split(stretches, count, self.rows_of_part, filter))
            }
        };
        let Some(parts) = parts else {
            // Others may wait for these numbers.
            for number in morsel.number..morsel.number + count {
                sink.start_morsel(number);
                sink.end_morsel();
            }
            return Ok(());
        };
        let mut chosen = chosen.map(|chosen| chosen.of_morsels(morsel.place..morsel.place + count, columns.columns));
        let mut work = Work::new(parts, count);
        // Usually, the parts are in order, and this only happens once.
        while !work.parts.is_empty() {
            let mut batch = self.readers(&morsel, data, columns, &wanted, buffers, memory, std::mem::take(&mut searched))?;
            let mut next = 0;
            while let Some(part) = work.next(next) {
                next = part.number + 1;
                let is_done = || stop.is_stopped() || !stop.needs(morsel.number + part.number) || !stop.is_needed(&morsel.least);
                if is_done() {
                    continue;
                }
                sink.start_morsel(morsel.number + part.number);
                for Stretch { rows: all, least } in part.stretches {
                    for start in all.clone().step_by(BATCH) {
                        if is_done() || !stop.is_needed(&least) {
                            break;
                        }
                        let rows = BATCH.min(all.end - start);
                        batch.start(start, rows);
                        match &mut chosen {
                            Some(chosen) => unsafe { chosen.batch(start..start + rows, &mut batch, sink)? },
                            None => unsafe { sink.batch(&mut batch, rows)? },
                        }
                        sharing.share(&mut work, rows, || self.opening(&morsel, data, &wanted, memory), |given| Morsel { parts: Some(given), ..morsel.clone() })?;
                    }
                }
                sink.end_morsel();
            }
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
        wanted: &Wanted,
        buffers: &mut [Buffers],
        memory: &ReadMemory,
        searched: &mut BTreeMap<usize, Vec<Page<'d>>>,
    ) -> Result<bool> {
        let Some(searches) = &skipping.searches else { return Ok(false) };
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        let Wanted { columns, leaves, places } = wanted;
        for (((number, _), range), buffers) in columns.iter().zip(places).zip(buffers).filter(|(((number, _), _), _)| searches.is_about(*number)) {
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
    fn opening(&self, morsel: &Morsel, data: &Fetched, wanted: &Wanted, memory: &ReadMemory) -> Result<Opening> {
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
        columns: &'b TextKernels,
        wanted: &'b Wanted,
        buffers: &'b mut [Buffers],
        memory: &'b ReadMemory,
        mut searched: BTreeMap<usize, Vec<Page<'b>>>,
    ) -> Result<RowGroupBatch<'b>> {
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        let Wanted { columns: wanted, leaves, places } = wanted;
        let mut readers = vec![];
        for (((number, outputs), range), buffers) in wanted.iter().zip(places.iter().copied()).zip(buffers) {
            let column = &self.columns[*number];
            let ty = if let InFile::Converted { from, .. } = &column.files[morsel.file] { from.without_small() } else { column.ty };
            let place = Place { file, column };
            let Buffers { numbers, text, lists, present, pages: counted, fixed, .. } = buffers;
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
                    let questions = if nesting.lists.len() == 1 { Questions::new(of, columns, outputs, answers) } else { None };
                    ReaderKind::Lists(Box::new(ListReader::new(ty, &nesting, [deepest, most], values, lists, questions, columns.needs(outputs), columns, outputs, memory)))
                }
                InFile::Presence(presence) => {
                    let (_, most, lists) = *presence.leaves.iter().find(|(leaf, ..)| *leaf == leaves[range]).expect("it's one of them");
                    let pages = if presence.level > 0 { pages(HasLevels { repetition: lists > 0, definition: true }, true)? } else { vec![] };
                    let repetition = (lists > 0).then(|| (u8::BITS - lists.leading_zeros()) as usize);
                    ReaderKind::Presence(Box::new(PresentReader::new(Definition { present: presence.level, most }, repetition, pages, present, memory)))
                }
                InFile::Values { physical, conversion, nesting: Some(nesting), .. } => {
                    let of = std::iter::successors(values_of(ty), |ty| values_of(*ty)).last().expect("it's a list");
                    let needs = columns.needs(outputs);
                    // How many values a list has is at the start of each page.
                    let pages = pages(HasLevels { repetition: true, definition: true }, morsel.is_sample || needs == Needs::Count)?;
                    let (lists, answers) = lists.both();
                    // The values can be lists as well.
                    let questions = if nesting.lists.len() == 1 { Questions::new(of, columns, outputs, answers) } else { None };
                    let values = if of.is_text() {
                        let is_same = |(column, item): &(usize, ConstantItem)| {
                            let ConstantItem::Bytes(text) = item else { unreachable!("it's compared with texts") };
                            (Some(columns.is_same(*column, text)), None, ColumnType::Int32)
                        };
                        let mut of_texts: Vec<_> = questions.iter().flat_map(|questions| questions.wanted.iter().map(is_same)).collect();
                        of_texts.push((None, None, ColumnType::Text));
                        let plain = of_texts.len() - 1;
                        Values::Text(Box::new(TextReader::new(None, kind_of(of, *conversion, true), pages, text, of_texts, memory)), plain)
                    } else {
                        Values::Numbers(Box::new(ColumnReader::new(of.stored(), *physical, *conversion, None, pages, numbers, memory)))
                    };
                    ReaderKind::Lists(Box::new(ListReader::new(ty, nesting, [nesting.lists.len() as u8, nesting.value], values, lists, questions, needs, columns, outputs, memory)))
                }
                InFile::Values { physical, conversion, level, nesting: None, .. } => {
                    let levels = (*level > 0).then_some(Definition { present: *level, most: *level });
                    let pages = pages(HasLevels { repetition: false, definition: levels.is_some() }, morsel.is_sample)?;
                    let is_large = is_large(ty, outputs.iter().map(|output| &columns.columns[*output]));
                    if ty.is_text() || is_large {
                        let wide = if is_large { Some(WideKind::Decimals(*physical)) } else {
                            let is_part = |output: &usize| matches!(columns.columns[*output].function, Some(compiler::TextFunction::IntervalPart { .. }));
                            kind_of(ty, *conversion, !outputs.iter().all(is_part))
                        };
                        ReaderKind::Text(Box::new(TextReader::new(levels, wide, pages, text, outputs_of(columns, outputs), memory)))
                    } else {
                        ReaderKind::Numbers(Box::new(ColumnReader::new(ty.stored(), *physical, *conversion, levels, pages, numbers, memory)))
                    }
                }
            };
            readers.push(Reader { kind, next: 0, place });
        }
        let find = |column: usize| wanted.iter().enumerate().find_map(|(i, (_, outputs))| Some((i, outputs.iter().position(|output| *output == column)?)));
        let places = (0..columns.columns.len()).map(find).collect();
        let numbers = columns.columns.iter().position(|column| !column.is_calculated(columns.columns) && self.file_columns.numbers_rows(column.number)).map(|column| {
            let before = file.metadata.row_groups[..morsel.row_group].iter().map(|group| group.rows).sum::<usize>();
            RowNumbers { column, first: file_columns::first_number(morsel.file) + before as i64, numbers: vec![] }
        });
        Ok(RowGroupBatch { readers, places, of_file: OfFile::new(columns, &self.file_columns, morsel.file), numbers, start: 0, rows: 0 })
    }
}

impl Morsel {
    /// What was read of a column, given by its number among those that were.
    fn pieces<'d, 'm>(&'m self, column: usize, data: &'d Fetched) -> Vec<Piece<'d>>
    where
        'm: 'd,
    {
        match &self.fetched {
            Some(fetched) => fetched[column].pieces(&data.ranges),
            None => vec![Piece::Pages { data: &data.ranges[column], starts: None }],
        }
    }
}

/// What a scan does with all of its morsels.
pub(crate) struct Reading<'a, 'c> {
    pub chosen: Option<&'a ChosenRows>,
    pub skipping: &'a Skipping,
    pub columns: &'a TextKernels<'a>,
    pub casts: &'a Casts<'c>,
    pub stop: &'a Stop,
}

/// The first and the last start that rows can have by a key, given the smallest and largest value of its column, as a number or as text, and whether it can be null.
fn ends_by<'t>(key: &FirstKey, values: impl FnOnce() -> Option<(i64, i64)>, texts: impl FnOnce() -> Option<[Option<&'t [u8]>; 2]>, nullable: bool) -> [Start; 2] {
    if key.text.is_some() {
        return key.first_texts(texts(), nullable).map(start);
    }
    let (least, most) = key.first_words(values(), nullable).unwrap_or((u64::MAX, u64::MAX));
    [least, most].map(|word| Start { word, text: None })
}

fn start((word, text): (u64, Option<&[u8]>)) -> Start {
    Start { word, text: text.map(|text| text.into()) }
}

/// What a morsel needs from its file.
struct Wanted {
    /// The numbers of the columns, and where they go, see [`stored_columns`].
    columns: Vec<(usize, Vec<usize>)>,
    /// Those of the file that were fetched, and which of them each one needs.
    leaves: Vec<usize>,
    places: Vec<usize>,
}

struct Reader<'a> {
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
}

/// The [numbers of the rows](file_columns::first_number), if a query needs them.
struct RowNumbers {
    /// Which column of the query they are.
    column: usize,
    /// Of the first row in the row group.
    first: i64,
    numbers: Vec<i64>,
}

/// The current batch of a row group.
struct RowGroupBatch<'a> {
    readers: Vec<Reader<'a>>,
    /// Where each column of the query is: its reader, and which of its outputs it is. The others are the same for the whole file, or nothing asks for them, because they
    /// are calculated from others.
    places: Vec<Option<(usize, usize)>>,
    of_file: OfFile<'a>,
    numbers: Option<RowNumbers>,
    /// Its first row in the row group, and how many it has.
    start: usize,
    rows: usize,
}

impl RowGroupBatch<'_> {
    /// Moves on to other rows, after all that it had before.
    fn start(&mut self, start: usize, rows: usize) {
        (self.start, self.rows) = (start, rows);
    }

    /// `are_last` is whether nothing will need other rows of the batch, if there are some.
    fn read(&mut self, column: usize, rows: Option<&[u32]>, are_last: bool) -> Result<Option<ColumnBatch>> {
        let Some((reader, output)) = self.places[column] else {
            if let Some(RowNumbers { first, numbers, .. }) = self.numbers.as_mut().filter(|numbers| numbers.column == column) {
                let first = *first + self.start as i64;
                numbers.clear();
                numbers.reserve(BATCH + ROWS_PER_STEP);
                match rows {
                    None => numbers.extend(first..first + self.rows as i64),
                    Some(rows) => numbers.extend(rows.iter().map(|row| first + *row as i64)),
                }
                return Ok(Some(ColumnBatch { values: numbers.as_ptr().cast(), valid: null() }));
            }
            return self.of_file.column(column).map(Some);
        };
        let place = self.readers[reader].place;
        reading(|| place.to_string(), || self.read_trusted((reader, output), rows, are_last))
    }

    /// Panics if the file is broken.
    fn read_trusted(&mut self, (reader, output): (usize, usize), rows: Option<&[u32]>, are_last: bool) -> Result<Option<ColumnBatch>> {
        let Reader { kind, next, .. } = &mut self.readers[reader];
        let end = self.start + self.rows;
        Ok(match kind {
            // Picking some of the rows wouldn't be faster.
            ReaderKind::Presence(_) if rows.is_some() => None,
            ReaderKind::Presence(reader) => {
                assert!(*next <= self.start, "nothing is read twice");
                reader.skip(self.start - std::mem::replace(next, end));
                Some(reader.read(self.rows))
            }
            ReaderKind::Numbers(reader) => {
                assert!(*next <= self.start, "nothing is read twice");
                reader.skip(self.start - std::mem::replace(next, self.start));
                let batch = match rows {
                    None => Some(reader.read(self.rows)),
                    Some(rows) => reader.read_some(self.rows, rows),
                };
                if batch.is_some() {
                    *next = end;
                }
                batch
            }
            ReaderKind::Text(reader) => {
                let before = std::mem::replace(next, end);
                if before < end {
                    reader.skip(self.start - before);
                    reader.load(self.rows, rows, are_last);
                }
                Some(reader.output(output, rows)?)
            }
            ReaderKind::Lists(reader) => {
                let before = std::mem::replace(next, end);
                if before < end {
                    reader.skip(self.start - before)?;
                    reader.load(self.rows, rows, are_last)?;
                }
                Some(reader.output(output, rows)?)
            }
        })
    }
}

impl Columns for RowGroupBatch<'_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        Ok(self.read(column, None, false)?.expect("all rows can always be read"))
    }

    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Result<Option<ColumnBatch>> {
        self.read(column, Some(rows), are_last)
    }

    fn has_list_values(&self, column: usize) -> bool {
        self.places[column].is_some_and(|(reader, _)| matches!(&self.readers[reader].kind, ReaderKind::Lists(reader) if reader.needs_only_lists()))
    }

    fn has_items(&self, column: usize) -> bool {
        self.places[column].is_some_and(|(reader, _)| matches!(&self.readers[reader].kind, ReaderKind::Lists(reader) if reader.has_values_at_places()))
    }

    fn items(&mut self, column: usize, places: &[Vec<i64>], rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        let (reader, _) = self.places[column].expect("it's a column of the file");
        let Reader { kind: ReaderKind::Lists(reader), next, place } = &mut self.readers[reader] else { unreachable!("it has lists") };
        let read = || {
            assert!(*next <= self.start, "nothing is read twice");
            reader.skip(self.start - std::mem::replace(next, self.start + self.rows))?;
            reader.values_at(places, self.rows, rows)
        };
        reading(|| place.to_string(), read)
    }

    fn list_values(&mut self, column: usize, rows: Option<&mut [u32]>) -> Result<ListValues> {
        let (reader, _) = self.places[column].expect("it's a column of the file");
        let Reader { kind: ReaderKind::Lists(reader), next, place } = &mut self.readers[reader] else { unreachable!("it has lists") };
        let read = || {
            let end = self.start + self.rows;
            if *next < end {
                reader.skip(self.start - *next)?;
                reader.start_values(self.rows);
                *next = end;
            }
            reader.next_values(rows)
        };
        reading(|| place.to_string(), read)
    }
}
