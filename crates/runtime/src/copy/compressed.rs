//! Compresses lines before they are written.
//!
//! A file is cut into parts that are compressed on their own, by whichever thread is free. That costs hardly any space if they are large enough. For gzip, all of them
//! together are still a single stream, because some old programs only read the first one. For zstd, each is a frame of its own, so that readers can also share the work.

use super::{Copy, in_order::Consumer, jobs::Done};
use crate::{Result, compress::{deflate::{self, Checksum}, zstd}, limit::Reservation};
use compiler::Compression;

/// Some lines of a file.
pub struct Part {
    pub file: usize,
    pub lines: Vec<u8>,
}

/// The same after compressing.
pub struct Compressed<'a> {
    file: usize,
    bytes: Vec<u8>,
    checksum: Checksum,
    _reservation: Reservation<'a>,
}

/// What has been written so far.
pub struct CompressedFiles<'a> {
    copy: &'a Copy<'a>,
    /// For gzip: what comes at the end of each file.
    checksums: Vec<Option<Checksum>>,
}

pub fn compress<'a>(copy: &'a Copy<'a>, Part { file, lines }: Part) -> Done<CompressedFiles<'a>> {
    let (mut bytes, mut checksum) = (vec![], Checksum::default());
    match copy.to.compression {
        Compression::Gzip => {
            checksum = Checksum::of(&lines);
            deflate::compress(&lines, &mut bytes);
        }
        Compression::Zstd => zstd::compress(&lines, &mut bytes),
        Compression::None | Compression::Snappy => unreachable!("lines are written as they are then"),
    }
    let size = bytes.capacity();
    Ok((Compressed { file, bytes, checksum, _reservation: copy.memory.reserve(size)? }, size))
}

impl<'a> CompressedFiles<'a> {
    pub fn new(copy: &'a Copy<'a>) -> Self {
        CompressedFiles { copy, checksums: vec![] }
    }

    /// Writes the end of all files.
    pub fn finish(self) -> Result<()> {
        for (number, checksum) in self.checksums.into_iter().enumerate() {
            if let Some(Checksum { value, size }) = checksum {
                self.copy.write(number, &deflate::end(value, size))?;
            }
        }
        Ok(())
    }
}

impl<'a> Consumer for CompressedFiles<'a> {
    type Item = Compressed<'a>;

    fn take(&mut self, parts: Vec<Compressed<'a>>) -> Result<()> {
        for Compressed { file, bytes, checksum, .. } in parts {
            if self.copy.to.compression == Compression::Gzip {
                if self.checksums.len() <= file {
                    self.checksums.resize(file + 1, None);
                }
                if self.checksums[file].is_none() {
                    self.copy.write(file, &deflate::START)?;
                }
                self.checksums[file] = Some(self.checksums[file].unwrap_or_default().then(checksum));
            }
            self.copy.write(file, &bytes)?;
        }
        Ok(())
    }
}
