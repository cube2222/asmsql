//! Vortex files as a [format](FileFormat) of the engine.
//!
//! One or more files are a table. Each file has its own numbers for its columns, and the table knows which ones these are. A thread takes some rows of a file at a time, and for these, the engine has
//! fetched the segments that they need.

use crate::{
    batch::Batch,
    file::{Fetched, Needed, PADDING, VortexFile},
    scan::PART,
};
use extension::{
    BoxFuture, Facts, Fetch, FileColumn, FileFormat, GivenOption, InFile, Names, NeededFiles, NewTable, OpenFile, Opener, Other, Part, PassOn, Piece, ReadBatch, ReadWith, Reader, Reading, Result, Schema, SeveralFiles, Statistics, Storage,
    StoredColumn, Table, TableColumns, Thread, Type, Values, WrongOption, Zone,
};
use futures_util::{StreamExt, stream};
use std::{any::Any, collections::BTreeSet, future::ready, ops::Range, sync::Arc};

/// The format has nothing to remember.
pub struct VortexFormat;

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
        Arc::new(VortexOpener { zone: table.zone, by_name: table.by_name })
    }
}

struct VortexOpener {
    /// Moments are shown in this one.
    zone: Zone,
    /// Whether files can have other columns than the first one.
    by_name: bool,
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
        let files = files.into_iter().map(OneFile::from).collect();
        Box::pin(ready(Ok(Arc::new(VortexTable::new(files, self.by_name)) as _)))
    }

    fn more(&self, files: Vec<OpenFile>, first: &dyn Table, reads: &BTreeSet<usize>) -> Result<Option<Arc<dyn Table>>> {
        let first: &VortexTable = (first as &dyn Any).downcast_ref().expect("this has made it");
        let files = files.into_iter().map(OneFile::from).collect();
        Ok(first.with_files(files, reads)?.map(|table| Arc::new(table) as _))
    }
}

/// One or more files.
struct VortexTable {
    files: Vec<OneFile>,
    schema: Schema,
    /// See [`SeveralFiles`].
    by_name: bool,
}

struct OneFile {
    file: Arc<VortexFile>,
    storage: Arc<dyn Storage>,
    /// What each column of the table is in it.
    columns: Arc<[InFile]>,
}

impl From<OpenFile> for OneFile {
    fn from(OpenFile { file, content, .. }: OpenFile) -> Self {
        OneFile { file: content.downcast().expect("`VortexOpener` has opened it"), storage: file, columns: Arc::new([]) }
    }
}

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

impl VortexTable {
    /// There's at least one file.
    fn new(files: Vec<OneFile>, by_name: bool) -> Self {
        let (all, of_file) = different(&files);
        let TableColumns { names, types, unsupported, stored } = SeveralFiles { files: all, by_name }.table();
        let files = with_columns(files, &stored, &of_file);
        let pieces: Vec<Piece> = files.iter().enumerate().map(|(file, of)| Piece { rows: of.file.rows(), file }).collect();
        let of_stored: Vec<Type> = stored.iter().map(|column| column.ty).collect();
        let facts = Facts::of_pieces(&pieces, &of_stored, |file, column| files[file].known(column));
        VortexTable { schema: Schema { unsupported, ..Schema::with_types(names, &types, facts) }, files, by_name }
    }

    /// A table with the same columns, of which a scan only reads some. `None` if other files can change what the columns are.
    fn with_files(&self, files: Vec<OneFile>, reads: &BTreeSet<usize>) -> Result<Option<Self>> {
        let ((first, _), (more, of_file)) = (different(&self.files), different(&files));
        let stored = SeveralFiles { files: first, by_name: self.by_name }.in_more(SeveralFiles { files: more, by_name: self.by_name }, reads)?;
        Ok(stored.map(|stored| VortexTable { files: with_columns(files, &stored, &of_file), schema: self.schema.clone(), by_name: self.by_name }))
    }
}

impl OneFile {
    /// The number that a column of the table has in it.
    fn number(&self, column: usize) -> Option<usize> {
        match self.columns[column] {
            InFile::Same(number) | InFile::Converted { number, .. } => Some(number),
            InFile::Missing => None,
        }
    }

    /// What it says about a column of the table.
    fn known(&self, column: usize) -> Statistics<'_> {
        match self.columns[column] {
            InFile::Same(number) => self.file.known(number),
            InFile::Converted { number, from, to } => self.file.known(number).converted(from, to),
            InFile::Missing => Statistics::only_nulls(self.file.rows()),
        }
    }
}

impl Table for VortexTable {
    fn schema(&self) -> Schema {
        self.schema.clone()
    }

    fn read<'s>(self: Arc<Self>, NeededFiles { files, .. }: NeededFiles, with: ReadWith<'s>) -> Reading<'s> {
        let rows: Vec<(usize, usize)> = files.iter().enumerate().filter(|(_, is_needed)| **is_needed).map(|(number, _)| (number, self.files[number].file.rows())).collect();
        let (count, table) = (rows.iter().map(|(_, rows)| rows.div_ceil(PART)).sum(), self.clone());
        // A small file can say that it has any number of rows, so nothing may be stored for each part.
        let all = rows.into_iter().flat_map(|(number, rows)| (0..rows).step_by(PART).map(move |start| (number, start)));
        let columns: Vec<usize> = with.wanted.columns.iter().map(|column| column.number).collect();
        let part = move |(i, (number, start)): (usize, (usize, usize))| {
            let of = &table.files[number];
            let OneFile { file, storage, .. } = of;
            let rows = start..file.rows().min(start + PART);
            let columns: Vec<usize> = columns.iter().filter_map(|column| of.number(*column)).collect();
            let needed = file.needed(&columns, rows.clone());
            let ranges = needed.as_ref().map_or(vec![], |needed| needed.ranges.clone());
            let number_of_part = with.first + i;
            let fetch = Fetch { number: number_of_part, file: storage.clone(), ranges, padding: PADDING, least: vec![] };
            (Part::new(number, OwnPart { number: number_of_part, rows, needed }), fetch)
        };
        let parts = stream::iter(all.enumerate().map(part)).boxed();
        Reading::new(count, parts, VortexReader { table: self, with }, &with)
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

    fn has_large_decimals(&self) -> bool {
        true
    }

    /// They are the numbers of the rows.
    fn places_in_last(&self) -> usize {
        self.files.last().map_or(0, |file| file.file.rows())
    }

    fn is_for_one_thread(&self, needed: &[bool]) -> bool {
        self.files.iter().zip(needed).filter(|(_, is_needed)| **is_needed).map(|(file, _)| file.file.rows()).sum::<usize>() <= PART
    }
}

/// Some rows of a file on their way to a thread.
struct OwnPart {
    number: usize,
    rows: Range<usize>,
    /// If that's an error, it's only one once somebody gets there.
    needed: Result<Needed>,
}

struct VortexReader<'s> {
    table: Arc<VortexTable>,
    with: ReadWith<'s>,
}

impl Reader for VortexReader<'_> {
    fn run(&self, part: Part, thread: Thread, to: &mut dyn PassOn) -> Result<()> {
        let OwnPart { number, rows, needed } = *part.own.downcast().expect("`read` has put it there");
        let of = &self.table.files[part.file];
        let is_done = || self.with.progress.is_stopped() || !self.with.progress.needs(number);
        if is_done() {
            return Ok(());
        }
        let data = part.data.expect("the engine has fetched it");
        let fetched = Fetched::new(needed?, &data.ranges);
        let scan = of.file.scan(&fetched, self.with.memory);
        let columns: Vec<(usize, Type)> = thread.columns.iter().map(|column| (of.number(column.number).expect("the engine only asks for those that are there"), column.ty)).collect();
        let mut batches = scan.batches(&columns, rows.clone());
        to.start_morsel(number);
        while let Some(batch) = batches.next()
            && !is_done()
        {
            let of_part = batch.rows().start - rows.start..batch.rows().end - rows.start;
            // SAFETY: a batch has everything that its types say, also for broken files. All tests with these look at it.
            #[allow(unsafe_code)]
            unsafe {
                to.batch(&mut OneBatch(batch), of_part)?
            };
        }
        to.end_morsel();
        Ok(())
    }
}

struct OneBatch<'b, 'a>(Batch<'b, 'a>);

impl ReadBatch for OneBatch<'_, '_> {
    fn read(&mut self, column: usize, rows: Option<&[u32]>) -> Result<Option<Values>> {
        self.0.read(column, rows).map(Some)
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
