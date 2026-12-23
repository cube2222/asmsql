//! Tables in Parquet files.

mod column;
mod metadata;
mod runs;
pub mod thrift;

use crate::{
    Column, Error, Result, Schema,
    program::{BATCH, Program, Worker},
    schedule::{Cancel, Fetch, Fetched},
    snappy,
    storage::{LocalFile, Storage},
};
use column::{ColumnReader, PADDING};
use metadata::{FileColumn, Metadata, Page, TAIL, footer_len};
use std::{io, ops::Range, path::Path, sync::Arc};

pub use column::Buffers;

/// One or more files with the same columns.
pub struct ParquetTable {
    files: Vec<ParquetFile>,
}

struct ParquetFile {
    storage: Arc<dyn Storage>,
    metadata: Metadata,
}

/// Row groups that are processed together, so that pages of the same column can be decompressed
/// together.
pub struct Morsel {
    file: usize,
    row_groups: Range<usize>,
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

    /// The columns that a program reads.
    fn columns(&self, program: &Program) -> impl Iterator<Item = &FileColumn> {
        let supported: Vec<&FileColumn> = self.metadata.columns.iter().filter(|c| c.ty.is_some()).collect();
        program.pipeline.columns.iter().map(move |c| supported[c.number])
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
        Ok(ParquetTable { files })
    }

    pub fn schema(&self) -> Schema {
        let mut schema = Schema { columns: vec![], unsupported: vec![] };
        for column in &self.files[0].metadata.columns {
            match column.ty {
                Some(ty) => schema.columns.push(Column { name: column.name.clone(), ty, nullable: column.optional }),
                None => schema.unsupported.push(column.name.clone()),
            }
        }
        schema
    }

    /// Splits the table into morsels, with the data that each one needs. For every column, that's
    /// one range per row group.
    ///
    /// The last ones are small, so that all threads finish at about the same time.
    pub(crate) fn morsels(&self, program: &Program, threads: usize) -> Vec<(Morsel, Fetch)> {
        let mut left: usize = self.files.iter().map(|f| f.metadata.row_groups.len()).sum();
        let mut morsels = vec![];
        for (i, file) in self.files.iter().enumerate() {
            let columns: Vec<&FileColumn> = file.columns(program).collect();
            let all = &file.metadata.row_groups;
            let mut start = 0;
            while start < all.len() {
                let count = if left > 2 * threads { snappy::TOGETHER } else { 1 };
                let row_groups = start..all.len().min(start + count);
                (start, left) = (row_groups.end, left - row_groups.len());
                let ranges = columns.iter().flat_map(|c| all[row_groups.clone()].iter().map(|g| g.range(c.leaf)));
                let fetch = Fetch { file: file.storage.clone(), ranges: ranges.collect(), padding: PADDING };
                morsels.push((Morsel { file: i, row_groups }, fetch));
            }
        }
        morsels
    }

    pub(crate) fn run(&self, morsel: Morsel, data: &Fetched, worker: &mut Worker, buffers: &mut Vec<Buffers>, cancel: &Cancel) -> Result<()> {
        let file = &self.files[morsel.file];
        let row_groups = &file.metadata.row_groups[morsel.row_groups];
        let columns: Vec<&FileColumn> = file.columns(worker.program).collect();
        buffers.resize_with(columns.len(), Buffers::default);
        let mut readers = vec![];
        for ((column, bytes), buffers) in columns.iter().zip(data.ranges.chunks(row_groups.len())).zip(buffers) {
            let pages = row_groups.iter().zip(bytes).map(|(g, bytes)| g.pages(column.leaf, bytes));
            let pages: Vec<Vec<Page>> = pages.collect::<Result<_>>()?;
            readers.push(ColumnReader::new(column.ty.unwrap(), column.optional, pages, buffers));
        }
        let rows: usize = row_groups.iter().map(|g| g.rows).sum();
        let mut batch = Vec::with_capacity(readers.len());
        for start in (0..rows).step_by(BATCH) {
            if cancel.is_cancelled() {
                return Ok(());
            }
            let rows = BATCH.min(rows - start);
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
