//! Where the bytes of files come from.

use crate::{Error, Result};
use futures_util::future::try_join_all;
use std::{
    ffi::c_void,
    fs::File,
    future::Future,
    io,
    ops::{Deref, Range},
    os::{fd::AsRawFd, unix::fs::{FileExt, MetadataExt}},
    path::Path,
    pin::Pin,
    ptr::null_mut,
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

    /// Any bytes that are probably different once the file has changed. Only after asking for its size or its end.
    fn version(&self) -> Vec<u8> {
        vec![]
    }

    /// How much to read from the end at first, before it's known how long the footer is. If every read
    /// takes a while, it's worth reading more than necessary.
    fn first_read(&self) -> usize {
        0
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

    /// The bytes in the range, if they are in memory already, so that they don't have to be copied.
    /// It must be possible to read `padding` more bytes after them.
    fn cached(&self, _range: Range<u64>, _padding: usize) -> Option<Bytes> {
        None
    }
}

/// Most footers of Parquet files are shorter than this.
pub const USUAL_FOOTER: usize = 64 << 10;

/// The end of a file.
pub struct End {
    /// The size of the whole file.
    pub size: u64,
    pub bytes: Vec<u8>,
}

/// The bytes of a range.
pub enum Bytes {
    /// The start of a buffer.
    Buffer(Vec<u8>, usize),
    Shared(Arc<Vec<u8>>, Range<usize>),
    Mapped(MappedBytes),
}

impl Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Bytes::Buffer(buffer, len) => &buffer[..*len],
            Bytes::Shared(buffer, range) => &buffer[range.clone()],
            Bytes::Mapped(bytes) => bytes,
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
        let end = End { size: self.len as u64, bytes: self.bytes[self.len.saturating_sub(len)..self.len].to_vec() };
        Box::pin(async { Ok(end) })
    }

    fn read(&self, mut ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        for (range, buffer) in &mut ranges {
            let bytes = &self.bytes[range.start as usize..range.end as usize];
            buffer[..bytes.len()].copy_from_slice(bytes);
        }
        Box::pin(async { Ok(ranges.into_iter().map(|(_, buffer)| buffer).collect()) })
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<Bytes> {
        let range = range.start as usize..range.end as usize;
        (range.end + padding <= self.bytes.len()).then(|| Bytes::Shared(self.bytes.clone(), range))
    }
}

/// Another file whose end was read already.
pub struct WithEnd {
    pub storage: Arc<dyn Storage>,
    /// Where the end starts.
    pub start: u64,
    pub end: Arc<Vec<u8>>,
}

impl Storage for WithEnd {
    fn name(&self) -> String {
        self.storage.name()
    }

    fn is_remote(&self) -> bool {
        self.storage.is_remote()
    }

    fn is_repeatable(&self) -> bool {
        self.storage.is_repeatable()
    }

    fn version(&self) -> Vec<u8> {
        self.storage.version()
    }

    fn first_read(&self) -> usize {
        self.storage.first_read()
    }

    fn size(&self) -> BoxFuture<io::Result<u64>> {
        self.storage.size()
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        self.storage.read_end(len)
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        self.storage.read(ranges)
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<Bytes> {
        let start = range.start.checked_sub(self.start)? as usize;
        let end = start + (range.end - range.start) as usize;
        (end + padding <= self.end.len()).then(|| Bytes::Shared(self.end.clone(), start..end))
    }
}

/// Part of a file that's mapped into memory.
pub struct MappedBytes {
    map: Arc<Map>,
    range: Range<usize>,
}

impl Deref for MappedBytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.map.start.add(self.range.start).cast(), self.range.len()) }
    }
}

struct Map {
    start: *mut c_void,
    len: usize,
}

// It's only ever read.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

impl Map {
    fn new(file: &File) -> io::Result<Self> {
        let len = file.metadata()?.len() as usize;
        let start = unsafe { libc::mmap(null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
        if start == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(Map { start, len }) }
    }

    /// Whether the range is probably in the page cache. It only looks at some of the pages, because
    /// looking at all of them takes about 0.6 µs each. For files that the user can't write to, Linux
    /// always says yes.
    fn is_resident(&self, range: &Range<usize>) -> bool {
        const DISTANCE: usize = 256 << 10;
        /// The lowest bit, on both macOS and Linux.
        const RESIDENT: i32 = 1;
        let page = page_size();
        // The last byte as well, unless there's none.
        range.clone().step_by(DISTANCE).chain(range.clone().next_back()).all(|at| {
            let mut state = 0;
            let result = unsafe { libc::mincore(self.start.add(at / page * page), 1, &mut state) };
            result == 0 && state as i32 & RESIDENT != 0
        })
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.start, self.len) };
    }
}

fn page_size() -> usize {
    unsafe { libc::sysconf(libc::_SC_PAGESIZE) as usize }
}

/// What's in the page cache is used in place, which is faster than copying it. Everything else is
/// read by an IO thread, so that workers don't wait for the disk in a page fault. See
/// `docs/research/20261228-reading-files.md`.
///
/// The process crashes if a file gets shorter while it's being read.
pub struct LocalFile {
    name: String,
    file: Arc<File>,
    /// `None` for empty files, which can't be mapped.
    map: Option<Arc<Map>>,
}

impl LocalFile {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        let file = File::open(path)?;
        let map = Map::new(&file).ok().map(Arc::new);
        Ok(LocalFile { name: path.display().to_string(), file: Arc::new(file), map })
    }
}

impl Storage for LocalFile {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn version(&self) -> Vec<u8> {
        self.file.metadata().map_or(vec![], |file| [file.len(), file.mtime() as u64, file.mtime_nsec() as u64].map(u64::to_le_bytes).concat())
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let file = self.file.clone();
        in_background(move || {
            let size = file.metadata()?.len();
            let len = size.min(len as u64);
            let mut bytes = vec![0; len as usize];
            file.read_exact_at(&mut bytes, size - len)?;
            Ok(End { size, bytes })
        })
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        let file = self.file.clone();
        let read = move |(range, mut buffer): (Range<u64>, Vec<u8>)| {
            let file = file.clone();
            in_background(move || {
                let len = (range.end - range.start) as usize;
                file.read_exact_at(&mut buffer[..len], range.start).map(|()| buffer)
            })
        };
        Box::pin(async move { try_join_all(ranges.into_iter().map(read)).await })
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<Bytes> {
        let map = self.map.as_ref()?;
        let range = range.start as usize..range.end as usize;
        // The rest of the last page is readable, and full of zeros.
        let fits = range.end + padding <= map.len.next_multiple_of(page_size());
        (fits && map.is_resident(&range)).then(|| Bytes::Mapped(MappedBytes { map: map.clone(), range }))
    }
}

/// Local files as storage.
pub fn local_files(paths: &[impl AsRef<Path>]) -> Result<Vec<Arc<dyn Storage>>> {
    let open = |path: &Path| -> io::Result<Arc<dyn Storage>> { Ok(Arc::new(LocalFile::open(path)?)) };
    let error = |path: &Path, source| Error::Io { name: path.display().to_string(), source };
    paths.iter().map(|path| open(path.as_ref()).map_err(|source| error(path.as_ref(), source))).collect()
}

/// Runs a function that may have to wait for the disk.
fn in_background<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> BoxFuture<T> {
    Box::pin(async { tokio::task::spawn_blocking(f).await.expect("reading doesn't panic") })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// Writes a file that isn't in the page cache.
    fn write_uncached(path: &Path, bytes: &[u8]) {
        let mut file = File::create(path).unwrap();
        #[cfg(target_os = "macos")]
        assert_ne!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_NOCACHE, 1) }, -1);
        file.write_all(bytes).unwrap();
        file.sync_all().unwrap();
        #[cfg(target_os = "linux")]
        assert_eq!(unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) }, 0);
    }

    #[test]
    fn only_cached_bytes_are_mapped() {
        // Linux often keeps the other directory for temporary files in memory.
        let path = Path::new("/var/tmp").join(format!("storage-test-{}", std::process::id()));
        let page = page_size();
        let bytes: Vec<u8> = (0..100 * page).map(|i| (i / 1000) as u8).collect();
        write_uncached(&path, &bytes);

        let file = LocalFile::open(&path).unwrap();
        let range = 10..50 * page as u64;
        assert!(file.cached(range.clone(), 0).is_none());
        let mut buffer = vec![0; bytes.len()];
        file.file.read_exact_at(&mut buffer, 0).unwrap();
        assert_eq!(*file.cached(range, 128).unwrap(), bytes[10..50 * page]);

        // At the end of the file, there's nothing after it that could be read.
        let end = bytes.len() as u64;
        assert!(file.cached(end - 100..end, 1).is_none());
        assert_eq!(*file.cached(end - 100..end, 0).unwrap(), bytes[bytes.len() - 100..]);

        // Without any bytes, there's nothing to wait for.
        for at in [0, 10, end] {
            assert!(file.cached(at..at, 0).unwrap().is_empty());
        }
        std::fs::remove_file(path).unwrap();
    }
}
