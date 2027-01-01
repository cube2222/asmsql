//! What a file format has to do.

use crate::{BoxFuture, MomentPattern, ReadAs, Storage, Table, Type, Zone};
use std::{any::Any, collections::BTreeSet, sync::Arc};

/// A file format, which is the same for all queries.
pub trait FileFormat: Send + Sync {
    fn names(&self) -> &'static Names;

    /// Whether a file starts like this. That's for files whose name doesn't say what they are, and the first format that says yes gets them. If the file is compressed, this is what comes out of
    /// it.
    fn recognizes(&self, start: &[u8]) -> bool;

    /// Whether these options of a query make sense. All of them are among those in the [names](Names::options), and none is there twice.
    fn check(&self, options: &[GivenOption]) -> Result<(), WrongOption>;

    /// What opens the files of a new table.
    fn opener(&self, table: &NewTable) -> Arc<dyn Opener>;
}

/// What a format can ask about the types of SQL. The engine has the answers.
pub trait SqlTypes: Send + Sync {
    /// The type with this name, such as `DECIMAL(10, 2)`. A timestamp with a time zone is shown in this one.
    fn named(&self, name: &str, zone: Zone) -> crate::Result<Type>;

    /// A format of dates, or otherwise of timestamps. It's an error if something is wrong with the format itself.
    fn moments(&self, format: &MomentPattern, are_dates: bool) -> crate::Result<Arc<dyn MomentTexts>>;

    /// It's an error if the query can't make what it wants of values with this type, for example because there's no such cast.
    fn check(&self, stored: Type, read_as: &ReadAs) -> crate::Result<()>;
}

/// Dates or timestamps that are all written in the same way, such as `31.12.2026`.
pub trait MomentTexts: Send + Sync {
    /// What they are.
    fn ty(&self) -> Type;

    fn fits(&self, text: &[u8]) -> bool;
}

/// What a query says about a table of files.
pub struct NewTable<'a> {
    /// The first path, which can have wildcards. It's in lowercase, and without what says how the file is compressed.
    pub path: String,
    /// Those of the format, which it has [checked](FileFormat::check).
    pub options: &'a [GivenOption],
    /// Whether all files say together what the columns are, and not the first ones.
    pub by_name: bool,
    /// Moments are shown in this one.
    pub zone: Zone,
    /// For questions about the types of SQL, such as the one that an option names.
    pub types: &'static dyn SqlTypes,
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

/// Opens the files of a table, one after the other or several at the same time, and makes the table.
pub trait Opener: Send + Sync {
    /// Finds out what's in a file, best with a single request, such as for its [end](Storage::read_end). It shouldn't wait for anything but the file.
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<crate::Result<OpenFile>>;

    /// Whether an open file says what its columns are, because opening it has read that. If not, opening it takes no time, but making a table needs a sample of some files.
    fn knows_columns(&self) -> bool;

    /// Of files with their rows in this order. There's at least one. `like` is what this format has made of some of them, and says what the columns are, if that matters. The engine
    /// calls this within its `tokio` runtime, and a format can rely on that, for example to keep `Handle::current()`. So a test that calls it has to do the same.
    fn table(self: Arc<Self>, files: Vec<OpenFile>, like: Option<Arc<dyn Table>>) -> BoxFuture<crate::Result<Arc<dyn Table>>>;

    /// A table of some more files, of which a scan only needs these columns. It has started already, with the columns of the first files. With `None`, a statement waits until all files are open.
    fn more(&self, _files: Vec<OpenFile>, _first: &dyn Table, _reads: &BTreeSet<usize>) -> crate::Result<Option<Arc<dyn Table>>> {
        Ok(None)
    }
}

/// What a format knows about a file. The format turns it into its own type again, as [`Any`].
pub trait Content: Any + Send + Sync {
    /// About how much memory it takes. In a session, it stays after a query, and what was used longest ago goes first.
    fn memory(&self) -> usize;
}

impl Content for () {
    fn memory(&self) -> usize {
        0
    }
}

/// A file that was opened.
#[derive(Clone)]
pub struct OpenFile {
    /// Usually the one that was opened. But it can also be one that only has a part of it.
    pub file: Arc<dyn Storage>,
    pub size: u64,
    /// What the format has found out about it. It can be used again by another table, as long as the file stays the same.
    pub content: Arc<dyn Content>,
    /// If its end is needed again later, from where on. The engine keeps it in memory if it was read anyway.
    pub again: Option<u64>,
}

/// A URL without what comes after its path: `https://example.com/x.csv?token=123`. Anything else stays the same.
pub fn without_query(name: &str) -> &str {
    let is_url = name.starts_with("https://") || name.starts_with("http://");
    name.split(['?', '#']).next().filter(|_| is_url).unwrap_or(name)
}
