//! A file for what a query has to write. It has no name, so nobody else can open it, and it's gone once the query is done, even if the process is killed.

use std::{
    fs::{File, OpenOptions},
    io::{self, IoSlice},
    ops::Range,
    os::{fd::AsRawFd, unix::fs::{FileExt, OpenOptionsExt}},
    path::{Path, PathBuf},
    sync::Arc,
};

/// Something that has room for queries.
pub trait Place: Send + Sync {
    /// For error messages.
    fn name(&self) -> String;

    /// A disk for a part of a query. Everything on it is gone once nobody has it anymore.
    fn open(&self) -> io::Result<Arc<dyn Disk>>;
}

/// Where blocks are written. All of this waits for the disk.
pub trait Disk: Send + Sync {
    /// Writes these after each other.
    fn write(&self, at: u64, parts: &[&[u8]]) -> io::Result<()>;

    fn read(&self, at: u64, bytes: &mut [u8]) -> io::Result<()>;

    /// Nobody needs what's there anymore. Something else may be written there again later.
    fn free(&self, range: Range<u64>);
}

/// A folder where each of them gets a file.
pub struct Folder(pub PathBuf);

impl Place for Folder {
    fn name(&self) -> String {
        self.0.display().to_string()
    }

    fn open(&self) -> io::Result<Arc<dyn Disk>> {
        Ok(Arc::new(Unnamed(unnamed(&self.0)?)))
    }
}

/// The most parts that one call can write.
const MOST_PARTS: usize = 1024;

/// Only the owner may read and write it, although nobody can find it.
const MODE: u32 = 0o600;

#[cfg(target_os = "linux")]
fn unnamed(folder: &Path) -> io::Result<File> {
    let file = OpenOptions::new().read(true).write(true).mode(MODE).custom_flags(libc::O_TMPFILE | libc::O_EXCL).open(folder);
    // Not every file system has that.
    if file.as_ref().is_err_and(|error| matches!(error.raw_os_error(), Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL))) { deleted(folder) } else { file }
}

#[cfg(not(target_os = "linux"))]
fn unnamed(folder: &Path) -> io::Result<File> {
    deleted(folder)
}

/// A file that has lost its name right after it got one.
fn deleted(folder: &Path) -> io::Result<File> {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let path = folder.join(format!(".asmsql-{}-{}", std::process::id(), NEXT.fetch_add(1, Relaxed)));
    let file = OpenOptions::new().read(true).write(true).create_new(true).mode(MODE).open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

struct Unnamed(File);

impl Disk for Unnamed {
    /// All with one call, because each one locks the file.
    fn write(&self, mut at: u64, parts: &[&[u8]]) -> io::Result<()> {
        let mut all: Vec<IoSlice> = parts.iter().map(|part| IoSlice::new(part)).collect();
        let mut left = &mut all[..];
        // Empty ones at the start are left out.
        IoSlice::advance_slices(&mut left, 0);
        while !left.is_empty() {
            // It's the same as an `iovec`.
            let written = unsafe { libc::pwritev(self.0.as_raw_fd(), left.as_ptr().cast(), left.len().min(MOST_PARTS) as i32, at as i64) };
            match usize::try_from(written) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(written) => {
                    IoSlice::advance_slices(&mut left, written);
                    at += written as u64;
                }
                Err(_) => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    fn read(&self, at: u64, bytes: &mut [u8]) -> io::Result<()> {
        self.0.read_exact_at(bytes, at)
    }

    /// Not every file system can do that. Then the space is only free once the file is gone.
    fn free(&self, range: Range<u64>) {
        punch_hole(&self.0, range);
    }
}

#[cfg(target_os = "linux")]
fn punch_hole(file: &File, range: Range<u64>) {
    let how = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
    unsafe { libc::fallocate(file.as_raw_fd(), how, range.start as i64, (range.end - range.start) as i64) };
}

/// Both ends have to be a multiple of 4,096.
#[cfg(target_os = "macos")]
fn punch_hole(file: &File, range: Range<u64>) {
    let hole = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: range.start as i64, fp_length: (range.end - range.start) as i64 };
    unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &raw const hole) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    /// Nobody sees a file, only the owner could read it, and its space is given back for each part.
    #[test]
    fn files_have_no_name() {
        let folder = std::env::temp_dir().join(format!("asmsql-spill-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for open in [unnamed, deleted] {
            let file = open(&folder).unwrap();
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
            assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o600);
            let disk = Unnamed(file);
            let bytes = vec![7; 1 << 20];
            disk.write(0, &[&[], &bytes, &[], &bytes, &bytes[..5]]).unwrap();
            let on_disk = || disk.0.metadata().unwrap().blocks() * 512;
            assert!(on_disk() >= 2 << 20);
            disk.free(4096..2 << 20);
            assert!(on_disk() <= 64 << 10, "{} bytes are left", on_disk());
            let mut end = [0; 5];
            disk.read(2 << 20, &mut end).unwrap();
            assert_eq!(end, [7; 5]);
        }
        assert!(unnamed(&folder.join("nothing")).is_err());
        std::fs::remove_dir(&folder).unwrap();
    }
}
