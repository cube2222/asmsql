//! Finds the blocks of a page. Everything here follows [RFC 8878](https://datatracker.ietf.org/doc/html/rfc8878).

use super::BROKEN;
use crate::broken::{broken, require};

pub struct Block<'a> {
    pub kind: BlockKind,
    /// What's in the page. That's a single byte if it's repeated.
    pub data: &'a [u8],
    /// The size of the output, unless it's compressed.
    pub len: usize,
    /// Whether nothing before it matters anymore.
    pub is_first: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BlockKind {
    Stored,
    Repeated,
    Compressed,
}

/// The blocks of all frames. There's usually one frame, and most blocks have 128 KB.
#[derive(Clone)]
pub struct Blocks<'a> {
    /// What comes after the last block.
    rest: &'a [u8],
    is_in_frame: bool,
    has_checksum: bool,
}

impl<'a> Blocks<'a> {
    pub fn new(page: &'a [u8]) -> Self {
        Blocks { rest: page, is_in_frame: false, has_checksum: false }
    }

    /// Those of a single frame, given what comes after its header, or after some of its blocks.
    pub fn in_frame(rest: &'a [u8]) -> Self {
        Blocks { rest, is_in_frame: true, has_checksum: false }
    }

    /// How many bytes the next block has with its header, and whether it's the last one of the frame. The block itself doesn't have to be there. `None` if its header isn't.
    pub fn len_of_next(rest: &[u8]) -> Option<(usize, bool)> {
        let header = number(rest.get(..3)?);
        let len = if header >> 1 & 3 == 1 { 1 } else { header >> 3 };
        Some((3 + len, header & 1 == 1))
    }

    /// How many bytes the next blocks have, up to this many of them, as far as they are there. Also whether that's all of the frame.
    pub fn complete(&self, most: usize) -> (usize, bool) {
        let mut all = 0;
        for _ in 0..most {
            let Some((len, is_last)) = Blocks::len_of_next(&self.rest[all..]).filter(|(len, _)| all + len <= self.rest.len()) else { break };
            all += len;
            if is_last {
                return (all, true);
            }
        }
        (all, false)
    }

    fn take(&mut self, len: usize) -> &'a [u8] {
        let Some((taken, rest)) = self.rest.split_at_checked(len) else { broken(BROKEN) };
        self.rest = rest;
        taken
    }

    /// Goes to the first block of the next frame. Returns false if there is none.
    fn next_frame(&mut self) -> bool {
        loop {
            if self.rest.is_empty() {
                return false;
            }
            let magic = number(self.take(4));
            if magic == 0xfd2f_b528 {
                break;
            }
            require(magic >> 4 == 0x0184_d2a5, BROKEN);
            // Something for other programs.
            let len = number(self.take(4));
            self.take(len);
        }
        let descriptor = self.take(1)[0];
        self.has_checksum = descriptor >> 2 & 1 == 1;
        require(descriptor & 3 == 0, "the data in zstd needs a dictionary");
        // The size of the window, and of the output. We know the latter already, and all of it stays in memory.
        let has_window = descriptor >> 5 & 1 == 0;
        let size_len = match descriptor >> 6 {
            0 => !has_window as usize,
            code => 1 << code,
        };
        self.take(has_window as usize + size_len);
        self.is_in_frame = true;
        true
    }
}

impl<'a> Iterator for Blocks<'a> {
    type Item = Block<'a>;

    fn next(&mut self) -> Option<Block<'a>> {
        let is_first = !self.is_in_frame;
        // If a page ends within a frame, that's noticed because output is missing.
        if is_first && !self.next_frame() || self.rest.is_empty() {
            return None;
        }
        let header = number(self.take(3));
        let len = header >> 3;
        let kind = match header >> 1 & 3 {
            0 => BlockKind::Stored,
            1 => BlockKind::Repeated,
            2 => BlockKind::Compressed,
            _ => broken(BROKEN),
        };
        let data = self.take(if kind == BlockKind::Repeated { 1 } else { len });
        if header & 1 == 1 {
            self.is_in_frame = false;
            // Nobody else checks it either, because Parquet has checksums of its own.
            self.take(if self.has_checksum { 4 } else { 0 });
        }
        Some(Block { kind, data, len, is_first })
    }
}

/// What a frame starts with.
pub enum FrameHeader {
    Frame { len: usize, window: u64, has_checksum: bool },
    /// Something for other programs. That's the length of all of it.
    Skipped { len: usize },
}

impl FrameHeader {
    /// `None` if it isn't complete.
    pub fn read(bytes: &[u8]) -> Option<FrameHeader> {
        let magic = number(bytes.get(..4)?);
        if magic >> 4 == 0x0184_d2a5 {
            return Some(FrameHeader::Skipped { len: 8 + number(bytes.get(4..8)?) });
        }
        require(magic == 0xfd2f_b528, BROKEN);
        let descriptor = *bytes.get(4)?;
        require(descriptor & 3 == 0, "the data in zstd needs a dictionary");
        let has_window = descriptor >> 5 & 1 == 0;
        let size_len = match descriptor >> 6 {
            0 => !has_window as usize,
            code => 1 << code,
        };
        let len = 5 + has_window as usize + size_len;
        let bytes = bytes.get(..len)?;
        let window = if has_window {
            let base = 1u64 << (10 + (bytes[5] >> 3));
            base + base / 8 * (bytes[5] & 7) as u64
        } else {
            // All of the output, and its size.
            number(&bytes[5..]) as u64 + if size_len == 2 { 256 } else { 0 }
        };
        Some(FrameHeader::Frame { len, window, has_checksum: descriptor >> 2 & 1 == 1 })
    }
}

/// How the literals of a compressed block are stored.
pub enum Literals<'a> {
    Stored(&'a [u8]),
    Repeated(u8, usize),
    /// With Huffman codes, in one or four streams.
    Coded { data: &'a [u8], len: usize, has_codes: bool, has_four: bool },
}

/// Splits a compressed block into its literals and its sequences.
pub fn literals(data: &[u8]) -> (Literals<'_>, &[u8]) {
    let header = data[..data.len().min(5)].iter().rev().fold(0, |all, byte| all << 8 | *byte as usize);
    let format = header >> 2 & 3;
    match header & 3 {
        kind @ 0..2 => {
            let (size, len) = match format {
                0 | 2 => (1, header >> 3 & 0x1f),
                1 => (2, header >> 4 & 0xfff),
                _ => (3, header >> 4 & 0xf_ffff),
            };
            let (literals, rest) = split(data, size, if kind == 0 { len } else { 1 });
            (if kind == 0 { Literals::Stored(literals) } else { Literals::Repeated(literals[0], len) }, rest)
        }
        kind => {
            // Both lengths have as many bits.
            let (size, bits) = [(3, 10), (3, 10), (4, 14), (5, 18)][format];
            let mask = (1 << bits) - 1;
            let (literals, rest) = split(data, size, header >> (4 + bits) & mask);
            (Literals::Coded { data: literals, len: header >> 4 & mask, has_codes: kind == 2, has_four: format > 0 }, rest)
        }
    }
}

/// Skips the start, and then splits what's left after some bytes.
fn split(data: &[u8], start: usize, len: usize) -> (&[u8], &[u8]) {
    data.get(start..).and_then(|rest| rest.split_at_checked(len)).unwrap_or_else(|| broken(BROKEN))
}

/// How many sequences a block has, and what comes after that.
pub fn sequence_count(data: &[u8]) -> (usize, &[u8]) {
    match *data {
        [255, low, high, ref rest @ ..] => (0x7f00 + number(&[low, high]), rest),
        [high @ 128..=254, low, ref rest @ ..] => ((high as usize - 128) << 8 | low as usize, rest),
        [count @ ..128, ref rest @ ..] => (count as usize, rest),
        _ => broken(BROKEN),
    }
}

/// The lowest byte comes first.
fn number(bytes: &[u8]) -> usize {
    bytes.iter().rev().fold(0, |all, byte| all << 8 | *byte as usize)
}
