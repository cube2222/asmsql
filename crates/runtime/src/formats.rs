//! What the engine needs to know about file formats, and which ones there are.

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tiny;

use crate::{
    Engine, Error, Options, Result, decompress,
    converted::Other,
    file_columns::MOST_PLACES,
    file_table::FileTable,
    lines::{CsvFormat, JsonFormat},
    parquet::ParquetFormat,
    reader::{ReadWith, Reading},
    skipping::Pieces,
    storage::{BoxFuture, Storage},
};
use compiler::{FileSource, Schema, Zone};
use extension::{FileFormat, GivenOption, OpenFile, Opener};
use std::{
    any::Any,
    collections::BTreeSet,
    future::ready,
    sync::Arc,
};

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

    /// Of files with their rows in this order. There's at least one. `like` is what this format has made of some of them, and says what the columns are, if that matters.
    fn table(self: Arc<Self>, files: Vec<OpenFile>, like: Option<Arc<dyn Contents>>) -> BoxFuture<Result<Arc<dyn Contents>>>;

    /// A table of some more files, of which a scan only needs these columns. It has started already, with the columns of the first files. Without this, a statement always waits until all files are open.
    fn more(&self, _files: Vec<OpenFile>, _first: &dyn Contents, _reads: &BTreeSet<usize>) -> Result<Arc<dyn Contents>> {
        Err(Error::NeedsAllFiles)
    }
}

/// What a format has made of one or more files. Columns that come from their names aren't a part of it.
///
/// Only the first two functions are needed. The others save work, or allow more.
pub trait Contents: Any + Send + Sync {
    /// The names and types of its columns, and what's known about them.
    fn schema(&self) -> Schema;

    /// Starts to read the files. The engine knows more about them, such as which ones a scan needs, going by their names.
    fn read<'s>(self: Arc<Self>, files: &FileTable, with: ReadWith<'s>) -> Reading<'s>;

    /// Its pieces, such as row groups. Then the engine finds out which ones a scan needs, answers questions without reading anything, and can read single rows again.
    fn pieces(&self) -> Option<&dyn Pieces> {
        None
    }

    /// Which of these columns have another type in a file, or aren't there. The engine casts them, and the reader is asked for the type of the file.
    fn other_types(&self, _file: usize, _columns: &mut dyn Iterator<Item = usize>) -> Vec<Other> {
        vec![]
    }

    /// Whether it can read decimals of 38 digits as numbers of 128 bits.
    fn has_large_decimals(&self) -> bool {
        false
    }

    /// How many [places](extension::ReadBatch::places) for rows the last file has at most.
    fn places_in_last(&self) -> usize {
        MOST_PLACES
    }

    /// Without pieces: whether these files are so small that several threads couldn't share the work.
    fn is_for_one_thread(&self, _needed: &[bool]) -> bool {
        false
    }

    /// Without pieces: a small table with some of the rows, from many places, and its files.
    fn sample(self: Arc<Self>) -> BoxFuture<Result<Option<Sample>>> {
        Box::pin(ready(Ok(None)))
    }

    /// The names of columns where only other files can say what they are.
    fn uncertain(&self) -> &[String] {
        &[]
    }
}

pub type Sample = (Arc<dyn Contents>, Arc<[Arc<dyn Storage>]>);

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
