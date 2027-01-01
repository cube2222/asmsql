//! Decompresses files with gzip and zstd from start to end, in steps: it gets the next bytes of a file, and returns what comes out of them.
//!
//! ```text
//! input    ... ├─ what's left ─┼─ the next part of the file ─┤ zeros
//! output   ├─ the last output that copies can refer to ─┼─ this step ─┤ some room that kernels write to
//! ```
//!
//! Neither of them has a size that's known in advance: a few bytes can stand for many megabytes. So a step also ends once there's enough output.

pub mod apart;
mod inflate;
mod stream;

use crate::generate::deflate::WINDOW;
use extension::{Counted, ReadMemory, catch, require, without_query};
use inflate::Inflate;
pub use inflate::{Checks, Start, WRONG_CHECKSUM, find as find_start};
use std::{borrow::Cow, cell::RefCell};
use apart::{Checker, Joiner, Splitter};
use stream::{Frame, Zstd};
pub use stream::Frames;

/// Zeros after the input, which can be read.
const PADDING: usize = 64;

/// How a file is compressed, going by its first bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    None,
    Gzip,
    Zstd,
}

impl Kind {
    pub fn of(start: &[u8]) -> Kind {
        match start {
            [0x1f, 0x8b, ..] => Kind::Gzip,
            [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..] => Kind::Zstd,
            _ => Kind::None,
        }
    }

    /// The most bytes that a single one can stand for.
    pub fn most(name: &str) -> usize {
        // Two bits can stand for 258 bytes, and four bytes for a block of 128 KB.
        if name.ends_with(".gz") { MOST_IN_GZIP } else { 32 << 10 }
    }
}

/// See [`Kind::most`].
pub const MOST_IN_GZIP: usize = 1032;

/// Whether the name of a file says that it's compressed.
pub fn is_compressed(name: &str) -> bool {
    let name = without_query(name);
    without_ending(name) != name
}

/// The name without `.gz` or `.zst`.
pub fn without_ending(name: &str) -> &str {
    let name = without_query(name);
    match name.rsplit_once('.') {
        Some((without, ending)) if ["gz", "zst"].iter().any(|other| ending.eq_ignore_ascii_case(other)) => without,
        _ => name,
    }
}

/// How much of a file is enough to know what it is.
pub const START: usize = 4096;

/// The start of what comes out of a file, given the start of that. If it isn't compressed, it stays the same.
pub fn start_of(bytes: &[u8]) -> Cow<'_, [u8]> {
    if Kind::of(bytes) == Kind::None {
        return bytes.into();
    }
    let mut decompressor = Decompressor::default();
    decompressor.start();
    decompressor.add(bytes, true);
    catch(|| Ok(decompressor.next(START).to_vec())).unwrap_or_default().into()
}

/// Decompresses one file after the other, and uses its memory again for the next one.
#[derive(Default)]
pub struct Decompressor {
    kind: Option<Kind>,
    input: Input,
    output: Output,
    gzip: Inflate,
    zstd: Zstd,
    counted: Counted,
}

/// The bytes of a file that weren't used yet.
#[derive(Default)]
struct Input {
    /// Kernels for zstd can also read a bit before what they need.
    bytes: Vec<u8>,
    /// The next byte, and where they end.
    at: usize,
    end: usize,
    /// Whether nothing comes after them.
    is_last: bool,
}

impl Input {
    fn rest(&self) -> &[u8] {
        &self.bytes[self.at..self.end]
    }

    /// Adds more of them, in up to two pieces.
    fn add(&mut self, all: [&[u8]; 2], is_last: bool) {
        let (left, len) = (self.end - self.at, all[0].len() + all[1].len());
        // What a kernel can read before the self.
        const BEFORE: usize = 64;
        if self.bytes.len() < BEFORE + left + len + PADDING {
            self.bytes.resize(BEFORE + left + len + PADDING, 0);
        }
        self.bytes.copy_within(self.at..self.end, BEFORE);
        (self.at, self.end) = (BEFORE, BEFORE + left);
        for bytes in all {
            self.bytes[self.end..self.end + bytes.len()].copy_from_slice(bytes);
            self.end += bytes.len();
        }
        self.bytes[self.end..self.end + PADDING].fill(0);
        self.is_last = is_last;
    }

    /// If there are this many bytes, uses them. Without any more in the file, it's broken.
    fn take(&mut self, count: usize) -> Option<&[u8]> {
        if self.end - self.at < count {
            require(!self.is_last, TOO_SHORT);
            return None;
        }
        self.at += count;
        Some(&self.bytes[self.at - count..self.at])
    }
}

const TOO_SHORT: &str = "the compressed file ends too early";

/// Where the output goes. Everything before it that copies can refer to stays there.
#[derive(Default)]
struct Output {
    bytes: Vec<u8>,
    /// Where the current step starts, and where the next byte goes.
    start: usize,
    at: usize,
}

impl Output {
    /// Whatever comes next can refer to these bytes.
    fn start_after(&mut self, before: &[u8]) {
        let room = self.bytes.len().max(before.len());
        self.bytes.resize(room, 0);
        self.bytes[..before.len()].copy_from_slice(before);
        self.at = before.len();
    }

    fn has_room(&self, room: usize) -> bool {
        self.at + room <= self.bytes.len()
    }

    /// Starts a step with room for this many bytes. The last `window` bytes stay, or as many as there are.
    fn start(&mut self, window: usize, room: usize) {
        if !self.has_room(room) {
            let kept = self.at.min(window);
            self.bytes.copy_within(self.at - kept..self.at, 0);
            self.at = kept;
            // Moving all of it for every step would take too long.
            let needed = kept + room.max(window);
            if needed > self.bytes.len() {
                self.bytes.resize(needed.max(2 * self.bytes.len().min(needed)), 0);
            }
        }
        self.start = self.at;
    }
}

/// The last 32 KB of some output, and how many of these bytes are from the current file. There can be several files with gzip in one.
pub struct LastBytes {
    bytes: Box<[u8]>,
    own: usize,
}

impl Default for LastBytes {
    fn default() -> Self {
        LastBytes { bytes: vec![0; WINDOW].into(), own: 0 }
    }
}

/// Where these come from, as long as nobody knows what was before.
pub struct Traced(inflate::Traced);

impl Traced {
    pub fn resolve(&self, before: &LastBytes) -> LastBytes {
        let (bytes, own) = self.0.resolve(&before.bytes, before.own);
        LastBytes { bytes, own }
    }
}

/// Decompressing only a part of a file with gzip.
impl Decompressor {
    /// These bytes have a part of a file, which starts there and ends with the first block at a certain bit or after it. What comes before the part is still missing.
    pub fn start_at(&mut self, bytes: [&[u8]; 2], start: Start, until: Option<u64>, is_last: bool) {
        self.start();
        self.kind = Some(Kind::Gzip);
        self.gzip.start_at(start);
        self.gzip.end_at(until);
        self.input.add(bytes, is_last);
    }

    /// Does everything that doesn't need what comes before. If something is broken, that's only noticed once somebody needs it.
    pub fn decode_ahead(&mut self) {
        self.gzip.decode_ahead(&self.input);
    }

    /// The same if some of the part was missing.
    pub fn decode_more(&mut self, bytes: &[u8], is_last: bool) {
        self.add(bytes, is_last);
        self.gzip.decode_ahead(&self.input);
    }

    /// After that, finds out where the last bytes of the part come from.
    pub fn trace(&mut self) -> Traced {
        Traced(self.gzip.trace(&self.input))
    }

    /// Now it's known what comes before the part.
    pub fn go_on_after(&mut self, before: &LastBytes) {
        self.output.start_after(&before.bytes);
        self.gzip.go_on_after(before.own);
    }

    /// Goes on with these bytes, up to the first block that starts at this bit of them or after it.
    pub fn go_on_in(&mut self, bytes: &[u8], until: Option<u64>, is_last: bool) {
        let before = 8 * self.unused() as u64;
        self.add(bytes, is_last);
        self.gzip.end_at(until.map(|until| before + until));
    }

    /// How many bytes of the input aren't used up. A place in there counts from the first of these.
    pub fn unused(&self) -> usize {
        self.input.end - self.input.at
    }

    /// Where the part has ended, if it has.
    pub fn end(&self) -> Option<Start> {
        self.gzip.end()
    }

    /// Whether there's something broken after what was decoded.
    pub fn has_failed(&self) -> bool {
        self.gzip.has_failed()
    }

    pub fn last_bytes(&self) -> LastBytes {
        LastBytes { bytes: self.output.bytes[self.output.at - WINDOW..self.output.at].into(), own: self.gzip.own_bytes() }
    }

    pub fn take_checks(&mut self) -> Checks {
        self.gzip.take_checks()
    }
}

impl Decompressor {
    /// The next bytes are from the start of a file.
    pub fn start(&mut self) {
        self.kind = None;
        (self.input.at, self.input.end, self.input.is_last) = (0, 0, false);
        (self.output.start, self.output.at) = (0, 0);
    }

    /// Adds the next bytes of a file.
    pub fn add(&mut self, bytes: &[u8], is_last: bool) {
        self.input.add([bytes, &[]], is_last);
    }

    /// Decompresses more of the bytes that it has, up to about `most`. Without any output, it needs more bytes, or the file is over.
    pub fn next(&mut self, most: usize) -> &[u8] {
        if self.kind.is_none() {
            // An empty file is one without compression.
            if self.input.rest().len() < 4 && !self.input.is_last {
                return &[];
            }
            let kind = Kind::of(self.input.rest());
            self.kind = Some(kind);
            match kind {
                Kind::None => {}
                Kind::Gzip => {
                    self.gzip.start();
                    self.output.start_after(&[0; WINDOW]);
                }
                Kind::Zstd => self.zstd.start(),
            }
        }
        let Decompressor { input, output, gzip, zstd, .. } = self;
        match self.kind.expect("it's known by now") {
            Kind::None => {
                let count = (input.end - input.at).min(most);
                input.at += count;
                return &input.bytes[input.at - count..input.at];
            }
            Kind::Gzip => gzip.next(input, output, most),
            Kind::Zstd => zstd.next(input, output, most),
        }
        &output.bytes[output.start..output.at]
    }

    /// About how many bytes weren't used yet.
    pub fn left(&self) -> usize {
        self.input.end - self.input.at - if self.kind == Some(Kind::Gzip) { self.gzip.used() } else { 0 }
    }

    /// For going on with a file with zstd in separate steps, which several threads can share. That's only possible within a frame.
    pub fn take_apart(&mut self) -> Option<(Splitter, Joiner, Checker)> {
        let Decompressor { kind: Some(Kind::Zstd), input, output, zstd, .. } = self else { return None };
        let (recent, earlier) = (zstd.recent(), std::mem::take(&mut zstd.earlier));
        let Frame { window, has_checksum, checksum, size, .. } = zstd.frame.take_if(|frame| !frame.is_done)?;
        let splitter = Splitter { input: std::mem::take(input), frame: Some((window, has_checksum)), is_new: false, earlier };
        Some((splitter, Joiner { output: std::mem::take(output), earlier: vec![], recent, window, size }, Checker(checksum)))
    }

    /// Counts its memory. Has to be called after each step, because that's when it can grow.
    pub fn count(&mut self, memory: &ReadMemory) {
        self.counted.grow_to(self.input.bytes.len() + self.output.bytes.len() + self.gzip.memory(), memory);
    }
}

/// Decompresses a page of a Parquet file with gzip, which has to be `out.len()` bytes.
pub fn gzip_page(page: &[u8], out: &mut [u8], memory: &ReadMemory) {
    if page.is_empty() && out.is_empty() {
        return;
    }
    /// This much at once stays in the CPU's cache until it's copied.
    const STEP: usize = 64 << 10;
    thread_local! {
        static DECOMPRESSOR: RefCell<Decompressor> = RefCell::default();
    }
    // It also has the page, what's decoded of it, the last 32 KB that copies can refer to, and some room.
    memory.count_decoder(page.len() + inflate::TOKENS_SIZE + 4 * STEP);
    DECOMPRESSOR.with_borrow_mut(|decompressor| {
        decompressor.start();
        decompressor.add(page, true);
        require(Kind::of(page) == Kind::Gzip, "this page isn't compressed with gzip");
        let mut at = 0;
        loop {
            let bytes = decompressor.next(STEP);
            if bytes.is_empty() {
                break;
            }
            require(bytes.len() <= out.len() - at, "a page has more in it than it should");
            out[at..at + bytes.len()].copy_from_slice(bytes);
            at += bytes.len();
        }
        require(at == out.len(), "a page has less in it than it should");
    });
}

#[cfg(test)]
mod tests;
