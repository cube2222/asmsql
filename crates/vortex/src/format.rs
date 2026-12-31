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
    BoxFuture, Facts, Fetch, FileFormat, GivenOption, Names, NeededFiles, NewTable, OpenFile, Opener, Other, Part, PassOn, Piece, ReadBatch, ReadWith, Reader, Reading, Result, Schema, Statistics, Storage, Table, Thread, Type,
    UnsupportedColumn, Values, WrongOption, Zone,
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

/// One or more files with the same columns, in any order.
struct VortexTable {
    files: Vec<OneFile>,
    schema: Schema,
    /// Whether a file can lack some of the columns. They are null then.
    by_name: bool,
}

struct OneFile {
    file: Arc<VortexFile>,
    storage: Arc<dyn Storage>,
    /// The number that each column of the table has in it.
    columns: Vec<Option<usize>>,
}

impl From<OpenFile> for OneFile {
    fn from(OpenFile { file, content, .. }: OpenFile) -> Self {
        OneFile { file: content.downcast().expect("`VortexOpener` has opened it"), storage: file, columns: vec![] }
    }
}

const DIFFERENT: &str = "which isn't the same in all files";
const ADVICE: &str = "The option `union_by_name` allows files without a column, and a filter about `filename` can leave out files like that";

/// The columns of a file that have a name, each with its type and the number of the first one that's [stored](Type::stored_types) for it.
fn named(schema: &Schema) -> Vec<(&str, Type, usize)> {
    let (mut all, mut first) = (vec![], 0);
    for (number, name) in schema.names.iter().enumerate() {
        let ty = schema.composite.get(&number).copied().unwrap_or_else(|| schema.facts.columns[first].ty);
        all.push((&name[..], ty, first));
        first += ty.stored_types().len();
    }
    all
}

impl VortexTable {
    /// There's at least one file.
    fn new(files: Vec<OneFile>, by_name: bool) -> Self {
        let mut table = VortexTable { schema: Schema::unknown([]), files, by_name };
        let mut columns: Vec<(String, Type)> = vec![];
        let mut unsupported: Vec<UnsupportedColumn> = vec![];
        let mut of_files: Vec<Vec<Option<usize>>> = vec![vec![]; table.files.len()];
        // The first file says what the columns are, or all of them together.
        for file in &table.files[..if by_name { table.files.len() } else { 1 }] {
            let schema = file.file.schema();
            for (name, ty, _) in named(schema) {
                if columns.iter().any(|(known, _)| known.eq_ignore_ascii_case(name)) || unsupported.iter().any(|known| known.name.eq_ignore_ascii_case(name)) {
                    continue;
                }
                match table.numbers_of(name, ty) {
                    Ok(numbers) => {
                        of_files.iter_mut().zip(numbers).for_each(|(columns, number)| columns.extend((0..ty.stored_types().len()).map(|part| number.map(|number| number + part))));
                        columns.push((name.into(), ty));
                    }
                    Err(reason) => unsupported.push(UnsupportedColumn { name: name.into(), reason }),
                }
            }
            for column in &schema.unsupported {
                if !unsupported.iter().any(|known| known.name.eq_ignore_ascii_case(&column.name)) {
                    unsupported.push(column.clone());
                }
            }
        }
        table.files.iter_mut().zip(of_files).for_each(|(file, columns)| file.columns = columns);
        let (names, types): (Vec<String>, Vec<Type>) = columns.into_iter().unzip();
        let stored: Vec<Type> = types.iter().flat_map(|ty| ty.stored_types()).collect();
        let pieces: Vec<Piece> = table.files.iter().enumerate().map(|(file, of)| Piece { rows: of.file.rows(), file }).collect();
        let facts = Facts::of_pieces(&pieces, &stored, |file, column| table.files[file].known(column));
        table.schema = Schema { unsupported, ..Schema::with_types(names, &types, facts) };
        table
    }

    /// The number of a column in each file, or why it can't be used.
    fn numbers_of(&self, name: &str, ty: Type) -> std::result::Result<Vec<Option<usize>>, String> {
        let number = |file: &OneFile| match file.find(name) {
            Some((number, of_file)) if of_file == ty => Ok(Some(number)),
            None if self.by_name && !file.file.schema().unsupported.iter().any(|column| column.name.eq_ignore_ascii_case(name)) => Ok(None),
            found => {
                let what = found.map_or("isn't there".into(), |(_, ty)| format!("is {}", ty.name()));
                Err(format!("{DIFFERENT}: it's {} in {}, and {what} in {}. {ADVICE}", ty.name(), self.files[0].storage.name(), file.storage.name()))
            }
        };
        self.files.iter().map(number).collect()
    }

    /// A table with the same columns, of which a scan only reads some. `None` if other files can change what the columns are.
    fn with_files(&self, files: Vec<OneFile>, reads: &BTreeSet<usize>) -> Result<Option<Self>> {
        let mut table = VortexTable { files, schema: self.schema.clone(), by_name: self.by_name };
        let mut of_files: Vec<Vec<Option<usize>>> = vec![vec![]; table.files.len()];
        for (name, ty, first) in named(&self.schema) {
            let count = ty.stored_types().len();
            let numbers = match table.numbers_of(name, ty) {
                Ok(numbers) => numbers,
                // Nobody looks at it, but the others keep their numbers.
                Err(_) if reads.range(first..first + count).next().is_none() => vec![None; table.files.len()],
                Err(_) if self.by_name => return Ok(None),
                Err(reason) => return Err(extension::Error::Unsupported(format!("column `{name}`, {reason}"))),
            };
            of_files.iter_mut().zip(numbers).for_each(|(columns, number)| columns.extend((0..count).map(|part| number.map(|number| number + part))));
        }
        table.files.iter_mut().zip(of_files).for_each(|(file, columns)| file.columns = columns);
        Ok(Some(table))
    }
}

impl OneFile {
    /// The number of the first column with this name, and its type.
    fn find(&self, name: &str) -> Option<(usize, Type)> {
        named(self.file.schema()).into_iter().find(|(other, ..)| other.eq_ignore_ascii_case(name)).map(|(_, ty, number)| (number, ty))
    }

    /// What it says about a column of the table.
    fn known(&self, column: usize) -> Statistics<'_> {
        self.columns[column].map_or(Statistics::only_nulls(self.file.rows()), |number| self.file.known(number))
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
            let OneFile { file, storage, columns: in_file } = &table.files[number];
            let rows = start..file.rows().min(start + PART);
            let columns: Vec<usize> = columns.iter().filter_map(|column| in_file[*column]).collect();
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
        let mut missing: Vec<usize> = columns.filter(|column| self.files[file].columns.get(*column) == Some(&None)).collect();
        missing.sort_unstable();
        missing.dedup();
        missing.into_iter().map(|column| (column, None, self.schema.facts.columns[column].ty)).collect()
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
        let OneFile { file, columns, .. } = &self.table.files[part.file];
        let is_done = || self.with.progress.is_stopped() || !self.with.progress.needs(number);
        if is_done() {
            return Ok(());
        }
        let data = part.data.expect("the engine has fetched it");
        let fetched = Fetched::new(needed?, &data.ranges);
        let scan = file.scan(&fetched, self.with.memory);
        let columns: Vec<(usize, Type)> = thread.columns.iter().map(|column| (columns[column.number].expect("the engine only asks for those that are there"), column.ty)).collect();
        let mut batches = scan.batches(&columns, rows.clone());
        to.start_morsel(number);
        while let Some(batch) = batches.next()
            && !is_done()
        {
            let of_part = batch.rows().start - rows.start..batch.rows().end - rows.start;
            // SAFETY: a batch has everything that its types say, also for broken files. All tests with these look at it.
            #[allow(unsafe_code)]
            unsafe {
                to.batch(&mut InFile(batch), of_part)?
            };
        }
        to.end_morsel();
        Ok(())
    }
}

struct InFile<'b, 'a>(Batch<'b, 'a>);

impl ReadBatch for InFile<'_, '_> {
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
