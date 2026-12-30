//! Where the bytes of files come from.

use std::{
    io,
    ops::{Deref, Range},
    pin::Pin,
    sync::Arc,
};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// A file that can be read in pieces, in any order and several at once. A read that isn't needed
/// anymore is cancelled by dropping its future.
pub trait Storage: Send + Sync {
    /// For error messages.
    fn name(&self) -> String;

    /// Whether every read takes a while to start, so that it's worth doing many at once.
    fn is_remote(&self) -> bool {
        false
    }

    /// Whether it can be read several times, and always has the same bytes. If not, its table is only read once after it was opened.
    fn is_repeatable(&self) -> bool {
        true
    }

    /// How many lines and bytes of the file come before what this reads.
    fn before(&self) -> (usize, u64) {
        (0, 0)
    }

    /// How much memory it takes for as long as the file is open, because it can't be read in parts.
    fn held(&self) -> usize {
        0
    }

    /// Any bytes that are probably different once the file has changed. Only after asking for its size or its end.
    fn version(&self) -> Vec<u8> {
        vec![]
    }

    /// How much to read from the end at first, before it's known how long the footer is. If every read
    /// takes a while, it's worth reading more than necessary.
    fn first_read(&self) -> usize {
        0
    }

    /// Whether that's certainly the whole file.
    fn is_read_at_once(&self) -> bool {
        false
    }

    /// How long the file is.
    fn size(&self) -> BoxFuture<io::Result<u64>> {
        let end = self.read_end(0);
        Box::pin(async { Ok(end.await?.size) })
    }

    /// Reads the last `len` bytes, or the whole file if it's shorter.
    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>>;

    /// Fills the start of each buffer with the bytes in its range, and returns the buffers in the same
    /// order. This is only possible after asking for the size or for the end of the file.
    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>>;

    /// The bytes in the range, if they are in memory already, so that they don't have to be copied. It must be possible to read `padding` more bytes after them, which can be anything.
    fn cached(&self, _range: Range<u64>, _padding: usize) -> Option<FileBytes> {
        None
    }
}

/// The end of a file.
pub struct End {
    /// The size of the whole file.
    pub size: u64,
    pub bytes: Vec<u8>,
}

/// The bytes of a range.
pub enum FileBytes {
    /// The start of a buffer.
    Buffer(Vec<u8>, usize),
    /// A part of something that's in memory anyway, such as a file that's mapped.
    Shared(Arc<dyn AsRef<[u8]> + Send + Sync>, Range<usize>),
}

impl Deref for FileBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            FileBytes::Buffer(buffer, len) => &buffer[..*len],
            FileBytes::Shared(bytes, range) => &(**bytes).as_ref()[range.clone()],
        }
    }
}
