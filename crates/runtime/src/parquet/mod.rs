//! Tables in Parquet files.

mod column;
mod metadata;
mod runs;
pub mod thrift;

use crate::{
    Column, ColumnType, Error, Result, Schema,
    program::{BATCH, Program, Worker},
    schedule::{Cancel, Fetch, Fetched},
    storage::{LocalFile, Storage},
};
use column::{ColumnReader, PADDING};
use metadata::{Metadata, TAIL, footer_len};
use std::{io, path::Path, sync::Arc};

pub use column::Buffers;

/// One or more files. They can have their columns in a different order.
pub struct ParquetTable {
    files: Vec<ParquetFile>,
    columns: Vec<TableColumn>,
    /// Columns whose type we can't read, or that aren't the same in all files.
    unsupported: Vec<String>,
}

struct TableColumn {
    name: String,
    ty: ColumnType,
    /// What's different in each file.
    files: Vec<InFile>,
}

struct InFile {
    /// Its number among all columns of the file with values.
    leaf: usize,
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
                Some(InFile { leaf: same.leaf, optional: same.optional })
            };
            match (column.ty, files.iter().map(in_file).collect()) {
                (Some(ty), Some(files)) => columns.push(TableColumn { name: column.name.clone(), ty, files }),
                _ => unsupported.push(column.name.clone()),
            }
        }
        Ok(ParquetTable { files, columns, unsupported })
    }

    /// The columns that a program reads.
    fn columns(&self, program: &Program) -> Vec<&TableColumn> {
        program.pipeline.columns.iter().map(|c| &self.columns[c.number]).collect()
    }

    pub fn schema(&self) -> Schema {
        let column = |c: &TableColumn| Column { name: c.name.clone(), ty: c.ty, nullable: c.files.iter().any(|f| f.optional) };
        Schema { columns: self.columns.iter().map(column).collect(), unsupported: self.unsupported.clone() }
    }

    /// Splits the table into morsels, with the range of each column that they need. Leaves out row
    /// groups where no row can pass the filter, according to the footer.
    pub(crate) fn morsels(&self, program: &Program) -> Vec<(Morsel, Fetch)> {
        let columns = self.columns(program);
        let conditions = &program.pipeline.conditions;
        let mut morsels = vec![];
        for (i, file) in self.files.iter().enumerate() {
            for (row_group, group) in file.metadata.row_groups.iter().enumerate() {
                if conditions.iter().all(|c| group.can_match(c, self.columns[c.column].files[i].leaf)) {
                    let ranges = columns.iter().map(|c| group.range(c.files[i].leaf)).collect();
                    let fetch = Fetch { file: file.storage.clone(), ranges, padding: PADDING };
                    morsels.push((Morsel { file: i, row_group }, fetch));
                }
            }
        }
        morsels
    }

    pub(crate) fn run(&self, morsel: Morsel, data: &Fetched, worker: &mut Worker, buffers: &mut Vec<Buffers>, cancel: &Cancel) -> Result<()> {
        let file = &self.files[morsel.file];
        let row_group = &file.metadata.row_groups[morsel.row_group];
        let columns = self.columns(worker.program);
        buffers.resize_with(columns.len(), Buffers::default);
        let mut readers = vec![];
        for ((column, bytes), buffers) in columns.iter().zip(&data.ranges).zip(buffers) {
            let in_file = &column.files[morsel.file];
            let pages = row_group.pages(in_file.leaf, bytes)?;
            readers.push(ColumnReader::new(column.ty, in_file.optional, pages, buffers));
        }
        let mut batch = Vec::with_capacity(readers.len());
        for start in (0..row_group.rows).step_by(BATCH) {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let rows = BATCH.min(row_group.rows - start);
            batch.clear();
            for reader in &mut readers {
                batch.push(reader.read(rows)?);
            }
            unsafe { worker.run(&mut batch, rows) };
        }
        worker.end_morsel();
        Ok(())
    }
}

/// Local files as storage.
pub(crate) fn local_files(paths: &[impl AsRef<Path>]) -> Result<Vec<Arc<dyn Storage>>> {
    let open = |path: &Path| -> io::Result<Arc<dyn Storage>> { Ok(Arc::new(LocalFile::open(path)?)) };
    let error = |path: &Path, source| Error::Io { name: path.display().to_string(), source };
    paths.iter().map(|path| open(path.as_ref()).map_err(|source| error(path.as_ref(), source))).collect()
}
