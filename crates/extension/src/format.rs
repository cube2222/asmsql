//! What a file format has to do.

use crate::{BoxFuture, Storage};
use std::{any::Any, sync::Arc};

/// A file format, which is the same for all queries.
pub trait FileFormat: Send + Sync {
    fn names(&self) -> &'static Names;

    /// Whether a file starts like this. That's for files whose name doesn't say what they are, and the first format that says yes gets them. If the file is compressed, this is what comes out of
    /// it.
    fn recognizes(&self, start: &[u8]) -> bool;

    /// Whether these options of a query make sense. All of them are among those in the [names](Names::options), and none is there twice.
    fn check(&self, options: &[GivenOption]) -> Result<(), WrongOption>;
}

/// What a format and everything about it is called in a query, in lowercase.
pub struct Names {
    /// No other format has the same.
    pub name: &'static str,
    /// What its files end with, without the point: `csv` and `tsv`.
    pub endings: &'static [&'static str],
    /// Whether that can be followed by `.gz` or `.zst`, because it makes sense to compress whole files. The engine takes care of that.
    pub can_be_compressed: bool,
    /// Functions in `FROM`, such as `read_csv`.
    pub functions: &'static [&'static str],
    /// Its options, each with other names for the same. There are more that all formats have, such as `filename`, but only the engine has to know about these.
    pub options: &'static [(&'static str, &'static [&'static str])],
}

/// An option in a query, as in `read_csv('x.csv', delim = ';')`.
#[derive(Clone, Debug, PartialEq)]
pub struct GivenOption {
    /// The first of its names.
    pub name: &'static str,
    pub setting: Setting,
}

/// What an option is set to.
#[derive(Clone, Debug, PartialEq)]
pub enum Setting {
    Bool(bool),
    Number(i64),
    Text(String),
    List(Vec<String>),
    /// Texts with names, as in `{'a': 'INTEGER'}`.
    Named(Vec<(String, String)>),
}

impl Setting {
    /// Also for `'true'` and 1, as in DuckDB.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Setting::Bool(value) => Some(*value),
            Setting::Number(number @ (0 | 1)) => Some(*number == 1),
            Setting::Text(text) => ["false", "true"].iter().position(|name| text.eq_ignore_ascii_case(name)).map(|number| number == 1),
            _ => None,
        }
    }
}

/// One of the options is wrong.
#[derive(Clone, Debug, PartialEq)]
pub struct WrongOption {
    pub number: usize,
    /// A sentence of its own, such as "It has to be a text".
    pub why: String,
}

/// Opens the files of a table, one after the other or several at the same time.
pub trait Opener: Send + Sync {
    /// Finds out what's in a file, best with a single request, such as for its [end](Storage::read_end). It shouldn't wait for anything but the file.
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<crate::Result<OpenFile>>;
}

/// A file that was opened.
#[derive(Clone)]
pub struct OpenFile {
    /// Usually the one that was opened. But it can also be one that only has a part of it.
    pub file: Arc<dyn Storage>,
    pub size: u64,
    /// What the format has found out about it.
    pub content: Arc<dyn Any + Send + Sync>,
    /// If its end is needed again later, from where on. The engine keeps it in memory if it was read anyway.
    pub again: Option<u64>,
}
