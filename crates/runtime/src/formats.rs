//! What the engine needs to know about file formats, and which ones there are.

use crate::{
    Engine, Options, Result, Table, decompress,
    file_columns::Folders,
    lines::{CsvFormat, JsonFormat},
    parquet::ParquetFormat,
    storage::BoxFuture,
};
use compiler::{FileSource, Zone};
use extension::{FileFormat, GivenOption, OpenFile, Opener};
use std::sync::Arc;

/// All file formats that a query can use. The first one that recognizes a file gets it.
pub fn all(options: &Options) -> Vec<Arc<dyn TableFormat>> {
    vec![
        Arc::new(ParquetFormat { rows_of_part: options.parts.rows }),
        Arc::new(JsonFormat { options: options.lines.clone() }),
        Arc::new(CsvFormat { options: options.lines.clone() }),
    ]
}

/// A file format that tables can be made of.
pub trait TableFormat: FileFormat {
    fn opener(&self, table: &NewTable) -> Arc<dyn TableOpener>;
}

/// What a query says about a table of files.
pub struct NewTable<'a> {
    /// The first path, which can have wildcards.
    pub path: &'a str,
    /// Those of the format, which it has [checked](FileFormat::check).
    pub options: &'a [GivenOption],
    /// Whether all files say together what the columns are, and not the first ones.
    pub by_name: bool,
    /// Moments are shown in this one.
    pub zone: Zone,
}

impl NewTable<'_> {
    /// The path without what says how it's compressed, in lowercase.
    pub fn uncompressed_path(&self) -> String {
        decompress::without_ending(self.path).to_lowercase()
    }
}

/// Opens the files of a table, and makes that.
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
    /// The same formats for the parser.
    pub(crate) fn names_of_formats(&self) -> Vec<Arc<dyn FileFormat>> {
        self.formats.iter().map(|format| format.clone() as _).collect()
    }

    /// The name of the format of a file that starts like this. It can be compressed.
    pub(crate) fn recognize(&self, start: &[u8]) -> Option<&'static str> {
        let start = decompress::start_of(start);
        self.formats.iter().find(|format| format.recognizes(&start)).map(|format| format.names().name)
    }

    pub(crate) fn opener_for(&self, FileSource { format, paths, options }: &FileSource) -> Arc<dyn TableOpener> {
        let format = self.formats.iter().find(|other| other.names().name == *format).expect("it's one of these");
        format.opener(&NewTable { path: &paths[0], options: &options.own, by_name: options.by_name.unwrap_or(self.options.by_name), zone: self.options.time_zone })
    }
}
