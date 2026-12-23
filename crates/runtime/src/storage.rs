//! Where the bytes of files come from.

use std::{
    ffi::c_void,
    fs::File,
    future::Future,
    io,
    ops::{Deref, Range},
    os::{fd::AsRawFd, unix::fs::FileExt},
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

    /// The number of bytes in the file.
    fn size(&self) -> BoxFuture<io::Result<u64>>;

    /// Fills the start of `buffer` with the bytes in the range, and returns it.
    fn read(&self, range: Range<u64>, buffer: Vec<u8>) -> BoxFuture<io::Result<Vec<u8>>>;

    /// The bytes in the range, if they are in memory already, so that they don't have to be copied.
    /// It must be possible to read `padding` more bytes after them.
    fn cached(&self, _range: Range<u64>, _padding: usize) -> Option<MappedBytes> {
        None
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
        range.clone().step_by(DISTANCE).chain([range.end - 1]).all(|at| {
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
/// `research/20261223-execution-and-io.md`.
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

    fn size(&self) -> BoxFuture<io::Result<u64>> {
        let size = self.file.metadata().map(|m| m.len());
        Box::pin(async { size })
    }

    fn read(&self, range: Range<u64>, mut buffer: Vec<u8>) -> BoxFuture<io::Result<Vec<u8>>> {
        let file = self.file.clone();
        Box::pin(async move {
            let read = move || {
                let len = (range.end - range.start) as usize;
                file.read_exact_at(&mut buffer[..len], range.start).map(|()| buffer)
            };
            tokio::task::spawn_blocking(read).await.expect("reading doesn't panic")
        })
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<MappedBytes> {
        let map = self.map.as_ref()?;
        let range = range.start as usize..range.end as usize;
        // The rest of the last page is readable, and full of zeros.
        let fits = range.end + padding <= map.len.next_multiple_of(page_size());
        (fits && map.is_resident(&range)).then(|| MappedBytes { map: map.clone(), range })
    }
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
        std::fs::remove_file(path).unwrap();
    }
}
