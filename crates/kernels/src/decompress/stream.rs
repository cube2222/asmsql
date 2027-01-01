//! Files with zstd, as [RFC 8878](https://www.rfc-editor.org/rfc/rfc8878) describes them. The blocks are decoded like those in Parquet files, but only once all of their bytes are there.

use super::{Input, Output, PADDING, TOO_SHORT};
use crate::zstd::{Blocks, FrameHeader, Resumed, SLACK};
use extension::{broken, require};

/// The largest block.
const BLOCK: usize = 128 << 10;

/// Copies can't refer to anything further back than that. Only `zstd --long` can make files that need more.
const MOST_WINDOW: u64 = 128 << 20;

/// How many blocks are decoded at once. Several of them take a lot less time than one after the other.
const AT_ONCE: usize = 4;

#[derive(Default)]
pub struct Zstd {
    /// The current frame, if it isn't over.
    frame: Option<Frame>,
    decoder: Resumed,
}

struct Frame {
    window: usize,
    has_checksum: bool,
    checksum: Checksum,
    /// Whether only the checksum is missing.
    is_done: bool,
    /// How much output there was so far.
    size: u64,
}

impl Frame {
    /// How much of its output copies can refer to.
    fn kept(&self) -> usize {
        self.size.min(self.window as u64) as usize
    }
}

impl Zstd {
    pub fn start(&mut self) {
        self.frame = None;
    }

    /// Adds about `most` bytes to the output, or as many as the input has whole blocks for.
    pub fn next(&mut self, input: &mut Input, output: &mut Output, most: usize) {
        output.start(self.frame.as_ref().map_or(0, Frame::kept), most + AT_ONCE * BLOCK + SLACK);
        let end = output.at + most;
        while output.at < end {
            let Some(frame) = &mut self.frame else {
                if !self.start_frame(input) {
                    return;
                }
                continue;
            };
            if frame.is_done {
                if frame.has_checksum {
                    let Some(bytes) = input.take(4) else { return };
                    require(bytes == &frame.checksum.value().to_le_bytes()[..4], "the checksum of the data in zstd is wrong");
                }
                self.frame = None;
                continue;
            }
            let (len, has_last) = Blocks::in_frame(input.rest()).complete(AT_ONCE);
            if len == 0 {
                require(!input.is_last, TOO_SHORT);
                return;
            }
            let (before, room) = (output.at, AT_ONCE * BLOCK);
            assert!(output.bytes.len() >= before + room + SLACK && before >= frame.kept());
            let bytes = &input.bytes[..input.end + PADDING];
            output.at += unsafe { self.decoder.run(bytes, input.at..input.at + len, output.bytes[before..].as_mut_ptr(), frame.kept(), room) };
            input.at += len;
            frame.is_done = has_last;
            frame.size += (output.at - before) as u64;
            if frame.has_checksum {
                frame.checksum.add(&output.bytes[before..output.at]);
            }
        }
    }

    /// Reads the header of the next frame, after everything that's only for other programs. Returns false if it isn't there yet.
    fn start_frame(&mut self, input: &mut Input) -> bool {
        while input.at < input.end {
            match FrameHeader::read(input.rest()) {
                Some(FrameHeader::Skipped { len }) if len <= input.end - input.at => input.at += len,
                Some(FrameHeader::Frame { len, window, has_checksum }) => {
                    if window > MOST_WINDOW {
                        broken("the data in zstd needs more than 128 MB of what came before, which only `--long` makes");
                    }
                    input.at += len;
                    self.decoder.start_frame();
                    self.frame = Some(Frame { window: window as usize, has_checksum, checksum: Checksum::default(), is_done: false, size: 0 });
                    return true;
                }
                _ => {
                    require(!input.is_last, TOO_SHORT);
                    return false;
                }
            }
        }
        false
    }
}

/// Finds out where the frames of a file start, without decompressing them. Each of them can be decompressed on its own.
#[derive(Default)]
pub struct Frames {
    /// The next header, of a frame or of a block, from the start of the file.
    at: u64,
    in_frame: bool,
    has_checksum: bool,
    /// How many are over, apart from those for other programs.
    pub count: usize,
}

impl Frames {
    /// Given all bytes of the file from `start` on that are there so far, goes on up to the first end of a frame after `until`. Returns that end, or `None` if it isn't clear yet.
    pub fn next_end(&mut self, bytes: &[u8], start: u64, until: u64) -> Option<u64> {
        loop {
            let rest = bytes.get(usize::try_from(self.at - start).ok()?..)?;
            if self.in_frame {
                let (len, is_last) = Blocks::len_of_next(rest)?;
                self.at += len as u64;
                if !is_last {
                    continue;
                }
                self.at += if self.has_checksum { 4 } else { 0 };
                self.in_frame = false;
                self.count += 1;
            } else {
                match FrameHeader::read(rest)? {
                    FrameHeader::Skipped { len } => self.at += len as u64,
                    FrameHeader::Frame { len, has_checksum, .. } => {
                        self.at += len as u64;
                        (self.in_frame, self.has_checksum) = (true, has_checksum);
                        continue;
                    }
                }
            }
            if self.at >= until {
                return Some(self.at);
            }
        }
    }
}

// ---- The checksum ----

const PRIMES: [u64; 5] = [0x9e37_79b1_85eb_ca87, 0xc2b2_ae3d_27d4_eb4f, 0x1656_67b1_9e37_79f9, 0x85eb_ca77_c2b2_ae63, 0x27d4_eb2f_1656_67c5];

/// [XXH64](https://github.com/Cyan4973/xxHash/blob/dev/doc/xxhash_spec.md), of which frames have the lower half.
struct Checksum {
    lanes: [u64; 4],
    /// What doesn't fill 32 bytes yet.
    rest: [u8; 32],
    size: u64,
}

impl Default for Checksum {
    fn default() -> Self {
        Checksum { lanes: [PRIMES[0].wrapping_add(PRIMES[1]), PRIMES[1], 0, PRIMES[0].wrapping_neg()], rest: [0; 32], size: 0 }
    }
}

#[inline(always)]
fn round(lane: u64, word: u64) -> u64 {
    lane.wrapping_add(word.wrapping_mul(PRIMES[1])).rotate_left(31).wrapping_mul(PRIMES[0])
}

fn word(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("these are 8 bytes"))
}

impl Checksum {
    fn add(&mut self, mut bytes: &[u8]) {
        let before = (self.size % 32) as usize;
        self.size += bytes.len() as u64;
        if before > 0 {
            let more = bytes.len().min(32 - before);
            self.rest[before..before + more].copy_from_slice(&bytes[..more]);
            if before + more < 32 {
                return;
            }
            bytes = &bytes[more..];
            let rest = self.rest;
            self.add_whole(&[rest]);
        }
        let (whole, rest) = bytes.as_chunks::<32>();
        self.add_whole(whole);
        self.rest[..rest.len()].copy_from_slice(rest);
    }

    fn add_whole(&mut self, all: &[[u8; 32]]) {
        let mut lanes = self.lanes;
        for bytes in all {
            for (number, lane) in lanes.iter_mut().enumerate() {
                *lane = round(*lane, word(&bytes[8 * number..]));
            }
        }
        self.lanes = lanes;
    }

    fn value(&self) -> u64 {
        let mut value = if self.size < 32 { PRIMES[4] } else {
            let [a, b, c, d] = self.lanes;
            let all = a.rotate_left(1).wrapping_add(b.rotate_left(7)).wrapping_add(c.rotate_left(12)).wrapping_add(d.rotate_left(18));
            self.lanes.iter().fold(all, |all, lane| (all ^ round(0, *lane)).wrapping_mul(PRIMES[0]).wrapping_add(PRIMES[3]))
        };
        value = value.wrapping_add(self.size);
        let (words, mut rest) = self.rest[..(self.size % 32) as usize].as_chunks::<8>();
        for bytes in words {
            value = (value ^ round(0, u64::from_le_bytes(*bytes))).rotate_left(27).wrapping_mul(PRIMES[0]).wrapping_add(PRIMES[3]);
        }
        if let Some((bytes, after)) = rest.split_first_chunk::<4>() {
            value = (value ^ (u32::from_le_bytes(*bytes) as u64).wrapping_mul(PRIMES[0])).rotate_left(23).wrapping_mul(PRIMES[1]).wrapping_add(PRIMES[2]);
            rest = after;
        }
        for byte in rest {
            value = (value ^ (*byte as u64).wrapping_mul(PRIMES[4])).rotate_left(11).wrapping_mul(PRIMES[0]);
        }
        value = (value ^ value >> 33).wrapping_mul(PRIMES[1]);
        value = (value ^ value >> 29).wrapping_mul(PRIMES[2]);
        value ^ value >> 32
    }
}
