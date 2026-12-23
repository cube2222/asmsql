//! Tables in Parquet files.

mod column;
mod content;
mod metadata;
mod runs;
pub mod thrift;

use crate::{
    Column, Error, Result, Schema, Type,
    schedule::{Fetch, Fetched, Stop},
    sink::{BATCH, Sink},
    storage::{End, InMemory, LocalFile, Storage, USUAL_FOOTER},
};
use column::ColumnReader;
use compiler::{Condition, FirstKey, PipelineColumn, UnsupportedColumn};
use content::PADDING;
use metadata::{Metadata, Physical, TAIL, footer_len};
use std::{
    io,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::{sync::mpsc::UnboundedReceiver, task::JoinSet};

pub use column::Buffers;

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
    /// Writers may declare a column as required in just those files where it has no nulls.
    optional: bool,
}

struct ParquetFile {
    storage: Arc<dyn Storage>,
    metadata: Metadata,
}

/// A row group.
pub struct Morsel {
    file: usize,
    row_group: usize,
    /// See [`Fetch::least`].
    least: u64,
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
    /// bytes in memory.
    pub(crate) async fn open(mut found: UnboundedReceiver<Arc<dyn Storage>>, memory: usize) -> Result<Self> {
        let left = Arc::new(AtomicUsize::new(memory));
        // Dropping this stops opening the others, if one fails.
        let mut opening = JoinSet::new();
        let mut files: Vec<ParquetFile> = vec![];
        while let Some(file) = found.recv().await {
            opening.spawn(ParquetFile::open(file, left.clone()));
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
        files.sort_by_cached_key(|file| file.storage.name());
        let (mut columns, mut unsupported) = (vec![], vec![]);
        for column in &files[0].metadata.columns {
            let in_file = |file: &ParquetFile| {
                let same = file.metadata.columns.iter().find(|c| c.name == column.name && c.ty == column.ty)?;
                Some(InFile { leaf: same.leaf, physical: same.physical, optional: same.optional })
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
            let ranges = groups().filter_map(|(i, group)| group.values(c.files[i].leaf, c.ty.stored()));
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
    pub(crate) fn morsels(&self, columns: &[PipelineColumn], conditions: &[Condition], enough: Option<usize>) -> Vec<(Morsel, Fetch)> {
        let (mut morsels, mut rows) = (vec![], 0);
        for (i, file) in self.files.iter().enumerate() {
            for (row_group, group) in file.metadata.row_groups.iter().enumerate() {
                if enough.is_some_and(|enough| rows >= enough) {
                    return morsels;
                }
                rows += group.rows;
                if conditions.iter().all(|c| group.can_match(c, self.columns[c.column].files[i].leaf)) {
                    let ranges = columns.iter().map(|c| group.range(self.columns[c.number].files[i].leaf)).collect();
                    let fetch = Fetch { file: file.storage.clone(), ranges, padding: PADDING, least: 0 };
                    morsels.push((Morsel { file: i, row_group, least: 0 }, fetch));
                }
            }
        }
        morsels
    }

    /// Puts the morsels first that can have the best rows, according to the footer. Returns the largest first word
    /// that the best rows can have, if there are as many as needed and all of them pass the filter.
    pub(crate) fn best_first(&self, morsels: &mut [(Morsel, Fetch)], key: &FirstKey, needed: usize) -> u64 {
        let column = &self.columns[key.column];
        let mut largest = vec![];
        for (morsel, fetch) in &mut *morsels {
            let in_file = &column.files[morsel.file];
            let group = &self.files[morsel.file].metadata.row_groups[morsel.row_group];
            let values = group.values(in_file.leaf, column.ty.stored()).map(|(min, max)| [Some(min), Some(max)]);
            let null = (in_file.optional && group.can_have_nulls(in_file.leaf)).then_some(None);
            let words = values.into_iter().flatten().chain(null).map(|value| key.first_words(value));
            let (least, most) = words.fold((u64::MAX, 0), |(least, most), (a, b)| (least.min(a), most.max(b)));
            (morsel.least, fetch.least) = (least, least);
            largest.push((most, group.rows));
        }
        morsels.sort_by_key(|(morsel, _)| morsel.least);
        largest.sort_unstable();
        let mut rows = 0;
        let enough = largest.into_iter().find(|(_, more)| {
            rows += more;
            rows >= needed
        });
        enough.map_or(u64::MAX, |(most, _)| most)
    }

    pub(crate) fn run(
        &self,
        morsel: Morsel,
        data: &Fetched,
        columns: &[PipelineColumn],
        buffers: &mut Vec<Buffers>,
        sink: &mut impl Sink,
        stop: &Stop,
    ) -> Result<()> {
        let is_done = || stop.is_stopped() || !stop.is_needed(morsel.least);
        if is_done() {
            return Ok(());
        }
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        buffers.resize_with(columns.len(), Buffers::default);
        let mut readers = vec![];
        for ((column, bytes), buffers) in columns.iter().zip(&data.ranges).zip(buffers) {
            let column = &self.columns[column.number];
            let in_file = &column.files[morsel.file];
            let pages = row_group.pages(in_file.leaf, in_file.optional, bytes)?;
            readers.push(ColumnReader::new(column.ty.stored(), in_file.physical, in_file.optional, pages, buffers));
        }
        let mut batch = Vec::with_capacity(readers.len());
        for start in (0..row_group.rows).step_by(BATCH) {
            if is_done() {
                break;
            }
            let rows = BATCH.min(row_group.rows - start);
            batch.clear();
            for reader in &mut readers {
                batch.push(reader.read(rows));
            }
            unsafe { sink.batch(&mut batch, rows)? };
        }
        sink.end_morsel();
        Ok(())
    }
}

/// Local files as storage.
pub(crate) fn local_files(paths: &[impl AsRef<Path>]) -> Result<Vec<Arc<dyn Storage>>> {
    let open = |path: &Path| -> io::Result<Arc<dyn Storage>> { Ok(Arc::new(LocalFile::open(path)?)) };
    let error = |path: &Path, source| Error::Io { name: path.display().to_string(), source };
    paths.iter().map(|path| open(path.as_ref()).map_err(|source| error(path.as_ref(), source))).collect()
}
