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
}

/// Something that was attached. It lasts until the last statement of a call.
///
/// All of its functions, and what they return, run on the same `tokio` runtime, which lives until [`finish`](Self::finish) has returned. So it can start tasks of its own at any time, also when
/// something is dropped.
pub trait Source: Send + Sync {
    /// All of its tables that a statement needs, in this order, and each of them once. They come together, so that they can be from the same snapshot, and it's called again for the next
    /// statement. For `shop.public.orders`, the name is `["public", "orders"]`. As in PostgreSQL, names are in lowercase unless they are in quotes. Moments are shown in this time zone.
    fn open(self: Arc<Self>, names: Vec<Vec<String>>, zone: Zone) -> BoxFuture<Result<Vec<Arc<dyn Table>>>>;

    /// Waits for what still has to be done, such as cancelling on a server. That's always called at the end, also after an error or if somebody has cancelled the statement, and nothing that
    /// `open` has returned is there anymore. But it only gets a few seconds.
    fn finish(self: Arc<Self>) -> BoxFuture<()>;
}
