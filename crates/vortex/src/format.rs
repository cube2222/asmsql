//! Vortex files as a [format](FileFormat) of the engine.
//!
//! One or more files are a table, and each file has its own numbers for its columns. A table has pieces of 65,536 rows, about which it knows something: at first what a file says about whole columns,
//! and more once the engine has asked it to [prepare](Table::prepare) a scan, because then it reads the zones of the columns with conditions.
//!
//! Each piece that a scan needs is a part for a thread. Zones that can't match are left out within it. The engine fetches the segments that the others need, and all threads share dictionaries and whatever else goes beyond a single part.

use crate::{
    batch::{Batch, Spaces},
    conditions::Conditions,
    patterns::Pattern,
    file::{Fetched, Needed, PADDING, VortexFile},
    scan::{PART, SharedPieces},
};
use extension::{
    BestPieces, BoxFuture, ColumnBatch, ColumnType, Condition, Facts, Fetch, FileColumn, FileFormat, GivenOption, Hints, InFile, KeyCondition, Memory, Names, NeededFiles, NewTable, NumberDictionary, OpenFile, Opener, Other, Part, PassOn, Piece, Pieces, Preparing, ReadBatch,
    ReadWith, Reader, Reading, Result, Schema, SeveralFiles, Start, Statistics, Storage, StoredColumn, Table, TableColumns, TextCondition, TextKeyCondition, Thread, Type, Values, WrongOption, Zone, sample,
};
use futures_util::{StreamExt, TryStreamExt, stream};
use std::{any::Any, collections::BTreeSet, future::ready, ops::Range, sync::Arc};

pub struct VortexFormat {
    /// How many rows a thread takes at once, a multiple of 64. That's an option so that tests with small files have several of these pieces.
    pub rows_of_piece: usize,
}

impl Default for VortexFormat {
    fn default() -> Self {
        VortexFormat { rows_of_piece: PART }
    }
}

impl FileFormat for VortexFormat {
    fn names(&self) -> &'static Names {
        &Names { name: "vortex", endings: &["vortex"], can_be_compressed: false, functions: &["read_vortex"], options: &[] }
    }

    fn recognizes(&self, start: &[u8]) -> bool {
        start.starts_with(b"VTXF")
    }

    fn check(&self, _options: &[GivenOption]) -> std::result::Result<(), WrongOption> {
        Ok(())
    }

    fn opener(&self, table: &NewTable) -> Arc<dyn Opener> {
        Arc::new(VortexOpener { zone: table.zone, by_name: table.by_name, rows_of_piece: self.rows_of_piece })
    }
}

struct VortexOpener {
    /// Moments are shown in this one.
    zone: Zone,
    /// Whether files can have other columns than the first one.
    by_name: bool,
    rows_of_piece: usize,
}

impl VortexOpener {
    fn files(&self, files: Vec<OpenFile>) -> Vec<OneFile> {
        files.into_iter().map(|OpenFile { file, content, .. }| {
            let opened: Arc<VortexFile> = (content as Arc<dyn Any + Send + Sync>).downcast().expect("this has opened it");
            let of_piece = self.rows_of_piece * opened.rows().div_ceil(self.rows_of_piece).div_ceil(MOST_PIECES).next_power_of_two();
            OneFile { file: opened, storage: file, columns: Arc::new([]), of_piece }
        }).collect()
    }
}

impl Opener for VortexOpener {
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<Result<OpenFile>> {
        Box::pin(async move {
            let opened = VortexFile::open(file.clone(), self.zone).await?;
            Ok(OpenFile { file, size: opened.size(), content: Arc::new(opened), again: None })
        })
    }

    fn knows_columns(&self) -> bool {
        true
    }

    fn table(self: Arc<Self>, files: Vec<OpenFile>, _like: Option<Arc<dyn Table>>) -> BoxFuture<Result<Arc<dyn Table>>> {
        Box::pin(ready(Ok(Arc::new(VortexTable::new(self.files(files), self.by_name)) as _)))
    }

    fn more(&self, files: Vec<OpenFile>, first: &dyn Table, reads: &BTreeSet<usize>) -> Result<Option<Arc<dyn Table>>> {
        let first: &VortexTable = (first as &dyn Any).downcast_ref().expect("this has made it");
        Ok(first.with_files(self.files(files), reads)?.map(|table| Arc::new(table) as _))
    }
}

/// One or more files.
struct VortexTable {
    files: Vec<OneFile>,
    schema: Schema,
    /// See [`SeveralFiles`].
    by_name: bool,
    pieces: Vec<Piece>,
    /// The number of the first piece of each file.
    first_pieces: Vec<usize>,
}

struct OneFile {
    file: Arc<VortexFile>,
    storage: Arc<dyn Storage>,
    /// What each column of the table is in it.
    columns: Arc<[InFile]>,
    /// How many rows each of its pieces has, apart from the last one.
    of_piece: usize,
}

/// The most pieces of a file. With more rows than that, they are larger, because a small file can say that it has any number of rows.
const MOST_PIECES: usize = 1 << 16;

/// One file for each different list of columns, and which one of these each file has.
fn different(files: &[OneFile]) -> (Vec<(String, &[FileColumn])>, Vec<usize>) {
    let mut all: Vec<(String, &[FileColumn])> = vec![];
    let of_file = files.iter().map(|OneFile { file, storage, .. }| {
        all.iter().position(|(_, columns)| *columns == file.columns()).unwrap_or_else(|| {
            all.push((storage.name(), file.columns()));
            all.len() - 1
        })
    });
    let of_file = of_file.collect();
    (all, of_file)
}

/// The same files, now that it's known what each of the stored columns is in them.
fn with_columns(files: Vec<OneFile>, stored: &[StoredColumn], of_file: &[usize]) -> Vec<OneFile> {
    let count = of_file.iter().max().map_or(0, |last| last + 1);
    let kinds: Vec<Arc<[InFile]>> = (0..count).map(|kind| stored.iter().map(|column| column.files[kind]).collect()).collect();
    files.into_iter().zip(of_file).map(|(file, kind)| OneFile { columns: kinds[*kind].clone(), ..file }).collect()
}

/// The pieces of some files, and the number of the first one in each of them.
fn pieces_of(files: &[OneFile]) -> (Vec<Piece>, Vec<usize>) {
    let (mut pieces, mut first) = (vec![], vec![]);
    for (number, OneFile { file, of_piece, .. }) in files.iter().enumerate() {
        first.push(pieces.len());
        pieces.extend((0..file.rows()).step_by(*of_piece).map(|start| Piece { rows: (*of_piece).min(file.rows() - start), file: number }));
    }
    (pieces, first)
}

impl VortexTable {
    /// There's at least one file.
    fn new(files: Vec<OneFile>, by_name: bool) -> Self {
        let (all, of_file) = different(&files);
        let TableColumns { names, types, unsupported, stored } = SeveralFiles { files: all, by_name }.table();
        let files = with_columns(files, &stored, &of_file);
        // What a file says about all of its rows is enough for this.
        let whole: Vec<Piece> = files.iter().enumerate().map(|(file, of)| Piece { rows: of.file.rows(), file }).collect();
        let of_stored: Vec<Type> = stored.iter().map(|column| column.ty).collect();
        let facts = Facts::of_pieces(&whole, &of_stored, |file, column| files[file].known(column, 0..files[file].file.rows()));
        let (pieces, first_pieces) = pieces_of(&files);
        VortexTable { schema: Schema { unsupported, ..Schema::with_types(names, &types, facts) }, files, by_name, pieces, first_pieces }
    }

    /// A table with the same columns, of which a scan only reads some. `None` if other files can change what the columns are.
    fn with_files(&self, files: Vec<OneFile>, reads: &BTreeSet<usize>) -> Result<Option<Self>> {
        let ((first, _), (more, of_file)) = (different(&self.files), different(&files));
        let stored = SeveralFiles { files: first, by_name: self.by_name }.in_more(SeveralFiles { files: more, by_name: self.by_name }, reads)?;
        Ok(stored.map(|stored| {
            let files = with_columns(files, &stored, &of_file);
            let (pieces, first_pieces) = pieces_of(&files);
            VortexTable { files, schema: self.schema.clone(), by_name: self.by_name, pieces, first_pieces }
        }))
    }
}

impl OneFile {
    /// The number that a column of the table has in it. A query can also have conditions about others, such as the names of files, which come after these.
    fn number(&self, column: usize) -> Option<usize> {
        match *self.columns.get(column)? {
            InFile::Same(number) | InFile::Converted { number, .. } => Some(number),
            InFile::Missing => None,
        }
    }

    /// What it says about some rows of a column of the table.
    fn known(&self, column: usize, rows: Range<usize>) -> Statistics<'_> {
        match self.columns[column] {
            InFile::Same(number) => self.file.known_in(number, rows),
            InFile::Converted { number, from, to } => self.file.known_in(number, rows).converted(from, to),
            InFile::Missing => Statistics::only_nulls(rows.len()),
        }
    }

    /// The conditions of a query with its own numbers for the columns. Those about values that are only converted later are left out.
    fn conditions(&self, hints: &Hints) -> Hints {
        let same = |column: usize| if let InFile::Same(number) = *self.columns.get(column)? { Some(number) } else { None };
        Hints {
            conditions: hints.conditions.iter().filter_map(|condition| Some(Condition { column: same(condition.column)?, ..condition.clone() })).collect(),
            text_conditions: hints.text_conditions.iter().filter_map(|condition| Some(TextCondition { column: same(condition.column)?, ..condition.clone() })).collect(),
            key_conditions: hints.key_conditions.iter().filter_map(|condition| Some(KeyCondition { column: same(condition.column)?, ..condition.clone() })).collect(),
            text_key_conditions: hints.text_key_conditions.iter().filter_map(|condition| Some(TextKeyCondition { column: same(condition.column)?, ..condition.clone() })).collect(),
            ..Hints::default()
        }
    }
}

impl Pieces for VortexTable {
    fn pieces(&self) -> &[Piece] {
        &self.pieces
    }

    fn statistics(&self, piece: usize, column: usize) -> Statistics<'_> {
        self.files[self.pieces[piece].file].known(column, self.rows_of(piece))
    }
}

impl Table for VortexTable {
    fn schema(&self) -> Schema {
        self.schema.clone()
    }

    fn pieces(&self) -> Option<&dyn Pieces> {
        Some(self)
    }

    /// Reads the zones of the columns with conditions, and of those that decide which rows are the best ones, in many files at once.
    fn prepare<'s>(self: Arc<Self>, hints: &'s Hints, memory: &'s dyn Memory) -> Preparing<'s> {
        let of_order = hints.best.iter().flat_map(|best| &best.keys).map(|key| key.column);
        let columns: BTreeSet<usize> = Conditions::from(hints).columns().into_iter().chain(of_order).collect();
        Box::pin(async move {
            let read = |of: &OneFile| {
                let (file, columns) = (of.file.clone(), columns.iter().filter_map(|column| of.number(*column)).collect::<Vec<_>>());
                async move { file.read_zones(&columns, memory).await }
            };
            let all: Vec<_> = self.files.iter().map(read).collect();
            stream::iter(all).buffer_unordered(FILES_AT_ONCE).try_collect::<()>().await
        })
    }

    fn held(&self) -> usize {
        self.files.iter().map(|file| file.file.held()).sum()
    }

    fn read<'s>(self: Arc<Self>, NeededFiles { pieces, best, is_remote, .. }: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let ReadWith { wanted, chosen, finds_places, is_sample, threads, most, first, .. } = with;
        let numbers = if finds_places { self.pieces.len() } else { pieces.len() };
        let mut planned: Vec<Planned> = pieces.iter().enumerate().map(|(i, piece)| Planned { piece: *piece, number: first + if finds_places { *piece } else { i }, rows: None, least: vec![] }).collect();
        if let Some(BestPieces { order, least, .. }) = best {
            planned.iter_mut().zip(least).for_each(|(planned, least)| planned.least = least);
            planned = order.into_iter().map(|place| planned[place].clone()).collect();
        }
        if let Some(chosen) = chosen {
            planned.retain(|planned| chosen.has_any(planned.piece..planned.piece + 1));
            planned.iter_mut().for_each(|planned| planned.rows = Some(chosen.stretches(planned.piece..planned.piece + 1, self.pieces[planned.piece].rows)));
        }
        let columns: Vec<usize> = wanted.columns.iter().map(|column| column.number).collect();
        if is_sample {
            self.only_some(&columns, &mut planned);
        }
        // With chosen rows, everything is known, and a sample shouldn't only have the parts where something matches.
        let conditions: Vec<Hints> = if chosen.is_some() || is_sample { vec![] } else { self.files.iter().map(|file| file.conditions(&wanted.hints)).collect() };
        let conditions = Arc::new(conditions);
        let patterns = wanted.columns.iter().filter(|column| !column.needs.patterns.is_empty()).map(|column| (column.number, column.needs.patterns.iter().cloned().map(Pattern::new).collect())).collect();
        let (count, table, of_files) = (planned.len(), self.clone(), conditions.clone());
        let part = move |planned: Planned| table.part(planned, &columns, &of_files);
        let parts = stream::iter(planned.into_iter().map(part)).boxed();
        let start = if wanted.hints.can_end_early { most.min(threads << 20) } else { most };
        let shared = self.files.iter().map(|_| SharedPieces::default()).collect();
        let each = wanted.columns.iter().map(|column| if column.ty.stored() == ColumnType::Text { TEXTS } else { NUMBERS }).sum();
        // Every read takes a while there, so the network should be busy right away.
        let start = if is_remote { start.max(most / 4) } else { start };
        Reading { parts, reader: Box::new(VortexReader { table: self, with, conditions, patterns, shared }), count: Some(count), may_share: false, numbers: Some(numbers), each, ahead: [start, most], in_order: false }
    }

    fn other_types(&self, file: usize, columns: &mut dyn Iterator<Item = usize>) -> Vec<Other> {
        let of_table = &self.schema.facts.columns;
        let columns: BTreeSet<usize> = columns.filter(|column| *column < of_table.len()).collect();
        let other = |column: usize| match self.files[file].columns[column] {
            InFile::Same(_) => None,
            InFile::Converted { from, to, .. } => Some((column, Some(from), to)),
            InFile::Missing => Some((column, None, of_table[column].ty)),
        };
        columns.into_iter().filter_map(other).collect()
    }

    /// They are the numbers of the rows.
    fn places_in_last(&self) -> usize {
        self.files.last().map_or(0, |file| file.file.rows())
    }
}

/// For how many files zones are read at the same time.
const FILES_AT_ONCE: usize = 64;

/// About how much memory a thread needs for a column.
const NUMBERS: usize = 100 << 10;
const TEXTS: usize = 1 << 20;

/// A piece that a scan needs.
#[derive(Clone)]
struct Planned {
    piece: usize,
    /// The number of its morsel.
    number: usize,
    /// Only these rows of it, counted from its first one.
    rows: Option<Vec<Range<usize>>>,
    /// See [`BestPieces`].
    least: Vec<Start>,
}

impl VortexTable {
    /// Which rows of its file a piece has.
    fn rows_of(&self, piece: usize) -> Range<usize> {
        let Piece { rows, file } = self.pieces[piece];
        let start = (piece - self.first_pieces[file]) * self.files[file].of_piece;
        start..start + rows
    }

    /// Only keeps some of the rows, from many places.
    fn only_some(&self, columns: &[usize], planned: &mut Vec<Planned>) {
        let all = |file: &OneFile| {
            let columns: Vec<usize> = columns.iter().filter_map(|column| file.number(*column)).collect();
            file.file.needed(&columns, std::slice::from_ref(&(0..file.file.rows()))).map_or(0, |needed| needed.ranges.iter().map(|range| range.end - range.start).sum())
        };
        let bytes: u64 = self.files.iter().map(all).sum();
        let mut wanted = sample::parts(planned.len(), bytes as usize).peekable();
        let mut place = 0;
        planned.retain(|_| {
            place += 1;
            wanted.next_if_eq(&(place - 1)).is_some()
        });
        let parts = planned.len();
        planned.iter_mut().for_each(|planned| planned.rows = Some(sample::places(self.pieces[planned.piece].rows, parts)));
    }

    /// What a thread needs for a piece, and the bytes that have to be fetched for that.
    fn part(&self, Planned { piece, number, rows, least }: Planned, columns: &[usize], conditions: &[Hints]) -> Result<(Part, Fetch)> {
        let (of_piece, number_of_file) = (self.rows_of(piece), self.pieces[piece].file);
        let file = &self.files[number_of_file];
        let rows = match (rows, conditions.get(number_of_file)) {
            (Some(rows), _) => rows.into_iter().map(|rows| of_piece.start + rows.start..of_piece.start + rows.end).collect(),
            (None, Some(conditions)) => file.file.needed_rows(of_piece.clone(), &conditions.into()),
            (None, None) => vec![of_piece.clone()],
        };
        let columns: Vec<usize> = columns.iter().filter_map(|column| file.number(*column)).collect();
        let needed = file.file.needed(&columns, &rows)?;
        let fetch = Fetch::new(file.storage.clone(), needed.ranges.clone(), PADDING);
        let part = Part { of_table: piece..piece + 1, least, ..Part::new(number, number_of_file, OwnPart { first: of_piece.start, rows, needed }) };
        Ok((part, fetch))
    }
}

/// Some rows of a file on their way to a thread.
struct OwnPart {
    /// The first row of its piece.
    first: usize,
    /// Those that are needed.
    rows: Vec<Range<usize>>,
    needed: Needed,
}

struct VortexReader<'s> {
    table: Arc<VortexTable>,
    with: ReadWith<'s>,
    /// Those of each file, unless they don't matter.
    conditions: Arc<Vec<Hints>>,
    /// What the texts of some columns are compared with, by the column's number in the table.
    patterns: Vec<(usize, Vec<Pattern>)>,
    /// What several parts of each file need.
    shared: Vec<SharedPieces>,
}

impl Drop for VortexReader<'_> {
    fn drop(&mut self) {
        self.with.memory.give_back(self.shared.iter().map(|shared| shared.held()).sum());
    }
}

impl Reader for VortexReader<'_> {
    fn run(&self, mut part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()> {
        if !part.is_needed(&**self.with.progress) {
            return Ok(());
        }
        let OwnPart { first, rows, needed } = part.take_own();
        let of = &self.table.files[part.file];
        let data = part.data.take().expect("the engine has fetched it");
        let fetched = Fetched::new(needed, &data.ranges);
        let conditions = self.conditions.get(part.file).map_or(Conditions::default(), |conditions| conditions.into());
        let patterns = self.patterns.iter().filter_map(|(column, patterns)| Some((of.number(*column)?, &patterns[..]))).collect();
        let parts = thread.columns.iter().filter_map(|column| Some((of.number(column.number)?, column.needs.lists, &column.needs.questions[..]))).collect();
        let scan = of.file.scan(&fetched, self.with.memory).only(conditions).with_patterns(patterns).with_parts(parts).sharing(&self.shared[part.file], self.table.rows_of(part.of_table.start));
        let columns: Vec<(usize, Type)> = thread.columns.iter().map(|column| (of.number(column.number).expect("the engine only asks for those that are there"), column.ty)).collect();
        let spaces: &mut Spaces = thread.own.get();
        let mut batches = scan.batches_in(&columns, rows).with(std::mem::take(spaces));
        // Others may wait for its number, also if nothing comes.
        to.start_morsel(part.number);
        let mut next = 0;
        while part.is_needed(&**self.with.progress)
            && let Some(batch) = batches.next()
        {
            let of_piece = batch.rows().start - first..batch.rows().end - first;
            to.skip_rows(of_piece.start - std::mem::replace(&mut next, of_piece.end));
            // SAFETY: a batch has everything that its types say, also for broken files. All tests with these look at it.
            #[allow(unsafe_code)]
            unsafe {
                to.batch(&mut OneBatch(batch), of_piece)?
            };
        }
        to.end_morsel();
        to.end_dictionaries()?;
        *spaces = batches.into_spaces();
        Ok(())
    }
}

struct OneBatch<'b, 'a>(Batch<'b, 'a>);

impl ReadBatch for OneBatch<'_, '_> {
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Values>> {
        self.0.read(column, rows)
    }

    fn dictionary(&mut self, column: usize) -> Result<Option<NumberDictionary>> {
        self.0.dictionary(column)
    }

    fn read_as(&mut self, column: usize, rows: Option<&[u32]>, numbers: Option<&[u32]>) -> Result<ColumnBatch> {
        self.0.read_as(column, rows, numbers)
    }

    fn matching(&mut self, column: usize, pattern: usize, rows: Option<&[u32]>) -> Result<Option<ColumnBatch>> {
        self.0.matching(column, pattern, rows)
    }

    fn answers(&self, column: usize) -> bool {
        // If something is broken there, that's an error once the lists are read.
        self.0.has_vectors(column).unwrap_or(false)
    }

    fn answer(&mut self, column: usize, output: usize, rows: Option<&[u32]>, _are_last: bool) -> Result<ColumnBatch> {
        self.0.answer(column, output, rows)
    }

    /// The numbers of the rows.
    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        let all = self.0.rows();
        match rows {
            None => places.extend(all.map(|row| row as i64)),
            Some(rows) => places.extend(rows.iter().map(|row| (all.start + *row as usize) as i64)),
        }
    }
}
