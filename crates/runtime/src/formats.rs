//! What the engine needs to know about file formats, and which ones there are.

#[cfg(test)]
mod patterns;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(test)]
mod tiny;

use crate::{
    Engine, Error, Options, decompress,
    lines::{CsvFormat, JsonFormat},
    parquet::{ParquetFormat, ParquetOptions},
};
use compiler::{Expr, FileSource, MomentFormat, moment_format, type_named, value_read_as};
use extension::{FileFormat, MomentPattern, MomentTexts, NewTable, Opener, ReadAs, SqlTypes, Type, Zone};
use std::sync::Arc;

/// The file formats that are always there. The first one that recognizes a file gets it. Others come [on top](Engine::with_format).
pub fn all(options: &Options) -> Vec<Arc<dyn FileFormat>> {
    vec![
        Arc::new(ParquetFormat { options: ParquetOptions { parts: options.parts, skip: options.skip } }),
        Arc::new(JsonFormat { options: options.lines.clone() }),
        Arc::new(CsvFormat { options: options.lines.clone() }),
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
        format.opener(&NewTable { path: decompress::without_ending(&paths[0]).to_lowercase(), options: &options.own, by_name: options.by_name.unwrap_or(self.options.by_name), zone: self.options.time_zone, types: SQL_TYPES })
    }
}

/// The answers of the front end.
struct TypesOfSql;

pub const SQL_TYPES: &dyn SqlTypes = &TypesOfSql;

impl SqlTypes for TypesOfSql {
    fn named(&self, name: &str, zone: Zone) -> extension::Result<Type> {
        Ok(type_named(name, zone).map_err(Error::from)?)
    }

    fn moments(&self, MomentPattern { format, zone }: &MomentPattern, are_dates: bool) -> extension::Result<Arc<dyn MomentTexts>> {
        Ok(Arc::new(Moments(moment_format(format, are_dates, *zone).map_err(Error::from)?)))
    }

    fn check(&self, stored: Type, read_as: &ReadAs) -> extension::Result<()> {
        value_read_as(read_as, Expr::column(0, stored)).map_err(Error::from)?;
        Ok(())
    }
}

struct Moments(MomentFormat);

impl MomentTexts for Moments {
    fn ty(&self) -> Type {
        self.0.ty
    }

    fn fits(&self, text: &[u8]) -> bool {
        self.0.read(text).is_some()
    }
}
