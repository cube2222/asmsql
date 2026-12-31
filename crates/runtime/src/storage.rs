//! Where the bytes of files come from.

use crate::{Error, Result};
pub use extension::{BoxFuture, End, FileBytes, Storage};
use futures_util::future::try_join_all;
use std::{
    cell::Cell,
    collections::HashMap,
    ffi::c_void,
    fs::File,
    future::ready,
    io,
    ops::Range,
    os::{fd::AsRawFd, unix::fs::{FileExt, MetadataExt}},
    path::Path,
    ptr::null_mut,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

/// Most footers of Parquet files are shorter than this.
pub const USUAL_FOOTER: usize = 64 << 10;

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

    fn will_be_read_again(&self, again: bool) {
        self.storage.will_be_read_again(again);
    }

    fn held(&self) -> usize {
        self.storage.held()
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

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<FileBytes> {
        let start = range.start.checked_sub(self.start)? as usize;
        let end = start + (range.end - range.start) as usize;
        (end + padding <= self.end.len()).then(|| FileBytes::Shared(self.end.clone(), start..end))
    }
}

/// A file that's mapped into memory.
struct Map {
    start: *mut c_void,
    len: usize,
    /// How often the bytes from each of these places on were given back, see [`Pages`].
    given_back: Mutex<HashMap<usize, usize>>,
    is_read_again: Arc<AtomicBool>,
}

// It's only ever read.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

impl Map {
    fn new(file: &File, is_read_again: Arc<AtomicBool>) -> io::Result<Self> {
        let len = file.metadata()?.len() as usize;
        let start = unsafe { libc::mmap(null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, file.as_raw_fd(), 0) };
        if start == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(Map { start, len, given_back: Mutex::default(), is_read_again }) }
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

impl AsRef<[u8]> for Map {
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.start.cast(), self.len) }
    }
}

impl Drop for Map {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.start, self.len) };
    }
}

/// From how many bytes on somebody who has read them gives the pages back. Below that, telling the kernel takes about as long as what it saves. But tests should get there with small files
/// as well.
const LEAST_PAGES: usize = if cfg!(debug_assertions) { 4 << 10 } else { 128 << 10 };

/// How often the same bytes are given back. When statement after statement reads them, it's better if they stay.
const MOST_TIMES: usize = 2;

/// A part of a file that's mapped. Whoever has read it last gives its pages back, so that all threads do that at the same time. Otherwise, a single one has to do it for the whole
/// file at the end, and nobody can go on before that. See `docs/research/20261228-reading-files.md`.
///
/// That's only about this process: the page cache still has them. So if somebody reads them again, they are mapped again, and nothing can go wrong.
struct Pages {
    map: Arc<Map>,
    range: Range<usize>,
    /// Many only ask whether it's there.
    is_read: AtomicBool,
}

impl AsRef<[u8]> for Pages {
    fn as_ref(&self) -> &[u8] {
        if !self.is_read.load(Relaxed) {
            self.is_read.store(true, Relaxed);
        }
        (*self.map).as_ref()
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // Elsewhere, this also says that the page cache doesn't have to keep them.
        if !cfg!(target_os = "linux") || !*self.is_read.get_mut() || self.map.is_read_again.load(Relaxed) {
            return;
        }
        let mut all = self.map.given_back.lock().unwrap();
        let times = all.entry(self.range.start).or_default();
        *times += 1;
        let is_enough = *times > MOST_TIMES;
        drop(all);
        if !is_enough {
            // The first and the last page can also belong to somebody else.
            let (start, end) = (self.range.start.next_multiple_of(page_size()), self.range.end / page_size() * page_size());
            unsafe { libc::madvise(self.map.start.add(start), end.saturating_sub(start), libc::MADV_DONTNEED) };
        }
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
    /// Only once somebody needs its data. `None` for empty files, which can't be mapped.
    map: OnceLock<Option<Arc<Map>>>,
    /// Whether another part of the same statement needs its data as well.
    is_read_again: Arc<AtomicBool>,
}

impl LocalFile {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let name = path.as_ref().display().to_string();
        match File::open(path) {
            Ok(file) => Ok(LocalFile { name, file: Arc::new(file), map: OnceLock::new(), is_read_again: Arc::default() }),
            Err(source) => Err(Error::Io { name, source }),
        }
    }
}

fn end_of(file: &File, len: usize) -> io::Result<End> {
    let metadata = file.metadata()?;
    // Others say that they're empty.
    if !metadata.is_file() {
        return Err(io::Error::other("this isn't a normal file. A pipe can only be read if the query has its whole name"));
    }
    let size = metadata.len();
    let mut bytes = vec![0; size.min(len as u64) as usize];
    let start = size - bytes.len() as u64;
    file.read_exact_at(&mut bytes, start)?;
    Ok(End { size, bytes: bytes.into() })
}

impl Storage for LocalFile {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn will_be_read_again(&self, again: bool) {
        self.is_read_again.store(again, Relaxed);
    }

    fn version(&self) -> Vec<u8> {
        self.file.metadata().map_or(vec![], |file| [file.len(), file.mtime() as u64, file.mtime_nsec() as u64].map(u64::to_le_bytes).concat())
    }

    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let file = self.file.clone();
        in_background(move || {
            end_of(&file, len)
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

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<FileBytes> {
        let map = self.map.get_or_init(|| Map::new(&self.file, self.is_read_again.clone()).ok().map(Arc::new)).as_ref()?;
        let range = range.start as usize..range.end as usize;
        // The rest of the last page is readable, and full of zeros.
        let fits = range.end + padding <= map.len.next_multiple_of(page_size());
        (fits && map.is_resident(&range)).then(|| {
            let bytes: Arc<dyn AsRef<[u8]> + Send + Sync> = if range.len() < LEAST_PAGES { map.clone() } else { Arc::new(Pages { map: map.clone(), range: range.clone(), is_read: AtomicBool::new(false) }) };
            FileBytes::Shared(bytes, range)
        })
    }
}

thread_local! {
    static MAY_WAIT: Cell<bool> = const { Cell::new(false) };
}

/// Meanwhile, this thread waits for the disk itself, instead of handing that over to another one. So reading from a [`LocalFile`] is done right away.
pub fn may_wait<T>(run: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            MAY_WAIT.set(false);
        }
    }
    MAY_WAIT.set(true);
    let _reset = Reset;
    run()
}

/// Runs a function that may have to wait for the disk.
pub fn in_background<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> BoxFuture<T> {
    if MAY_WAIT.get() {
        return Box::pin(ready(f()));
    }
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
    /// Of the pages of a map, how many this process has at the moment.
    #[cfg(target_os = "linux")]
    fn mapped_pages(map: &Map) -> usize {
        let start = format!("{:x}-", map.start.addr());
        let all = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let resident = all.lines().skip_while(|line| !line.starts_with(&start)).find_map(|line| line.strip_prefix("Rss:")).unwrap();
        resident.trim().strip_suffix(" kB").unwrap().parse::<usize>().unwrap() * 1024 / page_size()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn whoever_has_read_bytes_gives_their_pages_back() {
        // With each page, the kernel can map others next to it: up to 2 MB, if the page cache has these in one piece. Each part has far more than that.
        const PART: usize = 8 << 20;
        let path = Path::new("/var/tmp").join(format!("pages-test-{}", std::process::id()));
        let page = page_size();
        let bytes: Vec<u8> = (0..4 * PART).map(|i| (i / 1000) as u8).collect();
        std::fs::write(&path, &bytes).unwrap();
        let file = LocalFile::open(&path).unwrap();
        let sum = |bytes: &[u8]| bytes.iter().map(|byte| *byte as usize).sum::<usize>();
        // The second one starts in the middle of the last page of the first one, and the last one is too short.
        let ranges = [10..PART + 100, PART + 100..3 * PART, 3 * PART..3 * PART + 1000];
        let [first, second, short] = ranges.clone().map(|range| file.cached(range.start as u64..range.end as u64, 0).unwrap());
        let map = file.map.get().unwrap().as_ref().unwrap();
        for (read, range) in [&first, &second, &short].into_iter().zip(&ranges) {
            assert_eq!(sum(read), sum(&bytes[range.clone()]));
        }
        let all = mapped_pages(map);
        assert!(all > 3 * PART / page, "{all} pages");

        // Somebody else still needs them.
        let FileBytes::Shared(other, _) = &first else { panic!("it's mapped") };
        let other = other.clone();
        drop(first);
        assert_eq!(mapped_pages(map), all);
        drop(other);
        let left = mapped_pages(map);
        assert!(left < all - PART / page / 2, "{left} of {all} pages");
        assert_eq!(sum(&second), sum(&bytes[ranges[1].clone()]));
        drop(second);
        let left = mapped_pages(map);
        assert!((1..PART / page / 2).contains(&left), "{left} pages");
        assert_eq!(sum(&short), sum(&bytes[ranges[2].clone()]));
        // Asking whether they're there doesn't change anything.
        drop(file.cached(0..3 * PART as u64, 0));
        assert_eq!(mapped_pages(map), left);
        file.will_be_read_again(true);
        assert_eq!(sum(&file.cached(0..bytes.len() as u64, 0).unwrap()), sum(&bytes));
        assert_eq!(mapped_pages(map), bytes.len() / page);
        file.will_be_read_again(false);
        for times in 1..4 {
            assert_eq!(sum(&file.cached(0..bytes.len() as u64, 0).unwrap()), sum(&bytes));
            // Somebody who reads them again and again keeps them.
            assert_eq!(mapped_pages(map) == bytes.len() / page, times > MOST_TIMES, "after reading them {times} times");
        }
        std::fs::remove_file(path).unwrap();
    }
}
