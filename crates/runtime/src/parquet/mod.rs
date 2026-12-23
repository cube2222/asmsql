//! Tables in Parquet files.

mod column;
mod metadata;
mod runs;
pub mod thrift;

use crate::{
    Column, Error, Result, Schema,
    program::{BATCH, Program, Worker},
    snappy,
};
use column::{Buffers, ColumnReader, PADDING};
use metadata::{Metadata, Page, TAIL, footer_len};
use std::{
    fs::File,
    ops::Range,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
};

/// One or more files with the same columns.
pub struct ParquetTable {
    files: Vec<ParquetFile>,
}

struct ParquetFile {
    path: PathBuf,
    file: File,
    metadata: Metadata,
}

/// Row groups that are processed together, so that pages of the same column can be decompressed
/// together.
struct Morsel {
    file: usize,
    row_groups: Range<usize>,
}

/// The bytes of a morsel: for each column, those of each row group.
struct MorselData {
    columns: Vec<Vec<Vec<u8>>>,
}

impl ParquetFile {
    fn open(path: &Path) -> Result<Self> {
        let error = |source| Error::Io { path: path.to_owned(), source };
        let file = File::open(path).map_err(error)?;
        let len = file.metadata().map_err(error)?.len();
        let last = |n: usize| {
            let mut bytes = vec![0; n.min(len as usize)];
            let start = len - bytes.len() as u64;
            file.read_exact_at(&mut bytes, start).map(|()| bytes).map_err(error)
        };
        let footer = last(footer_len(&last(TAIL)?)? + TAIL)?;
        let footer = &footer[..footer.len() - TAIL];
        Ok(ParquetFile { path: path.to_owned(), file, metadata: Metadata::parse(footer) })
    }

    /// Reads bytes with some padding after them.
    fn read(&self, range: Range<u64>) -> Result<Vec<u8>> {
        let len = (range.end - range.start) as usize;
        let mut bytes = vec![0; len + PADDING];
        let read = self.file.read_exact_at(&mut bytes[..len], range.start);
        read.map_err(|source| Error::Io { path: self.path.clone(), source })?;
        Ok(bytes)
    }
}

impl ParquetTable {
    pub fn open(paths: &[impl AsRef<Path>]) -> Result<Self> {
        let files = paths.iter().map(|path| ParquetFile::open(path.as_ref())).collect::<Result<Vec<_>>>()?;
        assert!(!files.is_empty(), "a table needs at least one file");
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

    fn morsels(&self) -> Vec<Morsel> {
        let mut morsels = vec![];
        for (file, ParquetFile { metadata, .. }) in self.files.iter().enumerate() {
            let count = metadata.row_groups.len();
            let row_groups = (0..count).step_by(snappy::TOGETHER).map(|start| start..count.min(start + snappy::TOGETHER));
            morsels.extend(row_groups.map(|row_groups| Morsel { file, row_groups }));
        }
        morsels
    }

    /// The columns of a file that the pipeline reads.
    fn columns<'a>(&self, program: &'a Program, file: &'a ParquetFile) -> impl Iterator<Item = &'a metadata::FileColumn> {
        let supported: Vec<_> = file.metadata.columns.iter().filter(|c| c.ty.is_some()).collect();
        program.pipeline.columns.iter().map(move |c| supported[c.number])
    }

    fn read(&self, program: &Program, morsel: &Morsel) -> Result<MorselData> {
        let file = &self.files[morsel.file];
        let row_groups = &file.metadata.row_groups[morsel.row_groups.clone()];
        let columns = self.columns(program, file);
        let columns = columns.map(|c| row_groups.iter().map(|g| file.read(g.range(c.leaf))).collect());
        Ok(MorselData { columns: columns.collect::<Result<_>>()? })
    }

    fn run(&self, program: &Program, morsel: &Morsel, data: &MorselData, buffers: &mut [Buffers], worker: &mut Worker) -> Result<()> {
        let file = &self.files[morsel.file];
        let row_groups = &file.metadata.row_groups[morsel.row_groups.clone()];
        let mut readers = vec![];
        for ((column, bytes), buffers) in self.columns(program, file).zip(&data.columns).zip(buffers) {
            let pages = row_groups.iter().zip(bytes).map(|(g, bytes)| g.pages(column.leaf, &bytes[..bytes.len() - PADDING]));
            let pages: Vec<Vec<Page>> = pages.collect::<Result<_>>()?;
            readers.push(ColumnReader::new(column.ty.unwrap(), column.optional, pages, buffers));
        }
        let rows: usize = row_groups.iter().map(|g| g.rows).sum();
        let mut batch = Vec::with_capacity(readers.len());
        for start in (0..rows).step_by(BATCH) {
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

    pub(crate) fn scan(&self, program: &Program, worker: &mut Worker) -> Result<()> {
        let mut buffers: Vec<Buffers> = program.pipeline.columns.iter().map(|_| Buffers::default()).collect();
        for morsel in self.morsels() {
            let data = self.read(program, &morsel)?;
            self.run(program, &morsel, &data, &mut buffers, worker)?;
        }
        Ok(())
    }
}
