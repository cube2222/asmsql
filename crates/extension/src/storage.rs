//! Where the bytes of files come from.

use std::{
    io,
    ops::{Deref, Range},
    pin::Pin,
    sync::Arc,
};

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// How much of the end of a file to read at first. Most footers of Parquet files are shorter than this.
pub const USUAL_END: usize = 64 << 10;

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

    /// Says whether something is going to read its data again after what's reading it now. Then it can be worth keeping what that needs. By default, that makes no difference.
    fn will_be_read_again(&self, _again: bool) {}

    /// How many lines and bytes of the file come before what this reads.
    fn before(&self) -> (usize, u64) {
        (0, 0)
    }

    /// How much memory it takes for as long as the file is open, because it can't be read in parts.
    fn held(&self) -> usize {
        0
    }

    /// Any bytes that are different once the file has changed, or nothing if nobody knows. Only after asking for its size or its end.
    fn version(&self) -> Vec<u8> {
        vec![]
    }

    /// How much of its end is worth reading at once, if every read takes a while. The engine does that when somebody asks for less, and keeps it.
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
    pub bytes: FileBytes,
}

/// The bytes of a range.
pub enum FileBytes {
    /// The start of a buffer.
    Buffer(Vec<u8>, usize),
    /// A part of something that's in memory anyway, such as a file that's mapped.
    Shared(Arc<dyn AsRef<[u8]> + Send + Sync>, Range<usize>),
}

impl FileBytes {
    /// Copies them if somebody else has them as well.
    pub fn into_vec(self) -> Vec<u8> {
        match self {
            FileBytes::Buffer(mut buffer, len) => {
                buffer.truncate(len);
                buffer
            }
            shared => shared.to_vec(),
        }
    }
}

impl From<Vec<u8>> for FileBytes {
    fn from(bytes: Vec<u8>) -> Self {
        let len = bytes.len();
        FileBytes::Buffer(bytes, len)
    }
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

/// A file that was read as a whole already.
pub struct InMemory {
    name: String,
    len: usize,
    /// The file and the padding after it.
    bytes: Arc<Vec<u8>>,
}

impl InMemory {
    pub fn new(name: String, mut bytes: Vec<u8>, padding: usize) -> Self {
        let len = bytes.len();
        bytes.resize(len + padding, 0);
        InMemory { name, len, bytes: Arc::new(bytes) }
    }

    pub fn len(&self) -> usize {
        self.len
    }
}

impl Storage for InMemory {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn version(&self) -> Vec<u8> {
        let end = &self.bytes[self.len.saturating_sub(4096)..self.len];
        [&self.len.to_le_bytes(), end].concat()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let end = End { size: self.len as u64, bytes: FileBytes::Shared(self.bytes.clone(), self.len.saturating_sub(len)..self.len) };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        for (range, buffer) in &mut ranges {
            let bytes = &self.bytes[range.start as usize..range.end as usize];
            buffer[..bytes.len()].copy_from_slice(bytes);
        }
        Box::pin(async { Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect()) })
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<FileBytes> {
        let range = range.start as usize..range.end as usize;
        (range.end + padding <= self.bytes.len()).then(|| FileBytes::Shared(self.bytes.clone(), range))
    }
}
