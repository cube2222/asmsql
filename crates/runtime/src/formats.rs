//! What the engine needs to know about file formats, and which ones there are.

use crate::{
    Engine, Result, Table, decompress,
    file_columns::Folders,
    lines::{LineFormat, LineOpener},
    parquet::{ColumnsOf, ParquetOpener},
    storage::BoxFuture,
};
use compiler::{FileKind, FileOptions, FileSource};
use extension::{OpenFile, Opener};
use std::sync::Arc;

/// A file format with its options, for the files of a table.
pub trait TableOpener: Opener {
    /// Whether an open file says what its columns are, because opening it has read that. If not, opening it takes no time, but making a table needs a sample of some files.
    fn knows_columns(&self) -> bool;

    fn table(self: Arc<Self>, files: TableFiles) -> BoxFuture<Result<Table>>;
}

/// Files that become a table, with their rows in this order. There's at least one.
pub struct TableFiles {
    pub files: Vec<OpenFile>,
    /// How much memory these take, because they were read as a whole.
    pub in_memory: usize,
    /// The columns that come from their names. Without them, that's up to the names.
    pub folders: Option<Folders>,
    /// A table of some of these files that says what the columns are.
    pub like: Option<Arc<Table>>,
}

impl Engine {
    pub(crate) fn format_of(&self, source: &FileSource) -> Arc<dyn TableOpener> {
        match source.kind {
            FileKind::Parquet => Arc::new(self.parquet(source.options.by_name == Some(true))),
            FileKind::Json => Arc::new(self.lines(LineFormat::Json, &source.options)),
            FileKind::Csv => {
                let is_tsv = decompress::without_ending(&source.paths[0]).to_lowercase().ends_with(".tsv");
                Arc::new(self.lines(LineFormat::Csv { delimiter: is_tsv.then_some(b'\t') }, &source.options))
            }
        }
    }

    pub(crate) fn parquet(&self, by_name: bool) -> ParquetOpener {
        ParquetOpener::new(if by_name { ColumnsOf::All } else { ColumnsOf::First }, self.options.time_zone, self.options.parts.rows)
    }

    pub(crate) fn lines(&self, format: LineFormat, given: &FileOptions) -> LineOpener {
        LineOpener { format, given: given.clone(), options: self.options.lines.clone(), zone: self.options.time_zone }
    }
}
