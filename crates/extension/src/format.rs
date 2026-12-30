//! What a file format has to do.

use crate::{BoxFuture, Result, Storage};
use std::{any::Any, sync::Arc};

/// Opens the files of a table, one after the other or several at the same time.
pub trait Opener: Send + Sync {
    /// Finds out what's in a file, best with a single request, such as for its [end](Storage::read_end). It shouldn't wait for anything but the file.
    fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<Result<OpenFile>>;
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
