//! Tables that aren't made of files, such as those on a server.

use crate::{BoxFuture, GivenOption, Result, Table, WrongOption, Zone};
use std::sync::Arc;

/// A kind of source, such as PostgreSQL. It's the same for all queries.
pub trait SourceKind: Send + Sync {
    fn names(&self) -> &'static SourceNames;

    /// Whether these options of `ATTACH` make sense. All of them are among those in the [names](SourceNames::options), and none is there twice.
    fn check(&self, options: &[GivenOption]) -> std::result::Result<(), WrongOption>;

    /// For `ATTACH 'postgres://...' AS shop`. It shouldn't connect yet, because maybe no statement needs it. The URL and options can have a password, so no error may show them, also none of
    /// those that come later.
    fn attach(&self, url: &str, options: &[GivenOption]) -> Result<Arc<dyn Source>>;
}

/// What a kind of source is called, in lowercase.
pub struct SourceNames {
    /// What its URLs start with, without the `://`. No other kind has the same.
    pub schemes: &'static [&'static str],
    /// Its options, each with other names for the same.
    pub options: &'static [(&'static str, &'static [&'static str])],
    /// The function in `FROM` that sends it a whole query, such as `postgres_query('shop', 'SELECT ...')`. No other function may have the same name. `None` if it has no queries of its own.
    pub query: Option<&'static str>,
}

/// What a statement reads from a source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Asked {
    /// For `shop.public.orders`, it's `["public", "orders"]`. As in PostgreSQL, names are in lowercase unless they are in quotes.
    Table(Vec<String>),
    /// The text of a query in the source's own language. Nobody has looked at it yet, so it can be anything, and the source makes sure that it only reads. Its table should say whether it
    /// returns [the same again](Table::is_repeatable).
    Query(String),
}

/// A table that a source has, for `SHOW TABLES`.
pub struct Listed {
    /// As in [`Asked::Table`].
    pub name: Vec<String>,
    /// Such as `table` or `view`.
    pub kind: &'static str,
}

/// Something that was attached. It lasts until the end of the session, or until `DETACH`.
///
/// All of its functions, and what they return, run on the same `tokio` runtime, which lives until [`finish`](Self::finish) has returned. So it can start tasks of its own at any time, also when
/// something is dropped.
pub trait Source: Send + Sync {
    /// Everything that a statement needs of it, in this order. It comes together, so that it can be from the same snapshot, and it's called again for the next statement. Each table is there
    /// once, but the same query can be there several times if the statement has it in several places. Moments are shown in this time zone.
    fn open(self: Arc<Self>, asked: Vec<Asked>, zone: Zone) -> BoxFuture<Result<Vec<Arc<dyn Table>>>>;

    /// All tables that somebody can read, in the order in which they should be shown.
    fn tables(self: Arc<Self>) -> BoxFuture<Result<Vec<Listed>>>;

    /// Waits for what still has to be done, such as cancelling on a server. That's always called at the end, also after an error or if somebody has cancelled the statement, and nothing that
    /// `open` has returned is there anymore. But it only gets a few seconds.
    fn finish(self: Arc<Self>) -> BoxFuture<()>;
}
