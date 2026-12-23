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
    storage::{LocalFile, Storage},
};
use column::ColumnReader;
use compiler::{Condition, PipelineColumn, UnsupportedColumn};
use content::PADDING;
use metadata::{Metadata, Physical, TAIL, footer_len};
use std::{io, path::Path, sync::Arc};

pub use column::Buffers;

/// One or more files. They can have their columns in a different order.
pub struct ParquetTable {
    files: Vec<ParquetFile>,
    columns: Vec<TableColumn>,
    unsupported: Vec<UnsupportedColumn>,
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
}

impl ParquetFile {
    async fn open(storage: Arc<dyn Storage>) -> Result<Self> {
        let error = |source| Error::Io { name: storage.name(), source };
        let size = storage.size().await.map_err(error)?;
        let last = async |n: usize| {
            let start = size.saturating_sub(n as u64);
            storage.read(start..size, vec![0; (size - start) as usize]).await.map_err(error)
        };
        let footer_len = footer_len(&last(TAIL).await?)?;
        let footer = last(footer_len + TAIL).await?;
        Ok(ParquetFile { metadata: Metadata::parse(&footer[..footer_len]), storage })
    }
}

impl ParquetTable {
    pub(crate) async fn open(files: Vec<Arc<dyn Storage>>) -> Result<Self> {
        assert!(!files.is_empty(), "a table needs at least one file");
        let opening: Vec<_> = files.into_iter().map(|f| tokio::spawn(ParquetFile::open(f))).collect();
        let mut files = vec![];
        for file in opening {
            files.push(file.await.expect("opening doesn't panic")?);
        }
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
        Ok(ParquetTable { files, columns, unsupported })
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
                    let fetch = Fetch { file: file.storage.clone(), ranges, padding: PADDING };
                    morsels.push((Morsel { file: i, row_group }, fetch));
                }
            }
        }
        morsels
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
            if stop.is_stopped() {
                return Ok(());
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
