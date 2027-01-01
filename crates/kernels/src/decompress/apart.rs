//! Decompresses a file with zstd in several threads, even if all of it is a single frame.
//!
//! ```text
//! Splitter        bytes of the file   →  groups of blocks, in their order
//! any thread      a group             →  literals and copies
//! Joiner          these, in order     →  output
//! Checker         the output          →  whether the checksums are right
//! ```
//!
//! Only the joiner needs everything that came before, and it has as little to do as possible. See [`Prepared`].

use super::{
    Input, Output, PADDING, TOO_SHORT,
    stream::{AT_ONCE, BLOCK, Checksum, FAR, next_frame},
};
pub use crate::zstd::{Decoder, Prepared};
use crate::zstd::{Around, Blocks, Earlier, SLACK};
use extension::require;

/// The most output of a group.
pub const MOST_IN_GROUP: usize = AT_ONCE * BLOCK;

/// Some blocks of a frame, and what it takes to decode them.
pub struct Group {
    bytes: Vec<u8>,
    earlier: Earlier,
    /// How far copies can go back, if it's the first group of its frame.
    window: Option<usize>,
    has_checksum: bool,
    /// Whether it's the last one of its frame.
    is_last: bool,
    checksum: Option<[u8; 4]>,
}

impl Group {
    pub fn prepare(&self, decoder: &mut Decoder, prepared: &mut Prepared) {
        let blocks = &self.bytes[..self.bytes.len() - PADDING];
        prepared.start(self.window.is_some());
        unsafe { decoder.prepare_all(Around { data: blocks, before: 0, after: 0 }, &self.earlier, prepared) };
    }

    /// How many bytes it takes.
    pub fn memory(&self) -> usize {
        self.bytes.capacity()
    }
}

/// Cuts a file into groups.
#[derive(Default)]
pub struct Splitter {
    pub(super) input: Input,
    /// How far copies can go back in the current frame, and whether it has a checksum.
    pub(super) frame: Option<(usize, bool)>,
    pub(super) is_new: bool,
    pub(super) earlier: Earlier,
}

impl Splitter {
    /// Adds the next bytes of the file.
    pub fn add(&mut self, bytes: &[u8], is_last: bool) {
        self.input.add([bytes, &[]], is_last);
    }

    /// The next group, or nothing if it needs more bytes for that. Once all of them are there, nothing means the end.
    pub fn next(&mut self) -> Option<Group> {
        let input = &mut self.input;
        if self.frame.is_none() {
            self.frame = Some(next_frame(input)?);
            (self.is_new, self.earlier) = (true, Earlier::default());
        }
        let (window, has_checksum) = self.frame.expect("it has just started");
        let (len, is_last) = Blocks::in_frame(input.rest()).complete(AT_ONCE);
        let (blocks, rest) = input.rest().split_at(len);
        let checksum = rest.first_chunk().copied().filter(|_| is_last && has_checksum);
        if !input.is_last && (!is_last && Blocks::in_frame(blocks).count() < AT_ONCE || is_last && has_checksum && checksum.is_none()) {
            return None;
        }
        require(len > 0 && (!is_last || !has_checksum || checksum.is_some()), TOO_SHORT);
        let mut bytes = Vec::with_capacity(len + PADDING);
        bytes.extend_from_slice(blocks);
        bytes.resize(len + PADDING, 0);
        let group = Group { bytes, earlier: self.earlier.clone(), window: self.is_new.then_some(window), has_checksum, is_last, checksum };
        self.earlier.go_past(blocks);
        input.at += len + checksum.map_or(0, |checksum| checksum.len());
        self.is_new = false;
        if is_last {
            self.frame = None;
        }
        Some(group)
    }

    /// How many bytes it takes.
    pub fn memory(&self) -> usize {
        self.input.bytes.len()
    }
}

/// Puts the output of groups together, one after the other.
#[derive(Default)]
pub struct Joiner {
    pub(super) output: Output,
    /// The buffer before this one. What's in there stays until it's used again.
    pub(super) earlier: Vec<u8>,
    pub(super) recent: [u32; 3],
    /// How far copies can go back in the current frame, and how much output it has so far.
    pub(super) window: usize,
    pub(super) size: u64,
}

impl Joiner {
    /// Whether the next group comes to another buffer. There are two of them, which take turns. So from then on, nobody may look at output from before the last time that this was true.
    pub fn is_full(&self) -> bool {
        !self.output.has_room(MOST_IN_GROUP + SLACK)
    }

    /// Goes on in the other buffer, with everything that copies can still refer to.
    fn change_buffers(&mut self, kept: usize) {
        // What's copied here should be little compared with what comes after it. But both buffers should stay in the cache.
        const LEAST: usize = 8 * MOST_IN_GROUP;
        let needed = kept + self.window.max(LEAST) + SLACK;
        let mut next = std::mem::take(&mut self.earlier);
        if next.len() < needed {
            next.resize(needed, 0);
        }
        let Output { bytes, at, .. } = &self.output;
        next[..kept].copy_from_slice(&bytes[at - kept..*at]);
        self.earlier = std::mem::replace(&mut self.output, Output { bytes: next, start: kept, at: kept }).bytes;
    }

    /// Adds a group, and returns its output. How long that stays there is up to [the buffers](Self::is_full).
    pub fn add(&mut self, group: &Group, prepared: &Prepared) -> &[u8] {
        if let Some(window) = group.window {
            (self.window, self.size) = (window, 0);
        }
        let kept = self.size.min(self.window as u64) as usize;
        if self.is_full() {
            self.change_buffers(kept);
        }
        let Output { bytes, start, at } = &mut self.output;
        *start = *at;
        assert!(prepared.len() <= MOST_IN_GROUP && bytes.len() >= *at + MOST_IN_GROUP + SLACK && *at >= kept);
        *at += unsafe { prepared.copy(bytes[*at..].as_mut_ptr(), kept, &mut self.recent, self.window >= FAR) };
        self.size += (*at - *start) as u64;
        &bytes[*start..*at]
    }

    /// How many bytes it takes.
    pub fn memory(&self) -> usize {
        self.output.bytes.len() + self.earlier.len()
    }
}

/// Compares the output with the checksums of the frames.
#[derive(Default)]
pub struct Checker(pub(super) Checksum);

impl Checker {
    /// Goes on with the output of the next group.
    pub fn add(&mut self, group: &Group, output: &[u8]) {
        if group.has_checksum {
            self.0.add(output);
        }
        if group.is_last {
            group.checksum.iter().for_each(|expected| self.0.compare(expected));
            self.0 = Checksum::default();
        }
    }
}
