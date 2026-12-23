//! Where the bytes of files come from.

use std::{fs::File, future::Future, io, ops::Range, os::unix::fs::FileExt, path::Path, pin::Pin, sync::Arc};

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
}

pub struct LocalFile {
    name: String,
    file: Arc<File>,
}

impl LocalFile {
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        Ok(LocalFile { name: path.display().to_string(), file: Arc::new(File::open(path)?) })
    }
}

/// Reading into reused buffers is faster than mapping the file, because of page faults. See
/// `research/20261223-execution-and-io.md`.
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
}
