//! Tables in Parquet files.

mod column;
mod content;
mod metadata;
mod runs;
mod strings;
mod text;
pub mod thrift;

use crate::{
    Column, Error, Result, Schema, Type,
    batch::{Columns, TextKernels},
    bound::{Bound, Start, TextBound},
    schedule::{Fetch, Fetched, Stop},
    sink::{BATCH, Sink},
    storage::{End, InMemory, LocalFile, Storage, USUAL_FOOTER},
};
use column::{Buffers as ColumnBuffers, ColumnReader};
use compiler::{ColumnBatch, FirstKey, PipelineColumn, Pipelines, TimeUnit, UnsupportedColumn};
use content::PADDING;
use metadata::{Metadata, Physical, TAIL, footer_len};
use std::{
    cmp::Reverse,
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use text::{TextBuffers, TextReader};
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinSet};

/// Buffers for reading a column, which are reused for all morsels.
#[derive(Default)]
pub struct Buffers {
    numbers: ColumnBuffers,
    text: TextBuffers,
}

/// One or more files. They can have their columns in a different order.
pub struct ParquetTable {
    files: Vec<ParquetFile>,
    columns: Vec<TableColumn>,
    unsupported: Vec<UnsupportedColumn>,
    /// The size of all files that are kept in memory.
    in_memory: usize,
}

struct TableColumn {
    name: String,
    ty: Type,
    /// What's different in each file.
    files: Vec<InFile>,
}

struct InFile {
    /// Its number among all columns of the file with values.
    leaf: usize,
    physical: Physical,
    unit: Option<TimeUnit>,
    /// Writers may declare a column as required in just those files where it has no nulls.
    optional: bool,
}

struct ParquetFile {
    storage: Arc<dyn Storage>,
    metadata: Metadata,
}

/// A row group.
pub struct Morsel {
    /// See [`Fetch::number`].
    number: usize,
    file: usize,
    row_group: usize,
    /// See [`Fetch::least`].
    least: Start,
}

impl ParquetFile {
    /// Reads the footer. If that takes the whole file, it's kept in memory, as long as there's some left.
    async fn open(mut storage: Arc<dyn Storage>, memory: Arc<AtomicUsize>) -> Result<Self> {
        let error = |source| Error::Io { name: storage.name(), source };
        let first = storage.first_read().max(TAIL);
        let keep = memory.try_update(Relaxed, Relaxed, |left| left.checked_sub(first)).is_ok();
        let first = if keep { first } else { first.min(USUAL_FOOTER) };
        let mut end = storage.read_end(first).await.map_err(error)?;
        let footer_len = footer_len(&end.bytes[end.bytes.len().saturating_sub(TAIL)..])?;
        if end.bytes.len() < footer_len + TAIL {
            end = storage.read_end(footer_len + TAIL).await.map_err(error)?;
        }
        let End { size, bytes } = end;
        let metadata = Metadata::parse(&bytes[bytes.len() - footer_len - TAIL..bytes.len() - TAIL]);
        if keep && bytes.len() as u64 == size {
            storage = Arc::new(InMemory::new(storage.name(), bytes, PADDING));
        } else if keep {
            memory.fetch_add(first, Relaxed);
        }
        Ok(ParquetFile { metadata, storage })
    }
}

impl ParquetTable {
    /// Opens files while others are still being searched for. Small files may take the given number of
    /// bytes in memory. The table has the rows in the order in which the files were found, or in the order of their names.
    pub(crate) async fn open(mut found: UnboundedReceiver<Arc<dyn Storage>>, by_name: bool, memory: usize) -> Result<Self> {
        let left = Arc::new(AtomicUsize::new(memory));
        // Dropping this stops opening the others, if one fails.
        let mut opening = JoinSet::new();
        let mut files: Vec<(usize, ParquetFile)> = vec![];
        let mut count = 0;
        while let Some(file) = found.recv().await {
            let (number, left) = (count, left.clone());
            opening.spawn(async move { ParquetFile::open(file, left).await.map(|file| (number, file)) });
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
        if by_name {
            files.sort_by_cached_key(|(_, file)| file.storage.name());
        } else {
            files.sort_unstable_by_key(|(number, _)| *number);
        }
        let files: Vec<ParquetFile> = files.into_iter().map(|(_, file)| file).collect();
        let (mut columns, mut unsupported) = (vec![], vec![]);
        for column in &files[0].metadata.columns {
            let in_file = |file: &ParquetFile| {
                let same = file.metadata.columns.iter().find(|c| c.name == column.name && c.ty == column.ty)?;
                Some(InFile { leaf: same.leaf, physical: same.physical, unit: same.unit, optional: same.optional })
            };
            let name = column.name.clone();
            match (column.ty, files.iter().map(in_file).collect()) {
                (Ok(ty), Some(files)) => columns.push(TableColumn { name, ty, files }),
                (Ok(_), None) => unsupported.push(UnsupportedColumn { name, reason: "which isn't the same in all files".into() }),
                (Err(reason), _) => unsupported.push(UnsupportedColumn { name, reason: reason.into() }),
            }
        }
        Ok(ParquetTable { files, columns, unsupported, in_memory: memory - left.load(Relaxed) })
    }

    /// How much memory the table takes while nothing is read from it.
    pub(crate) fn in_memory(&self) -> usize {
        self.in_memory
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.files.iter().any(|file| file.storage.is_remote())
    }

    pub fn schema(&self) -> Schema {
        let groups = || self.files.iter().enumerate().flat_map(|(i, file)| file.metadata.row_groups.iter().map(move |group| (i, group)));
        let column = |c: &TableColumn| {
            let ranges = groups().filter_map(|(i, group)| group.values(c.files[i].leaf, c.ty));
            // Without any values, all bounds are right.
            let (min, max) = ranges.reduce(|(min, max), (a, b)| (min.min(a), max.max(b))).unwrap_or((0, 0));
            // Most writers declare all columns as optional, so the footer often knows better.
            let nullable = groups().any(|(i, group)| c.files[i].optional && group.can_have_nulls(c.files[i].leaf));
            Column { name: c.name.clone(), ty: c.ty, nullable, min, max }
        };
        let columns = self.columns.iter().map(column).collect();
        Schema { rows: groups().map(|(_, group)| group.rows).sum(), columns, unsupported: self.unsupported.clone() }
    }

    /// Splits the table into morsels, with the range of each column that they need. Leaves out row
    /// groups where no row can pass the filter, according to the footer, and the last ones if the others
    /// have enough rows.
    pub(crate) fn morsels(&self, Pipelines { columns, conditions, text_conditions, enough, .. }: &Pipelines) -> Vec<(Morsel, Fetch)> {
        let (mut morsels, mut rows, stored) = (vec![], 0, stored_columns(columns));
        for (i, file) in self.files.iter().enumerate() {
            for (row_group, group) in file.metadata.row_groups.iter().enumerate() {
                if enough.is_some_and(|enough| rows >= enough) {
                    return morsels;
                }
                rows += group.rows;
                let leaf = |column: usize| self.columns[column].files[i].leaf;
                let can_match = conditions.iter().all(|c| group.can_match(c, leaf(c.column)));
                if can_match && text_conditions.iter().all(|c| file.metadata.can_match_text(group, c, leaf(c.column))) {
                    let ranges = stored.iter().map(|(number, _)| group.range(self.columns[*number].files[i].leaf)).collect();
                    let number = morsels.len();
                    let fetch = Fetch { number, file: file.storage.clone(), ranges, padding: PADDING, least: Start::default() };
                    morsels.push((Morsel { number, file: i, row_group, least: Start::default() }, fetch));
                }
            }
        }
        morsels
    }

    /// Puts the morsels first that can have the best rows, according to the footer. Returns a bound for the best rows, if
    /// there are as many as needed and all of them pass the filter.
    pub(crate) fn best_first(&self, morsels: &mut [(Morsel, Fetch)], key: &FirstKey, needed: usize) -> Bound {
        let column = &self.columns[key.column];
        let descending = key.text.is_some_and(|text| text.descending);
        let mut largest = vec![];
        for (morsel, fetch) in &mut *morsels {
            let in_file = &column.files[morsel.file];
            let metadata = &self.files[morsel.file].metadata;
            let group = &metadata.row_groups[morsel.row_group];
            let nullable = in_file.optional && group.can_have_nulls(in_file.leaf);
            let ends = if key.text.is_some() {
                let ends = key.first_texts(metadata.texts(group, in_file.leaf), nullable);
                ends.map(|(word, text)| Start { word, text: text.map(|text| text.into()) })
            } else {
                let (least, most) = key.first_words(group.values(in_file.leaf, column.ty), nullable).unwrap_or((u64::MAX, u64::MAX));
                [least, most].map(|word| Start { word, text: None })
            };
            let [least, most] = ends;
            (morsel.least, fetch.least) = (least.clone(), least);
            largest.push((most, group.rows));
        }
        // Without a string, the smallest one could be anything, and so could the largest.
        let text = |start: &Start| start.text.clone().map(|text| if descending { (None, Some(Reverse(text))) } else { (Some(text), None) });
        morsels.sort_by_cached_key(|(morsel, _)| (morsel.least.word, text(&morsel.least)));
        largest.sort_by_cached_key(|(most, _)| (most.word, most.text.is_none(), text(most)));
        let mut rows = 0;
        let enough = largest.into_iter().find(|(_, more)| {
            rows += more;
            rows >= needed
        });
        enough.map_or(Bound::NONE, |(Start { word, text }, _)| Bound { word, text: text.map(|text| TextBound { text, descending, included: true }) })
    }

    pub(crate) fn run(
        &self,
        morsel: Morsel,
        data: &Fetched,
        columns: &TextKernels,
        buffers: &mut Vec<Buffers>,
        sink: &mut impl Sink,
        stop: &Stop,
    ) -> Result<()> {
        let is_done = || stop.is_stopped() || !stop.needs(morsel.number) || !stop.is_needed(&morsel.least);
        if is_done() {
            return Ok(());
        }
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        let wanted = stored_columns(columns.columns);
        buffers.resize_with(wanted.len(), Buffers::default);
        let mut readers = vec![];
        for ((number, outputs), (bytes, buffers)) in wanted.iter().zip(data.ranges.iter().zip(buffers)) {
            let column = &self.columns[*number];
            let in_file = &column.files[morsel.file];
            let pages = row_group.pages(in_file.leaf, in_file.optional, bytes)?;
            let kind = if column.ty == Type::Text {
                ReaderKind::Text(Box::new(TextReader::new(in_file.optional, pages, &mut buffers.text, columns, outputs)))
            } else {
                let InFile { physical, unit, optional, .. } = *in_file;
                ReaderKind::Numbers(Box::new(ColumnReader::new(column.ty.stored(), physical, unit, optional, pages, &mut buffers.numbers)))
            };
            readers.push(Reader { kind, behind: 0 });
        }
        let find = |column: usize| wanted.iter().enumerate().find_map(|(i, (_, outputs))| Some((i, outputs.iter().position(|output| *output == column)?)));
        let places = (0..columns.columns.len()).map(|column| find(column).expect("all columns are read")).collect();
        let mut batch = RowGroupBatch { readers, places, rows: 0 };
        sink.start_morsel(morsel.number);
        for start in (0..row_group.rows).step_by(BATCH) {
            if is_done() {
                break;
            }
            batch.start(BATCH.min(row_group.rows - start));
            unsafe { sink.batch(&mut batch, BATCH.min(row_group.rows - start))? };
        }
        sink.end_morsel();
        Ok(())
    }
}

/// The columns of the table that a query reads, by number, with the columns of the query that need each of them. There can
/// be several if it's text.
fn stored_columns(columns: &[PipelineColumn]) -> Vec<(usize, Vec<usize>)> {
    let mut stored: Vec<(usize, Vec<usize>)> = vec![];
    for (i, column) in columns.iter().enumerate() {
        match stored.iter_mut().find(|(number, _)| *number == column.number) {
            Some((_, outputs)) => outputs.push(i),
            None => stored.push((column.number, vec![i])),
        }
    }
    stored
}

struct Reader<'a> {
    kind: ReaderKind<'a>,
    /// How many rows before the current batch it hasn't looked at. More than all rows of the batch if it has read that.
    behind: usize,
}

enum ReaderKind<'a> {
    Numbers(Box<ColumnReader<'a>>),
    Text(Box<TextReader<'a>>),
}

/// The current batch of a row group.
struct RowGroupBatch<'a> {
    readers: Vec<Reader<'a>>,
    /// Where each column of the query is: its reader, and which of its outputs it is.
    places: Vec<(usize, usize)>,
    rows: usize,
}

/// The reader has read the current batch.
const UP_TO_DATE: usize = usize::MAX;

impl RowGroupBatch<'_> {
    fn start(&mut self, rows: usize) {
        for reader in &mut self.readers {
            reader.behind = if reader.behind == UP_TO_DATE { 0 } else { reader.behind + self.rows };
        }
        self.rows = rows;
    }

    /// `are_last` is whether nothing will need other rows of the batch, if there are some.
    fn read(&mut self, column: usize, rows: Option<&[u32]>, are_last: bool) -> Option<ColumnBatch> {
        let (reader, output) = self.places[column];
        let Reader { kind, behind } = &mut self.readers[reader];
        match kind {
            ReaderKind::Numbers(reader) => {
                assert!(*behind != UP_TO_DATE, "nothing is read twice");
                reader.skip(std::mem::take(behind));
                let batch = match rows {
                    None => Some(reader.read(self.rows)),
                    Some(rows) => reader.read_some(self.rows, rows),
                };
                if batch.is_some() {
                    *behind = UP_TO_DATE;
                }
                batch
            }
            ReaderKind::Text(reader) => {
                let behind = std::mem::replace(behind, UP_TO_DATE);
                if behind != UP_TO_DATE {
                    reader.skip(behind);
                    reader.load(self.rows, rows, are_last);
                }
                Some(reader.output(output, rows))
            }
        }
    }
}

impl Columns for RowGroupBatch<'_> {
    fn all(&mut self, column: usize) -> ColumnBatch {
        self.read(column, None, false).expect("all rows can always be read")
    }

    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Option<ColumnBatch> {
        self.read(column, Some(rows), are_last)
    }
}

/// Local files as storage.
pub(crate) fn local_files(paths: &[impl AsRef<Path>]) -> Result<Vec<Arc<dyn Storage>>> {
    let open = |path: &Path| -> io::Result<Arc<dyn Storage>> { Ok(Arc::new(LocalFile::open(path)?)) };
    let error = |path: &Path, source| Error::Io { name: path.display().to_string(), source };
    paths.iter().map(|path| open(path.as_ref()).map_err(|source| error(path.as_ref(), source))).collect()
}
