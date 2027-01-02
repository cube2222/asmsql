//! Files that appear all at once.
//!
//! While they are written, they have another name in the same folder. They only get their own at the end, so nobody ever sees half of one, and those that were there before stay
//! as they are until then. If something fails, the unfinished ones are removed.
//!
//! A new file that replaces another one has to be on the disk before it gets the name. Usually, the system writes it at some time in the next seconds, and then a power failure could leave the
//! name with a file that's empty. Without an old one, there's nothing to lose, and waiting for the disk would make many small files much slower.

use super::{Files, partitions::Partitions};
use crate::{Error, Result};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    hash::{BuildHasher, RandomState},
    io::{self, Seek, Write},
    os::{fd::AsFd, unix::ffi::OsStrExt},
    path::{Path, PathBuf},
    sync::Mutex,
};

/// What a statement writes: a file, or a folder with a file for each partition. All files have a number. A single one has 0.
pub struct NewFiles {
    /// As it was written.
    name: String,
    kind: Kind,
    /// Without it, this is something that isn't a file, such as a pipe. It gets everything right away.
    places: Option<Places>,
    is_empty: bool,
}

enum Kind {
    File(File),
    Folder(Folder),
}

struct Places {
    unfinished: PathBuf,
    /// Without symbolic links, so that these stay.
    finished: PathBuf,
}

/// The files of a folder.
struct Folder {
    ending: &'static str,
    /// By their numbers.
    files: Vec<Option<InFolder>>,
    /// How many are open, and how many writes there were.
    open: usize,
    writes: usize,
}

struct InFolder {
    path: PathBuf,
    /// With the number of the last write, if it's open.
    file: Option<(File, usize)>,
}

/// A process can only have so many open files. If there are more partitions, those that weren't used for the longest time are closed.
const MOST_OPEN: usize = 256;

/// Those that this process is writing.
static UNFINISHED: Mutex<Vec<PathBuf>> = Mutex::new(vec![]);

/// Removes everything that isn't finished, for when the process ends right away.
pub fn remove_unfinished() {
    for path in UNFINISHED.lock().unwrap().drain(..) {
        // Other threads may still add files to a folder.
        for _ in 0..10 {
            remove(&path);
            if !path.exists() {
                break;
            }
        }
    }
}

fn remove(path: &Path) {
    let _ = if path.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
}

impl Places {
    /// Creates something with another name in this folder. If that fails, there are no places, because dropping them would remove what somebody else has there.
    fn create<T>(finished: PathBuf, folder: &Path, create: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<(T, Places)> {
        // Every `RandomState` has different keys. The number of the process wouldn't be enough, because several containers can have the same ones, and write to the same disk.
        let unfinished = folder.join(format!(".asmsql-{:016x}.unfinished", RandomState::new().hash_one(())));
        // Whoever removes all of them waits until this one is among them.
        let mut all = UNFINISHED.lock().unwrap();
        let created = create(&unfinished)?;
        all.push(unfinished.clone());
        Ok((created, Places { unfinished, finished }))
    }
}

impl Drop for Places {
    /// Once it's finished, there's nothing with this name anymore.
    fn drop(&mut self) {
        remove(&self.unfinished);
        UNFINISHED.lock().unwrap().retain(|path| *path != self.unfinished);
    }
}

/// The folder that something is in.
fn parent(path: &Path) -> &Path {
    path.parent().filter(|folder| !folder.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

/// What's there already, if anything is.
fn before(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::metadata(path) {
        Ok(before) => Ok(Some(before)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

impl NewFiles {
    /// Fails right away if it couldn't be written at the end.
    pub fn file(name: &str) -> Result<NewFiles> {
        let opened = NewFiles::open(Path::new(name)).map_err(|source| Error::Io { name: name.into(), source });
        opened.map(|(file, places)| NewFiles { name: name.into(), kind: Kind::File(file), places, is_empty: true })
    }

    /// The same for a folder, whose files have this ending. It has to be empty, unless it `overwrites`.
    pub fn folder(name: &str, ending: &'static str, overwrites: bool) -> Result<NewFiles> {
        let error = |source| Error::Io { name: name.into(), source };
        let path = Path::new(name);
        let ((), places) = match before(path).map_err(error)? {
            Some(before) if !before.is_dir() => return Err(error(io::ErrorKind::NotADirectory.into())),
            Some(_) => {
                if !overwrites && fs::read_dir(path).map_err(error)?.next().is_some() {
                    return Err(Error::NotEmpty(name.into()));
                }
                let finished = fs::canonicalize(path).map_err(error)?;
                // It can be on a disk of its own, and then nothing could be moved there.
                Places::create(finished.clone(), &finished, |place| fs::create_dir(place))
            }
            None => Places::create(path.into(), parent(path), |place| fs::create_dir(place)),
        }.map_err(error)?;
        Ok(NewFiles { name: name.into(), kind: Kind::Folder(Folder::new(ending)), places: Some(places), is_empty: true })
    }

    fn open(path: &Path) -> io::Result<(File, Option<Places>)> {
        // The output of the process may be a file that has something in it already, and whoever writes there next has to go on after this.
        for (of_process, output) in [("/dev/stdout", io::stdout().as_fd().try_clone_to_owned()), ("/dev/stderr", io::stderr().as_fd().try_clone_to_owned())] {
            if path == Path::new(of_process) {
                return Ok((output?.into(), None));
            }
        }
        let before = before(path)?;
        if before.as_ref().is_some_and(|before| before.is_dir()) {
            return Err(io::ErrorKind::IsADirectory.into());
        }
        if before.is_some() {
            // Replacing it only needs the right to change the folder, but nobody would expect that to work for a file that nobody may write.
            let file = OpenOptions::new().write(true).open(path)?;
            if !file.metadata()?.is_file() {
                return Ok((file, None));
            }
        }
        let finished = if before.is_some() { fs::canonicalize(path)? } else { path.into() };
        let folder = parent(&finished).to_path_buf();
        let (file, places) = Places::create(finished, &folder, |place| OpenOptions::new().write(true).create_new(true).open(place))?;
        if let Some(before) = before {
            file.set_permissions(before.permissions())?;
        }
        Ok((file, Some(places)))
    }

    fn error(&self, source: io::Error) -> Error {
        Error::Io { name: self.name.clone(), source }
    }

}

impl Files for NewFiles {
    fn write(&mut self, number: usize, bytes: &[u8], partitions: &Partitions) -> Result<()> {
        self.is_empty &= bytes.is_empty();
        let written = match &mut self.kind {
            Kind::File(file) => file.write_all(bytes),
            Kind::Folder(folder) => folder.file(number, &self.places.as_ref().expect("a folder has a place").unfinished, partitions).and_then(|mut file| file.write_all(bytes)),
        };
        written.map_err(|source| self.error(source))
    }

    fn needed(&self) -> usize {
        0
    }

    fn can_start_again(&self) -> bool {
        self.places.is_some()
    }

    fn start_again(&mut self) -> Result<()> {
        if self.is_empty {
            return Ok(());
        }
        self.is_empty = true;
        let places = self.places.as_ref().expect("something has to make sure of that before it's written");
        let again = match &mut self.kind {
            Kind::File(file) => file.set_len(0).and_then(|()| file.rewind()),
            Kind::Folder(folder) => {
                *folder = Folder::new(folder.ending);
                fs::remove_dir_all(&places.unfinished).and_then(|()| fs::create_dir(&places.unfinished))
            }
        };
        again.map_err(|source| self.error(source))
    }

    fn finish(self: Box<Self>) -> Result<()> {
        let Some(Places { unfinished, finished }) = &self.places else { return Ok(()) };
        // If a folder was there before, the new files are in there already, and only have to be moved.
        let is_inside = matches!(self.kind, Kind::Folder(_)) && unfinished.parent() == Some(finished);
        let moved = if is_inside { move_all(unfinished, finished) } else { move_one(unfinished, finished).and_then(|replaces| if replaces { wait_for_disk(parent(finished)) } else { Ok(()) }) };
        moved.map_err(|source| self.error(source))
    }
}

/// Moves everything in a folder to another one. Folders that are there already get what's new.
fn move_all(from: &Path, to: &Path) -> io::Result<()> {
    let mut replaces_any = false;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (from, to) = (entry.path(), to.join(entry.file_name()));
        if entry.file_type()?.is_dir() && to.is_dir() { move_all(&from, &to)? } else { replaces_any |= move_one(&from, &to)? }
    }
    if replaces_any { wait_for_disk(to) } else { Ok(()) }
}

/// Gives something its name. Returns whether that replaces a file. Then the new one is on the disk already, but the name only once the [folder](wait_for_disk) is as well.
fn move_one(from: &Path, to: &Path) -> io::Result<bool> {
    let replaces = to.is_file();
    if replaces {
        wait_for_disk(from)?;
    }
    fs::rename(from, to)?;
    Ok(replaces)
}

/// Returns once all of a file is on the disk, or the names in a folder. On macOS, this also empties the cache of the disk itself.
fn wait_for_disk(path: &Path) -> io::Result<()> {
    // Nobody may read some files, but whoever has just written one can do that again.
    let opened = if path.is_dir() { File::open(path) } else { OpenOptions::new().append(true).open(path) };
    match opened?.sync_all() {
        // Some network drives can't do that.
        Err(error) if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EINVAL)) => Ok(()),
        result => result,
    }
}

impl Folder {
    fn new(ending: &'static str) -> Folder {
        Folder { ending, files: vec![], open: 0, writes: 0 }
    }

    fn file(&mut self, number: usize, root: &Path, partitions: &Partitions) -> io::Result<&File> {
        if self.files.len() <= number {
            self.files.resize_with(number + 1, || None);
        }
        self.writes += 1;
        if self.files[number].as_ref().is_none_or(|file| file.file.is_none()) {
            if self.open >= MOST_OPEN {
                self.close_some();
            }
            let file = match &self.files[number] {
                Some(InFolder { path, .. }) => OpenOptions::new().append(true).open(path)?,
                None => {
                    let folder = root.join(OsStr::from_bytes(&partitions.folder(number)));
                    fs::create_dir_all(&folder)?;
                    let (path, file) = self.new_file(&folder)?;
                    self.files[number] = Some(InFolder { path, file: None });
                    file
                }
            };
            self.files[number].as_mut().expect("it was there, or is new").file = Some((file, 0));
            self.open += 1;
        }
        let (file, last) = self.files[number].as_mut().and_then(|file| file.file.as_mut()).expect("it was opened");
        *last = self.writes;
        Ok(file)
    }

    /// Usually, that's `data_0`. But for some file systems, `a=x` and `a=X` are the same folder, so there can be another one already.
    fn new_file(&self, folder: &Path) -> io::Result<(PathBuf, File)> {
        let mut number = 0;
        loop {
            let path = folder.join(format!("data_{number}.{}", self.ending));
            match OpenOptions::new().append(true).create_new(true).open(&path) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
                file => return file.map(|file| (path, file)),
            }
        }
    }

    /// Closes half of the files, those that weren't used for the longest time.
    fn close_some(&mut self) {
        let mut last: Vec<usize> = self.files.iter().flatten().filter_map(|file| file.file.as_ref()).map(|(_, last)| *last).collect();
        last.sort_unstable();
        let middle = last[last.len() / 2];
        for file in self.files.iter_mut().flatten() {
            if file.file.as_ref().is_some_and(|(_, last)| *last < middle) {
                file.file = None;
                self.open -= 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another process may be writing something with the same name.
    #[test]
    fn what_others_write_stays() {
        let folder = std::env::temp_dir().join(format!("asmsql-places-{}", std::process::id()));
        fs::create_dir(&folder).unwrap();
        let mut place = PathBuf::new();
        let created = Places::create(folder.join("file"), &folder, |unfinished| {
            place = unfinished.into();
            fs::write(unfinished, "theirs")?;
            OpenOptions::new().write(true).create_new(true).open(unfinished)
        });
        assert_eq!(created.map(|_| ()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&place).unwrap(), "theirs");
        assert!(!UNFINISHED.lock().unwrap().contains(&place));
        // Our own is removed if nobody finishes it.
        let ((), places) = Places::create(folder.join("file"), &folder, |unfinished| fs::create_dir(unfinished)).unwrap();
        assert!(places.unfinished != place && places.unfinished.is_dir());
        let ours = places.unfinished.clone();
        drop(places);
        assert!(!ours.exists());
        fs::remove_dir_all(&folder).unwrap();
    }
}
