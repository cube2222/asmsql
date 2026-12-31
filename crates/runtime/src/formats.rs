//! What the engine needs to know about file formats, and which ones there are.

#[cfg(test)]
mod patterns;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod tiny;

use crate::{
    Engine, Options, decompress,
    lines::{Background, CsvFormat, JsonFormat},
    parquet::{ParquetFormat, ParquetOptions},
};
use compiler::FileSource;
use extension::{FileFormat, NewTable, Opener};
use std::sync::Arc;

/// The file formats that are always there. The first one that recognizes a file gets it. Others come [on top](Engine::with_format).
pub fn all(options: &Options, background: &Background) -> Vec<Arc<dyn FileFormat>> {
    vec![
        Arc::new(ParquetFormat { options: ParquetOptions { parts: options.parts, skip: options.skip } }),
        Arc::new(JsonFormat { options: options.lines.clone(), background: background.clone() }),
        Arc::new(CsvFormat { options: options.lines.clone(), background: background.clone() }),
    ]
}

impl Engine {
    /// The name of the format of a file that starts like this. It can be compressed.
    pub(crate) fn recognize(&self, start: &[u8]) -> Option<&'static str> {
        let start = decompress::start_of(start);
        self.formats.iter().find(|format| format.recognizes(&start)).map(|format| format.names().name)
    }

    pub(crate) fn opener_for(&self, FileSource { format, paths, options }: &FileSource) -> Arc<dyn Opener> {
        let format = self.formats.iter().find(|other| other.names().name == *format).expect("it's one of these");
        format.opener(&NewTable { path: decompress::without_ending(&paths[0]).to_lowercase(), options: &options.own, by_name: options.by_name.unwrap_or(self.options.by_name), zone: self.options.time_zone })
    }
}
