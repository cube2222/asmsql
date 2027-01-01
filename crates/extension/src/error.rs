//! Why something can't be read.

use crate::BoxFuture;
use std::{any::Any, fmt, io};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{name}: {source}")]
    Io { name: String, source: io::Error },
    /// Something that can't be read, in a file or from a server. The text should say what that is, and where: the name of the file or table, and of the column. For files, see
    /// [`reading`](crate::reading).
    #[error("{0}")]
    Unreadable(String),
    /// The same, but there's more to say about it.
    #[error("{0}")]
    Detailed(Box<dyn Detailed>),
    #[error("not supported: {0}")]
    Unsupported(String),
    /// A value that its type has no room for. If a query has intervals, it runs again with [larger ones](crate::IntervalKind::Large).
    #[error("the result is out of range")]
    OutOfRange,
    /// See [`Memory`](crate::Memory).
    #[error("the query needs more than the limit of {} MB of memory", .0 >> 20)]
    QueryMemory(usize),
    /// One of the engine. Whoever gets it only passes it on.
    #[error("the engine has failed")]
    Engine(Box<dyn Any + Send>),
}

/// An error that can say more once somebody gets to see it, such as the number of a line. Most of them never get to anybody, for example because no row needs the value, so it isn't worth it
/// before that.
pub trait Detailed: fmt::Display + fmt::Debug + Send + Sync {
    fn with_details(self: Box<Self>) -> BoxFuture<Error>;
}
