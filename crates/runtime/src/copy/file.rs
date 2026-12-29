//! A file that appears all at once.
//!
//! While it's written, it has another name in the same folder. It only gets its own at the end, so nobody ever sees half of it, and one that was there before stays
//! as it is until then. If something fails, the unfinished one is removed.

use crate::{Error, Result};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Seek, Write},
    os::fd::AsFd,
    path::{Path, PathBuf},
    process,
    sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}},
};

pub struct NewFile {
    /// As it was written.
    name: String,
    file: File,
    /// `None` for things that aren't files, such as pipes. They get everything right away.
    places: Option<Places>,
    is_empty: bool,
}

struct Places {
    unfinished: PathBuf,
    /// Without symbolic links, so that these stay.
    finished: PathBuf,
}

/// Those that this process is writing.
static UNFINISHED: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);

/// Removes all files that aren't finished, for when the process ends right away.
pub fn remove_unfinished() {
    for path in UNFINISHED.lock().unwrap().drain(..) {
        let _ = fs::remove_file(path);
    }
}

impl NewFile {
    /// Fails right away if it couldn't be written at the end.
    pub fn create(name: &str) -> Result<NewFile> {
        NewFile::open(Path::new(name)).map(|(file, places)| NewFile { name: name.into(), file, places, is_empty: true }).map_err(|source| Error::Io { name: name.into(), source })
    }

    fn open(path: &Path) -> io::Result<(File, Option<Places>)> {
        // The output of the process may be a file that has something in it already, and whoever writes there next has to go on after this.
        for (of_process, output) in [("/dev/stdout", io::stdout().as_fd().try_clone_to_owned()), ("/dev/stderr", io::stderr().as_fd().try_clone_to_owned())] {
            if path == Path::new(of_process) {
                return Ok((output?.into(), None));
            }
        }
        let before = match fs::metadata(path) {
            Ok(before) if before.is_dir() => return Err(io::ErrorKind::IsADirectory.into()),
            Ok(before) => Some(before),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        if before.is_some() {
            // Replacing it only needs the right to change the folder, but nobody would expect that to work for a file that nobody may write.
            let file = OpenOptions::new().write(true).open(path)?;
            if !file.metadata()?.is_file() {
                return Ok((file, None));
            }
        }
        let finished = if before.is_some() { fs::canonicalize(path)? } else { path.into() };
        let folder = finished.parent().filter(|folder| !folder.as_os_str().is_empty()).unwrap_or(Path::new("."));
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let unfinished = folder.join(format!(".sqlasm-{}-{}.unfinished", process::id(), NEXT.fetch_add(1, Relaxed)));
        UNFINISHED.lock().unwrap().push(unfinished.clone());
        let places = Places { unfinished, finished };
        let file = OpenOptions::new().write(true).create_new(true).open(&places.unfinished)?;
        if let Some(before) = before {
            file.set_permissions(before.permissions())?;
        }
        Ok((file, Some(places)))
    }

    fn error(&self, source: io::Error) -> Error {
        Error::Io { name: self.name.clone(), source }
    }

    pub fn write(&mut self, bytes: &[u8]) -> Result<()> {
        self.is_empty &= bytes.is_empty();
        self.file.write_all(bytes).map_err(|source| self.error(source))
    }

    /// Whether what was written can be taken back.
    pub fn can_start_again(&self) -> bool {
        self.places.is_some()
    }

    /// Takes everything back.
    pub fn start_again(&mut self) -> Result<()> {
        if self.is_empty {
            return Ok(());
        }
        assert!(self.can_start_again(), "something has to make sure of that before it's written");
        self.is_empty = true;
        self.file.set_len(0).and_then(|()| self.file.rewind()).map_err(|source| self.error(source))
    }

    /// Now it's complete.
    pub fn finish(self) -> Result<()> {
        let Some(places) = &self.places else { return Ok(()) };
        fs::rename(&places.unfinished, &places.finished).map_err(|source| self.error(source))
    }
}

impl Drop for Places {
    /// Once it's finished, there's nothing with this name anymore.
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.unfinished);
        UNFINISHED.lock().unwrap().retain(|path| *path != self.unfinished);
    }
}
