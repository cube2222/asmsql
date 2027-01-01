//! Opens files, many at the same time.
//!
//! Formats only have a single way to do that, as if every read took a while. For files on this machine, a few threads open one after the other, because handing each of them over would take longer
//! than waiting for the disk. The others are opened at the same time, and small ones are read as a whole right away, so that nobody has to ask for them again.

use crate::{
    Result,
    find::File,
    kept::KeptOf,
    storage::{BoxFuture, End, FileBytes, InMemory, LocalFile, Storage, WithEnd, in_background, may_wait},
};
use extension::{OpenFile, Opener};
use futures_util::FutureExt;
use std::{
    future::ready,
    io,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};
use tokio::{runtime::Handle, sync::mpsc::UnboundedReceiver, task::JoinSet};

/// How many bytes can be read after a file that's in memory. That's enough for all formats.
const SLACK: usize = 256;

/// Opens the files of a table.
#[derive(Clone)]
pub struct Opening {
    opener: Arc<dyn Opener>,
    room: Arc<Room>,
    /// Files that were opened before.
    kept: KeptOf,
}

/// How many bytes of small files, and of the ends of others, can still be kept in memory.
struct Room(AtomicUsize);

impl Room {
    fn take(&self, bytes: usize) -> bool {
        self.0.try_update(Relaxed, Relaxed, |left| left.checked_sub(bytes)).is_ok()
    }

    fn give_back(&self, bytes: usize) {
        self.0.fetch_add(bytes, Relaxed);
    }
}

impl Opening {
    /// `memory` is for files that aren't on this machine.
    pub fn new(opener: Arc<dyn Opener>, memory: usize, kept: KeptOf) -> Opening {
        Opening { opener, room: Arc::new(Room(AtomicUsize::new(memory))), kept }
    }

    /// How much of the memory nobody has taken.
    pub fn left(&self) -> usize {
        self.room.0.load(Relaxed)
    }

    pub async fn open(self, file: File) -> Result<OpenFile> {
        match file {
            File::Local(path) => in_background(move || may_wait(|| self.open_local(&path))).await,
            File::Remote(file) => self.open_remote(file).await,
        }
    }

    /// Only for threads that [may wait](may_wait).
    fn open_local(&self, path: &Path) -> Result<OpenFile> {
        let file = Arc::new(LocalFile::open(path)?);
        if !self.opener.knows_columns() {
            // Then it takes no time.
            return self.open_now(file);
        }
        if let Some(known) = self.kept.local(&file) {
            return Ok(known(file));
        }
        let opened = self.open_now(file.clone())?;
        // If the format needs the file itself for what it knows, keeping that would keep the file open.
        if Arc::strong_count(&file) == 2 {
            self.kept.add_local(&file, &opened);
        }
        Ok(opened)
    }

    fn open_now(&self, file: Arc<LocalFile>) -> Result<OpenFile> {
        let mut open = self.opener.clone().open(file);
        // Then nothing is left to wait for, unless the format does something else as well.
        Ok(open.as_mut().now_or_never().unwrap_or_else(|| Handle::current().block_on(open))?)
    }

    async fn open_remote(&self, file: Arc<dyn Storage>) -> Result<OpenFile> {
        if let Some((known, taken)) = self.kept.remote(&file).await
            && self.room.take(taken)
        {
            return Ok(known);
        }
        let reading = Arc::new(FirstRead { file: file.clone(), room: self.room.clone(), end: Arc::default() });
        let mut opened = self.opener.clone().open(reading.clone()).await?;
        if std::ptr::addr_eq(Arc::as_ptr(&opened.file), Arc::as_ptr(&reading)) {
            let taken;
            (opened.file, taken) = reading.after_opening(opened.again);
            self.kept.add_remote(&file, &opened, taken);
        }
        Ok(opened)
    }

    /// Opens all of them, with the results in their order.
    pub async fn open_all(&self, files: Vec<File>, threads: usize) -> Result<Vec<OpenFile>> {
        let mut opening = JoinSet::new();
        let (mut paths, mut opened) = (vec![], vec![]);
        for (number, file) in files.into_iter().enumerate() {
            match file {
                File::Local(path) => paths.push((number, path)),
                file => {
                    let open = self.clone().open(file);
                    opening.spawn(async move { Ok(vec![(number, open.await?)]) });
                }
            }
        }
        let next = OpenNext(Arc::new((paths, AtomicUsize::new(0))));
        for _ in 0..threads.min(next.0.0.len()) {
            let (own, next) = (self.clone(), next.0.clone());
            opening.spawn_blocking(move || {
                let (paths, next) = &*next;
                let paths = std::iter::from_fn(|| paths.get(next.fetch_add(1, Relaxed)));
                may_wait(|| paths.map(|(number, path)| Ok((*number, own.open_local(path)?))).collect())
            });
        }
        while let Some(files) = opening.join_next().await {
            let files: Result<Vec<(usize, OpenFile)>> = files.expect("opening doesn't panic");
            opened.extend(files?);
        }
        opened.sort_unstable_by_key(|(number, _)| *number);
        Ok(opened.into_iter().map(|(_, file)| file).collect())
    }

    /// The same while others are still being searched for, in any order.
    pub async fn open_found(&self, mut found: UnboundedReceiver<File>) -> Result<Vec<OpenFile>> {
        // Dropping this stops opening the others, if one fails.
        let mut opening = JoinSet::new();
        let mut files = vec![];
        while let Some(file) = found.recv().await {
            opening.spawn(self.clone().open(file));
            while let Some(file) = opening.try_join_next() {
                files.push(file.expect("opening doesn't panic")?);
            }
        }
        while let Some(file) = opening.join_next().await {
            files.push(file.expect("opening doesn't panic")?);
        }
        Ok(files)
    }
}

/// If nobody waits for the files anymore, no thread opens another one.
struct OpenNext(Arc<(Vec<(usize, PathBuf)>, AtomicUsize)>);

impl Drop for OpenNext {
    fn drop(&mut self) {
        self.0.1.store(self.0.0.len(), Relaxed);
    }
}

/// A file while it's opened. If every read takes a while, it reads more of its end than the format asks for, as far as there's room.
struct FirstRead {
    file: Arc<dyn Storage>,
    room: Arc<Room>,
    end: Arc<Mutex<Option<ReadEnd>>>,
}

/// The end of a file that was read already.
#[derive(Clone)]
struct ReadEnd {
    size: u64,
    bytes: Arc<Vec<u8>>,
    /// How much of the room was taken for it.
    taken: usize,
}

impl ReadEnd {
    fn is_whole(&self) -> bool {
        self.bytes.len() as u64 == self.size
    }

    fn last(&self, len: usize) -> End {
        let all = self.bytes.len();
        End { size: self.size, bytes: FileBytes::Shared(self.bytes.clone(), all.saturating_sub(len)..all) }
    }
}

impl FirstRead {
    /// The file with what's worth keeping of its end, and how much memory that takes.
    fn after_opening(&self, again: Option<u64>) -> (Arc<dyn Storage>, usize) {
        let Some(end) = self.end.lock().unwrap().take() else { return (self.file.clone(), 0) };
        self.room.give_back(end.taken);
        if end.is_whole() && end.taken > 0 && self.room.take(end.bytes.len()) {
            let len = end.bytes.len();
            return (Arc::new(InMemory::new(self.file.name(), Arc::unwrap_or_clone(end.bytes), SLACK)), len);
        }
        // That saves another request later.
        let start = end.size - end.bytes.len() as u64;
        let kept = again.filter(|again| self.file.is_remote() && *again >= start).map(|again| (again, end.bytes[(again - start) as usize..].to_vec()));
        match kept.filter(|(_, bytes)| self.room.take(bytes.len())) {
            Some((start, bytes)) => {
                let len = bytes.len();
                (Arc::new(WithEnd { storage: self.file.clone(), start, end: Arc::new(bytes) }), len)
            }
            None => (self.file.clone(), 0),
        }
    }
}

impl Storage for FirstRead {
    fn name(&self) -> String {
        self.file.name()
    }

    fn is_remote(&self) -> bool {
        self.file.is_remote()
    }

    fn is_repeatable(&self) -> bool {
        self.file.is_repeatable()
    }

    fn before(&self) -> (usize, u64) {
        self.file.before()
    }

    fn held(&self) -> usize {
        self.file.held()
    }

    fn version(&self) -> Vec<u8> {
        self.file.version()
    }

    fn size(&self) -> BoxFuture<io::Result<u64>> {
        self.file.size()
    }
    fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
        let known = self.end.lock().unwrap().clone();
        if let Some(end) = known.as_ref().filter(|end| end.is_whole() || end.bytes.len() >= len) {
            return Box::pin(ready(Ok(end.last(len))));
        }
        let first = if known.is_none() { self.file.first_read() } else { 0 };
        let has_room = first > 0 && self.room.take(first);
        let taken = if has_room { first } else { known.map_or(0, |end| end.taken) };
        // There can't be more than that.
        let most = if has_room && self.file.is_read_at_once() { first } else if has_room { first.max(len) } else { len };
        let (read, end) = (self.file.read_end(most), self.end.clone());
        Box::pin(async move {
            let End { size, bytes } = read.await?;
            let found = ReadEnd { size, bytes: Arc::new(bytes.into_vec()), taken };
            let last = found.last(len);
            *end.lock().unwrap() = Some(found);
            Ok(last)
        })
    }

    fn read(&self, ranges: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
        self.file.read(ranges)
    }

    fn cached(&self, range: Range<u64>, padding: usize) -> Option<FileBytes> {
        self.file.cached(range, padding)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension::Table;

    /// A file where every read takes a while. It remembers how much of its end was asked for.
    struct Remote {
        bytes: Vec<u8>,
        first_read: usize,
        ends: Mutex<Vec<usize>>,
    }

    impl Storage for Remote {
        fn name(&self) -> String {
            "remote".into()
        }

        fn is_remote(&self) -> bool {
            true
        }

        fn first_read(&self) -> usize {
            self.first_read
        }

        fn read_end(&self, len: usize) -> BoxFuture<io::Result<End>> {
            self.ends.lock().unwrap().push(len);
            let end = End { size: self.bytes.len() as u64, bytes: self.bytes[self.bytes.len().saturating_sub(len)..].to_vec().into() };
            Box::pin(ready(Ok(end)))
        }

        fn read(&self, _: Vec<(Range<u64>, Vec<u8>)>) -> BoxFuture<io::Result<Vec<Vec<u8>>>> {
            unreachable!("nobody reads anything else")
        }
    }

    /// Reads this many bytes, one after the other, and needs the end again from some place on.
    struct Asking {
        lens: Vec<usize>,
        again: Option<u64>,
    }

    impl Opener for Asking {
        fn open(self: Arc<Self>, file: Arc<dyn Storage>) -> BoxFuture<extension::Result<OpenFile>> {
            Box::pin(async move {
                let mut size = 0;
                for len in &self.lens {
                    let end = file.read_end(*len).await.unwrap();
                    size = end.size;
                    assert_eq!(*end.bytes, bytes(size as usize)[size as usize - (*len).min(size as usize)..]);
                }
                Ok(OpenFile { file, size, content: Arc::new(()), again: self.again })
            })
        }

        fn knows_columns(&self) -> bool {
            true
        }

        fn table(self: Arc<Self>, _: Vec<OpenFile>, _: Option<Arc<dyn Table>>) -> BoxFuture<extension::Result<Arc<dyn Table>>> {
            unreachable!("nobody asks for it")
        }
    }

    fn bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// The ends that were read, how much memory is left, and whether these ranges are in memory.
    fn check(size: usize, first_read: usize, memory: usize, (lens, again): (&[usize], Option<u64>), expected: (&[usize], usize, &[(Range<u64>, bool)])) {
        let file = Arc::new(Remote { bytes: bytes(size), first_read, ends: Mutex::default() });
        let opening = Opening::new(Arc::new(Asking { lens: lens.to_vec(), again }), memory, KeptOf::nothing());
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let opened = runtime.block_on(opening.clone().open(File::Remote(file.clone()))).unwrap();
        let (ends, left, ranges) = expected;
        assert_eq!((&file.ends.lock().unwrap()[..], opening.left()), (ends, left));
        for (range, is_known) in ranges {
            let cached = opened.file.cached(range.clone(), 0);
            assert_eq!(cached.is_some(), *is_known, "{range:?}");
            assert!(cached.is_none_or(|cached| *cached == bytes(size)[range.start as usize..range.end as usize]));
        }
    }

    #[test]
    fn small_files_are_read_once() {
        check(500, 1000, 5000, (&[100, 300], Some(450)), (&[1000], 4500, &[(0..500, true), (17..20, true)]));
        // Unless there's no room for them. Then it's only what the format asks for, and what it needs again.
        check(500, 1000, 999, (&[100, 300], Some(450)), (&[100, 300], 949, &[(0..500, false), (449..500, false), (450..460, true)]));
        check(500, 1000, 40, (&[100], Some(450)), (&[100], 40, &[(450..460, false)]));
        // Or if it isn't worth it.
        check(500, 0, 5000, (&[100], None), (&[100], 5000, &[(450..460, false)]));
    }

    #[test]
    fn ends_of_large_files() {
        check(5000, 1000, 5000, (&[100, 900], Some(4800)), (&[1000], 4800, &[(0..10, false), (4790..4900, false), (4800..5000, true)]));
        // The end is longer than what was read at first.
        check(5000, 1000, 5000, (&[100, 1500], Some(3600)), (&[1000, 1500], 3600, &[(3500..3600, false), (3600..5000, true)]));
        // What's needed again starts before that, or there's nothing.
        check(5000, 1000, 5000, (&[100], Some(3000)), (&[1000], 5000, &[(4900..5000, false)]));
        check(5000, 1000, 5000, (&[100], None), (&[1000], 5000, &[(4900..5000, false)]));
        // If all of it was read, it stays as long as there's room.
        check(5000, 1000, 6000, (&[100, 5000], None), (&[1000, 5000], 1000, &[(0..5000, true)]));
        check(5000, 1000, 3000, (&[100, 5000], None), (&[1000, 5000], 3000, &[(0..5000, false)]));
    }

    /// Local and other files can be mixed, and stay in their order.
    #[test]
    fn all_files_in_their_order() {
        let folder = std::env::temp_dir().join(format!("opening-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let sizes = [10, 700, 0, 300, 20_000, 5];
        let file = |(number, size): (usize, &usize)| {
            if number % 3 == 1 {
                return File::Remote(Arc::new(Remote { bytes: bytes(*size), first_read: 0, ends: Mutex::default() }));
            }
            let path = folder.join(number.to_string());
            std::fs::write(&path, bytes(*size)).unwrap();
            File::Local(path)
        };
        let runtime = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        for threads in [1, 3, 20] {
            let opening = Opening::new(Arc::new(Asking { lens: vec![100, 1000], again: None }), 0, KeptOf::nothing());
            let opened = runtime.block_on(opening.open_all(sizes.iter().enumerate().map(file).collect(), threads)).unwrap();
            assert_eq!(opened.iter().map(|file| file.size as usize).collect::<Vec<_>>(), sizes);
        }
        // An error in one of them is one for all.
        let opening = Opening::new(Arc::new(Asking { lens: vec![1], again: None }), 0, KeptOf::nothing());
        let missing = File::Local(folder.join("missing"));
        assert!(matches!(runtime.block_on(opening.open_all(vec![File::Local(folder.join("0")), missing], 2)), Err(crate::Error::Io { .. })));
        std::fs::remove_dir_all(folder).unwrap();
    }
}
