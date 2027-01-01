//! Decompresses files with gzip: [DEFLATE](https://www.rfc-editor.org/rfc/rfc1951) with a [header and a checksum](https://www.rfc-editor.org/rfc/rfc1952) around it. There can be several
//! such files after each other, and all of them count.
//!
//! [Kernels](crate::generate::deflate) first decode tokens, and then copy bytes. Decoding is much faster at several places of a block at once. Nobody knows where a code starts there, so it's
//! tried anywhere. That's wrong at first, but falls into step after some tokens:
//!
//! ```text
//! block     ├───────── a ─────────┼───────── b ─────────┼───────── c ─────────┤
//!           ├──┴─┴───┴─┴──┴─┴─┴───┴──┴─┴─┤
//!                                 ├─┴──┴─┴─┴───┴─┴──┴───┴─┴─┴─┤
//!                                        ↑ from here on, both are the same
//! ```
//!
//! So each part goes on until it's at a place that the next one also got to. What the next one has before that is left out. If they never meet, everything after the first part is thrown
//! away.
//!
//! Several threads can decompress one file, because decoding doesn't need to know what comes before. Each of them starts at a block that it has to [search](search) for, decodes everything,
//! and [finds out](trace) where its last 32 KB come from. That's all the next one is waiting for.

mod search;
mod tables;
mod trace;

use super::{Input, Output, PADDING, TOO_SHORT};
use crate::{
    cached::{deflate_copier, deflate_decoder},
    compress::deflate::Checksum,
    generate::deflate::{COPY_SLACK, Copier, Copying, Decoding, LONGEST_TOKEN, Missing, PARTS, Token, WINDOW},
};
use extension::{broken, require};
use std::ops::Range;
pub use search::find;
use tables::{Bits, Broken, Lengths, Tables};
pub use trace::Traced;

const BROKEN: &str = "the data in gzip is broken";
pub const WRONG_CHECKSUM: &str = "the checksum of the data in gzip is wrong";

/// How many tokens are decoded before their bytes are copied. All of that should fit into the L2 cache.
const TOKENS: usize = 48 << 10;
pub const TOKENS_SIZE: usize = TOKENS * size_of::<Token>();

/// The most bits of a token.
const TOKEN_BITS: u64 = 48;

/// How many bits a part should have at least, so that several of them are worth it.
const LEAST_PART: u64 = 8 * 400;

/// How many tokens a part goes on after the start of the next one, and for how many more it's tried if they haven't met until then.
const OVERLAP: u64 = 32;
const MORE_OVERLAP: usize = 400;

/// Among how many of its first tokens the end of a block may be nonsense, because a part isn't in step yet.
const UNCERTAIN: usize = 300;

/// How many tokens are kept free for joining parts.
const RESERVE: usize = PARTS * MORE_OVERLAP;

/// A description of codes never takes more bytes than that: 17 bits, 19 lengths with 3 bits, and up to 316 lengths with 14 bits.
const LONGEST_CODES: u64 = 600;

/// How many tokens are copied before looking at whether that's enough.
const COPIED_AT_ONCE: usize = 256;

pub struct Inflate {
    /// The next bit, counted from the first byte of the input that isn't used up.
    at: u64,
    place: Place,
    is_last_block: bool,
    has_own_codes: bool,
    tables: Tables,
    /// How many bits of this block were decoded, and how many the last one before had that wasn't just stored.
    bits_in_block: u64,
    last_block: Option<u64>,
    /// About how many bits a token has.
    bits_in_token: u64,
    /// For how many rounds not to try several parts, and how many it's going to be if they don't meet again.
    pause: usize,
    next_pause: usize,
    tokens: Vec<Token>,
    /// How many of them are used.
    used: usize,
    traced: Vec<u16>,
    chunks: Vec<Chunk>,
    stops: Vec<Stop>,
    /// What they are for.
    runs: Vec<Run>,
    /// The next one of these, and how much of it was copied already.
    next: (usize, usize),
    /// If this is a part of a file, it ends with the first [place that can be found](search) at this bit or after it, and whether it has.
    until: Option<u64>,
    has_ended: bool,
    /// What's broken after the tokens that are there.
    failure: Option<Broken>,
    /// The bytes of the current file, as far as they are in this part.
    checksum: Checksum,
    /// How many of its bytes come before this part. More than what copies can refer to doesn't count.
    before: usize,
    /// Whether the current file started before this part. If one did and is over, what this part has of it, and how it should end.
    goes_on_from_before: bool,
    opened_before: Option<(Checksum, Option<Checksum>)>,
    /// Whether there's a current file.
    is_open: bool,
    /// Whether most copies have more than 16 bytes.
    has_long_copies: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    /// Before the first file, or after one.
    BeforeFile { is_first: bool },
    BeforeBlock,
    InBlock,
    /// This many bytes are left, which weren't compressed.
    Stored(usize),
    /// Before the checksum and the size.
    AfterFile,
}

/// A place in a file where decompressing can start: a block, or another file in there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Start {
    /// The first bit.
    pub bit: u64,
    pub is_file: bool,
}

/// What a part has of the files that go on before or after it.
pub struct Checks {
    /// The end of one that started before, and what it should be if it's over.
    pub first: Option<(Checksum, Option<Checksum>)>,
    /// The start of one that goes on after it.
    pub last: Checksum,
}

/// Something that makes output.
#[derive(Clone, Debug)]
enum Run {
    /// Each token comes so many places after the one before.
    Tokens { first: usize, stride: usize, count: usize },
    /// These bytes of the input.
    Stored(Range<usize>),
    /// A new file starts.
    Start,
    End(Checksum),
}

impl Default for Inflate {
    fn default() -> Self {
        Inflate {
            at: 0,
            place: Place::BeforeFile { is_first: true },
            is_last_block: false,
            has_own_codes: true,
            tables: Tables::default(),
            bits_in_block: 0,
            last_block: None,
            bits_in_token: 20,
            pause: 0,
            next_pause: 1,
            tokens: vec![],
            used: 0,
            traced: vec![],
            chunks: vec![],
            stops: vec![],
            runs: vec![],
            next: (0, 0),
            until: None,
            has_ended: false,
            failure: None,
            checksum: Checksum::default(),
            before: 0,
            goes_on_from_before: false,
            opened_before: None,
            is_open: false,
            has_long_copies: false,
        }
    }
}

/// The input that isn't used up.
struct Rest<'a> {
    /// With [`PADDING`] zeros.
    bytes: &'a [u8],
    len: usize,
    is_last: bool,
}

impl Inflate {
    /// The next bytes are from the start of a file.
    pub fn start(&mut self) {
        (self.at, self.place) = (0, Place::BeforeFile { is_first: true });
        (self.last_block, self.pause, self.next_pause) = (None, 0, 1);
        (self.next, self.checksum) = ((0, 0), Checksum::default());
        (self.until, self.has_ended, self.failure, self.before) = (None, false, None, 0);
        (self.goes_on_from_before, self.opened_before, self.is_open) = (false, None, false);
        self.runs.clear();
        self.used = 0;
    }

    /// The next bytes are from somewhere else in a file. Nobody knows yet what comes before.
    pub fn start_at(&mut self, start: Start) {
        self.start();
        self.at = start.bit;
        self.place = if start.is_file { Place::BeforeFile { is_first: false } } else { Place::BeforeBlock };
        (self.is_open, self.goes_on_from_before) = (!start.is_file, !start.is_file);
    }

    /// Ends with the first [place that can be found](find) at this bit or after it, counted from the first byte of the input that isn't used up.
    pub fn end_at(&mut self, until: Option<u64>) {
        (self.until, self.has_ended) = (until, false);
    }

    /// Sets how many bytes of the current file come before this part. They have to be before the output.
    pub fn go_on_after(&mut self, before: usize) {
        self.before = before;
    }

    /// Where this part has ended, and the next one starts.
    pub fn end(&self) -> Option<Start> {
        self.has_ended.then_some(Start { bit: self.at, is_file: self.place != Place::BeforeBlock })
    }

    pub fn has_failed(&self) -> bool {
        self.failure.is_some()
    }

    /// How many bytes of the current file there were, up to the most that copies can refer to.
    pub fn own_bytes(&self) -> usize {
        if self.is_open { WINDOW.min(self.before + self.checksum.size as usize) } else { 0 }
    }

    /// Ends this part. What comes after that belongs to the next one.
    pub fn take_checks(&mut self) -> Checks {
        let own = std::mem::take(&mut self.checksum);
        self.before = if self.is_open { WINDOW.min(self.before + own.size as usize) } else { 0 };
        match self.opened_before.take() {
            None if self.goes_on_from_before => Checks { first: Some((own, None)), last: Checksum::default() },
            first => {
                self.goes_on_from_before = self.is_open;
                Checks { first, last: own }
            }
        }
    }

    /// Decodes all of the input before anything is copied. It can be called again if there's more input. If something is broken, that's only noticed once somebody needs it.
    pub fn decode_ahead(&mut self, input: &Input) {
        let rest = Rest { bytes: &input.bytes[input.at..input.end + PADDING], len: input.end - input.at, is_last: input.is_last };
        self.failure = self.decode(&rest, true).err();
    }

    /// After [decoding everything](Self::decode_ahead), finds out where the last bytes come from.
    pub fn trace(&mut self, input: &Input) -> Traced {
        trace::trace(&self.runs, &self.tokens, &input.bytes[input.at..], &mut self.traced)
    }

    /// What its tokens take.
    pub fn memory(&self) -> usize {
        self.tokens.capacity() * size_of::<Token>() + 2 * self.traced.capacity()
    }

    /// About how many bytes of the input the output comes from, of those that aren't used up. That only happens once all of these tokens were copied.
    pub fn used(&self) -> usize {
        let size = |runs: &[Run]| runs.iter().map(|run| match run { Run::Tokens { count, .. } => *count, Run::Stored(bytes) => bytes.len(), _ => 0 }).sum::<usize>();
        let (next, done) = self.next;
        (self.at / 8) as usize * (size(&self.runs[..next]) + done) / size(&self.runs).max(1)
    }

    /// Adds about `most` bytes to the output, or as many as the input has.
    pub fn next(&mut self, input: &mut Input, output: &mut Output, most: usize) {
        output.start(WINDOW, most + COPIED_AT_ONCE * LONGEST_TOKEN + COPY_SLACK);
        let end = output.at + most;
        while output.at < end {
            if self.next.0 == self.runs.len() {
                if let Some(what) = self.failure {
                    what.fail();
                }
                // Everything that's left of it is a part of the next token.
                let used = self.at / 8;
                input.at += used as usize;
                self.at %= 8;
                self.until = self.until.map(|until| until.saturating_sub(8 * used));
                self.runs.clear();
                (self.used, self.next) = (0, (0, 0));
                let rest = Rest { bytes: &input.bytes[input.at..input.end + PADDING], len: input.end - input.at, is_last: input.is_last };
                self.decode(&rest, false).unwrap_or_else(|what| what.fail());
                if self.runs.is_empty() {
                    let is_over = matches!(self.place, Place::BeforeFile { is_first: false }) && self.at == 8 * rest.len as u64;
                    // A part can end before the input does.
                    require(is_over || !input.is_last || self.end().is_some(), TOO_SHORT);
                    return;
                }
            }
            self.copy(input, output, end);
        }
    }
}

impl Broken {
    fn fail(self) -> ! {
        broken(match self {
            Broken::Data => BROKEN,
            Broken::TooShort => TOO_SHORT,
        })
    }
}

// ---- Decoding ----

impl Inflate {
    /// Makes the next tokens, as many as there's input for. If it isn't for all of it, there's only room for some.
    fn decode(&mut self, rest: &Rest, is_all: bool) -> Result<(), Broken> {
        if self.tokens.is_empty() {
            self.tokens.resize(TOKENS, Token(0));
        }
        let mut most = TOKENS.max(self.used);
        while self.advance(rest)? {
            if is_all && most - self.used < TOKENS / 2 {
                most *= 2;
                self.tokens.resize(most.max(self.tokens.len()), Token(0));
            }
            if !self.decode_some(rest, most)? {
                break;
            }
        }
        Ok(())
    }

    /// Goes on up to the next tokens. Returns whether there are any.
    fn advance(&mut self, rest: &Rest) -> Result<bool, Broken> {
        let end = 8 * rest.len as u64;
        let until = self.until.unwrap_or(u64::MAX);
        // Nothing comes after the last byte.
        let more = || if rest.is_last { Err(Broken::TooShort) } else { Ok(false) };
        loop {
            match self.place {
                Place::InBlock => return Ok(true),
                Place::BeforeFile { .. } | Place::BeforeBlock if self.at >= until && (self.place != Place::BeforeBlock || search::is_usual(rest.bytes, self.at)) => {
                    self.has_ended = true;
                    return Ok(false);
                }
                Place::BeforeFile { is_first } => {
                    let left = &rest.bytes[(self.at / 8) as usize..rest.len];
                    if !is_first && left.iter().all(|byte| *byte == 0) {
                        // Some programs fill up a file with zeros.
                        self.at = end;
                        return Ok(false);
                    }
                    let Some(len) = header(left)? else { return more() };
                    self.at += 8 * len as u64;
                    self.runs.push(Run::Start);
                    self.place = Place::BeforeBlock;
                }
                Place::BeforeBlock => {
                    if end.saturating_sub(self.at) < 8 * LONGEST_CODES && !rest.is_last {
                        return Ok(false);
                    }
                    self.start_block(rest)?;
                    if self.at > end {
                        return Err(Broken::TooShort);
                    }
                }
                Place::Stored(left) => {
                    let from = (self.at / 8) as usize;
                    let count = left.min(rest.len - from);
                    if count > 0 {
                        self.runs.push(Run::Stored(from..from + count));
                    }
                    self.at += 8 * count as u64;
                    if count < left {
                        self.place = Place::Stored(left - count);
                        return more();
                    }
                    self.end_block();
                }
                Place::AfterFile => {
                    let from = self.at.div_ceil(8) as usize;
                    let Some(bytes) = rest.bytes[..rest.len].get(from..from + 8) else { return more() };
                    let number = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("these are 4 bytes"));
                    self.runs.push(Run::End(Checksum { value: number(0), size: number(4) as u64 }));
                    self.at = 8 * from as u64 + 64;
                    self.place = Place::BeforeFile { is_first: false };
                }
            }
        }
    }

    fn start_block(&mut self, rest: &Rest) -> Result<(), Broken> {
        let mut bits = Bits { input: rest.bytes, at: self.at };
        self.is_last_block = bits.take(1) == 1;
        self.place = Place::InBlock;
        self.bits_in_block = 0;
        match bits.take(2) {
            0 => {
                bits.at = bits.at.next_multiple_of(8);
                let [len, other] = [(); 2].map(|()| bits.take(16));
                if len != !other & 0xffff {
                    return Err(Broken::Data);
                }
                self.place = Place::Stored(len);
            }
            1 => self.has_own_codes = false,
            2 => {
                let lengths = Lengths::read(&mut bits)?;
                // The next one is probably as large as the one before.
                let is_small = self.last_block.is_some_and(|bits| bits < tables::SMALL_BLOCK);
                self.tables.fill(&lengths, is_small)?;
                self.has_own_codes = true;
            }
            _ => return Err(Broken::Data),
        }
        self.at = bits.at;
        Ok(())
    }

    fn end_block(&mut self) {
        self.place = if self.is_last_block { Place::AfterFile } else { Place::BeforeBlock };
    }

    /// Makes some tokens of the current block, up to `most` in total. Returns whether there's input and room for more.
    fn decode_some(&mut self, rest: &Rest, most: usize) -> Result<bool, Broken> {
        let end = 8 * rest.len as u64;
        // The last ones of all can be read like all others, because of the zeros after them. If one goes on into these, that's noticed below.
        let limit = if rest.is_last { end + 8 * (PADDING as u64 - 16) } else { end };
        let (left, room) = (limit.saturating_sub(self.at), most - self.used);
        if left < TOKEN_BITS {
            return if rest.is_last { Err(Broken::TooShort) } else { Ok(false) };
        }
        if room < 2 * RESERVE {
            return Ok(false);
        }
        // How much of this block probably comes. If nobody knows, it's as much as there was already.
        let expected = self.last_block.map_or(self.bits_in_block, |last| last.saturating_sub(self.bits_in_block).max(self.bits_in_block / 8));
        let part = expected.max(LEAST_PART * PARTS as u64).min(left).min((room - RESERVE) as u64 / 2 * self.bits_in_token) / PARTS as u64;
        let is_paused = self.pause > 0;
        self.pause -= is_paused as usize;
        let is_small = self.last_block.is_some_and(|bits| bits < 2 * LEAST_PART);
        let count = if part < LEAST_PART || is_paused || is_small { 1 } else { PARTS };
        let tables = if self.has_own_codes { &self.tables } else { Tables::fixed() };
        self.chunks.clear();
        self.stops.clear();
        let mut round = Round {
            state: Decoding {
                input: rest.bytes.as_ptr(),
                symbols: tables.symbols.as_ptr(),
                distances: tables.distances.as_ptr(),
                symbol_bits: tables.symbol_bits as u64,
                distance_bits: tables.distance_bits as u64,
                at: std::array::from_fn(|number| self.at + number as u64 * part),
            },
            starts: std::array::from_fn(|number| self.at + number as u64 * part),
            limit,
            tokens: &mut self.tokens[..most],
            used: &mut self.used,
            chunks: &mut self.chunks,
            stops: &mut self.stops,
            count,
        };
        let start = self.at;
        round.decode(part, self.bits_in_token);
        let first = round.chunks.iter().map(|chunk| chunk.count as u64).sum::<u64>();
        if first > 20 {
            self.bits_in_token = ((round.state.at[0] - start) / first).max(1);
        }
        let Joined { at, missing, is_all } = round.join(&mut self.runs);
        if !is_all {
            (self.pause, self.next_pause) = (self.next_pause, (2 * self.next_pause).min(64));
        } else if count > 1 {
            self.next_pause = 1;
        }
        self.at = at;
        self.bits_in_block += at - start;
        debug_assert!(at > start || missing.is_some(), "it has to go on");
        match missing {
            // After the last byte, there are only zeros.
            Some(Missing::Broken) => return Err(if at + TOKEN_BITS > end { Broken::TooShort } else { Broken::Data }),
            Some(Missing::End { bits }) => {
                self.at += bits as u64;
                self.last_block = Some(self.bits_in_block);
                self.end_block();
            }
            None => {}
        }
        if self.at > end { Err(Broken::TooShort) } else { Ok(true) }
    }
}

/// Decodes several parts of a block at once. Only what the first one does is certain.
struct Round<'a> {
    /// It also has where each part is.
    state: Decoding,
    starts: [u64; PARTS],
    /// The first bit that nobody may read.
    limit: u64,
    tokens: &'a mut [Token],
    used: &'a mut usize,
    chunks: &'a mut Vec<Chunk>,
    stops: &'a mut Vec<Stop>,
    /// How many parts there are.
    count: usize,
}

/// So many tokens for each of these parts, in turns.
#[derive(Clone, Copy)]
struct Chunk {
    first: usize,
    parts: usize,
    count: usize,
}

/// Where a part has found the end of the block, or something that can't be there. That can be nonsense, so it may have gone on after it.
#[derive(Clone, Copy)]
struct Stop {
    part: usize,
    /// How many tokens it had before that, and where it was.
    count: usize,
    at: u64,
    missing: Missing,
}

/// What all parts have together.
struct Joined {
    at: u64,
    missing: Option<Missing>,
    /// Whether no part was thrown away without a reason.
    is_all: bool,
}

impl Round<'_> {
    /// Goes on until all parts are where the next one started, and a bit further.
    fn decode(&mut self, part: u64, bits_in_token: u64) {
        let mut active = self.count;
        let mut wanted = (part / bits_in_token + OVERLAP) as usize;
        while active > 0 {
            // Tokens can be much longer in one part than in another, so any of them can be the first at the end of the input. It's then behind all places where others started after it.
            if let Some(part) = (0..active).find(|part| self.left(*part) < TOKEN_BITS) {
                (active, self.count) = (part, part + 1);
                continue;
            }
            let fits = (0..active).map(|part| self.left(part) / TOKEN_BITS).min().expect("there's at least one") as usize;
            // Some have to be left for joining them.
            let room = (self.tokens.len() - *self.used).saturating_sub(RESERVE) / active;
            let rounds = wanted.min(fits).min(room);
            if rounds == 0 {
                return;
            }
            wanted -= self.run(active, rounds);
            active = active.min(self.count);
            if let Some(stop) = self.stops.last() && stop.part + 1 == self.count && stop.count == self.count_of(stop.part) {
                active = active.min(stop.part);
            } else if wanted > 0 {
                continue;
            }
            // How much is missing until all of them are at the start of the next one.
            let behind = (1..self.count).map(|next| self.starts[next].saturating_sub(self.state.at[next - 1])).take(active).max().unwrap_or(0);
            if behind == 0 {
                return;
            }
            wanted = (behind / bits_in_token + OVERLAP) as usize;
        }
    }

    /// How many bits a part can still read.
    fn left(&self, part: usize) -> u64 {
        self.limit.saturating_sub(self.state.at[part])
    }

    /// How many tokens a part has.
    fn count_of(&self, part: usize) -> usize {
        self.chunks.iter().filter(|chunk| chunk.parts > part).map(|chunk| chunk.count).sum()
    }

    /// Decodes up to so many tokens for each of the first parts, and returns how many it was.
    fn run(&mut self, parts: usize, rounds: usize) -> usize {
        let first = *self.used;
        // The kernel doesn't check that.
        assert!(first + parts * rounds <= self.tokens.len() && (0..parts).all(|part| rounds as u64 * TOKEN_BITS <= self.left(part)));
        let left = unsafe { deflate_decoder(parts)(&mut self.state, self.tokens.as_mut_ptr().add(first), rounds) } as usize;
        let count = rounds - left;
        self.chunks.push(Chunk { first, parts, count });
        *self.used += count * parts;
        if left == 0 {
            return count;
        }
        // All parts have one more token, apart from those where it's missing. If that's in the middle of a part that isn't in step yet, it goes on after that.
        let last = *self.used;
        let mut there = parts;
        for part in 0..parts {
            let token = self.tokens[last + part];
            let Some(missing) = token.missing() else { continue };
            // It's at the start of the missing token, also if a part of it was there.
            let at = self.state.at[part] - self.state.at[part].wrapping_sub(token.place()) % Token::PLACES;
            let count = self.count_of(part);
            self.stops.push(Stop { part, count, at, missing });
            if part == 0 || count >= UNCERTAIN {
                self.state.at[part] = at;
                there = part;
                break;
            }
            self.tokens[last + part] = token.without();
            self.state.at[part] = at + if let Missing::End { bits } = missing { bits as u64 } else { 1 };
        }
        if there < parts {
            // What comes after it doesn't matter.
            self.count = there + 1;
        }
        self.chunks.push(Chunk { first: last, parts: there, count: 1 });
        *self.used += there;
        count + 1
    }

    /// Adds the tokens of a part, without the first ones. It ends at the first stop after these.
    fn add(&self, part: usize, mut skipped: usize, runs: &mut Vec<Run>) -> Option<Stop> {
        let stop = self.stops.iter().find(|stop| stop.part == part && stop.count >= skipped).copied();
        let mut left = stop.map_or(usize::MAX, |stop| stop.count - skipped);
        for chunk in self.chunks.iter().filter(|chunk| chunk.parts > part) {
            let without = skipped.min(chunk.count);
            skipped -= without;
            let count = (chunk.count - without).min(left);
            left -= count;
            if count > 0 {
                runs.push(Run::Tokens { first: chunk.first + part + without * chunk.parts, stride: chunk.parts, count });
            }
        }
        stop
    }

    /// Adds the tokens of all parts that meet.
    fn join(&mut self, runs: &mut Vec<Run>) -> Joined {
        let mut skipped = 0;
        for part in 0..self.count {
            if let Some(Stop { at, missing, .. }) = self.add(part, skipped, runs) {
                return Joined { at, missing: Some(missing), is_all: true };
            }
            if part + 1 == self.count {
                break;
            }
            match self.meet(part + 1, runs) {
                Meeting::At(count) => skipped = count,
                Meeting::Over(missing) => return Joined { at: self.state.at[part], missing: Some(missing), is_all: true },
                Meeting::Never => return Joined { at: self.state.at[part], missing: None, is_all: false },
            }
        }
        Joined { at: self.state.at[self.count - 1], missing: None, is_all: true }
    }

    /// Finds the first place of this part where the one before also is. That one goes on for a while if there's none.
    fn meet(&mut self, next: usize, runs: &mut Vec<Run>) -> Meeting {
        let (before, free) = self.tokens.split_at_mut(*self.used);
        let mut others = self.chunks.iter().filter(|chunk| chunk.parts > next).flat_map(|chunk| before[chunk.first + next..].iter().step_by(chunk.parts).take(chunk.count)).peekable();
        let (mut place, end) = (self.starts[next], self.state.at[next]);
        let mut skipped = 0;
        let mut compare = |at: u64| {
            while place < at && let Some(token) = others.next() {
                place = others.peek().map_or(end, |after| place + token.bits_until(**after));
                skipped += 1;
            }
            place.cmp(&at)
        };
        let mut at = self.state.at[next - 1];
        let mut added = 0;
        let mut order = compare(at);
        let mut over = None;
        // If this part is over before that, nothing of it counts.
        while order.is_gt() && over.is_none() && added < MORE_OVERLAP {
            let count = ((self.limit.saturating_sub(at) / TOKEN_BITS) as usize).min(free.len() - added).min(OVERLAP as usize / 2);
            if count == 0 {
                break;
            }
            let mut own = Decoding { at: [at; PARTS], ..self.state };
            let left = unsafe { deflate_decoder(1)(&mut own, &mut free[added], count) } as usize;
            let new = &free[added..][..count - left + (left > 0) as usize];
            for i in 0..count - left {
                at = new.get(i + 1).map_or(own.at[0], |after| at + new[i].bits_until(*after));
                added += 1;
                order = compare(at);
                if order.is_le() {
                    break;
                }
            }
            if left > 0 && order.is_gt() {
                over = new[count - left].missing();
            }
        }
        self.state.at[next - 1] = at;
        if added > 0 {
            runs.push(Run::Tokens { first: *self.used, stride: 1, count: added });
            *self.used += added;
        }
        match over {
            Some(missing) => Meeting::Over(missing),
            None if order.is_eq() => Meeting::At(skipped),
            None => Meeting::Never,
        }
    }
}

/// How a part goes on after its own tokens.
enum Meeting {
    /// With the next one, after so many tokens of that.
    At(usize),
    /// It's the end of the block, or something that can't be there.
    Over(Missing),
    Never,
}

// ---- Copying ----

impl Inflate {
    /// Adds bytes to the output, until it has enough or nothing of these tokens is left. There has to be room for some more.
    fn copy(&mut self, input: &Input, output: &mut Output, end: usize) {
        let mut counted = output.at;
        while output.at < end {
            let (number, done) = self.next;
            let Some(run) = self.runs.get(number) else { break };
            let is_over = match *run {
                Run::Tokens { first, stride, count } => {
                    let next = (count - done).min(COPIED_AT_ONCE);
                    // Copies can't refer to another file.
                    let own = self.before + self.checksum.size as usize + (output.at - counted);
                    let (is_checked, start) = (own < WINDOW, output.at - own.min(WINDOW));
                    assert!(first + (done + next - 1) * stride < self.tokens.len() && output.at >= WINDOW && output.at + next * LONGEST_TOKEN + COPY_SLACK <= output.bytes.len());
                    let all = output.bytes.as_mut_ptr();
                    let mut copying = unsafe { Copying { tokens: self.tokens.as_ptr().add(first + done * stride), output: all.add(output.at), start: all.add(start) } };
                    let copier = deflate_copier(Copier { is_long: self.has_long_copies, is_checked });
                    require(unsafe { copier(&mut copying, next, stride * size_of::<Token>()) } == 0, BROKEN);
                    let after = copying.output.addr() - all.addr();
                    self.has_long_copies = after - output.at > 14 * next;
                    output.at = after;
                    self.next.1 += next;
                    done + next == count
                }
                Run::Stored(ref range) => {
                    let count = (range.len() - done).min(end - output.at);
                    let from = input.at + range.start + done;
                    output.bytes[output.at..output.at + count].copy_from_slice(&input.bytes[from..from + count]);
                    output.at += count;
                    self.next.1 += count;
                    done + count == range.len()
                }
                Run::Start => {
                    (self.before, self.is_open) = (0, true);
                    true
                }
                Run::End(end) => {
                    self.checksum.add(&output.bytes[counted..output.at]);
                    counted = output.at;
                    let own = std::mem::take(&mut self.checksum);
                    self.is_open = false;
                    if std::mem::take(&mut self.goes_on_from_before) { self.opened_before = Some((own, Some(end))) } else { require(own.is_like(end), WRONG_CHECKSUM) }
                    true
                }
            };
            if is_over {
                self.next = (number + 1, 0);
            }
        }
        self.checksum.add(&output.bytes[counted..output.at]);
    }
}

impl Checksum {
    /// The size at the end of a file only has the lowest 32 bits.
    pub fn is_like(self, end: Checksum) -> bool {
        (self.value, self.size as u32) == (end.value, end.size as u32)
    }
}

/// How long the header of a file is, which these bytes start with. `None` if it goes on after them.
fn header(bytes: &[u8]) -> Result<Option<usize>, Broken> {
    let start = &bytes[..bytes.len().min(3)];
    if !matches!(start, [] | [0x1f] | [0x1f, 0x8b] | [0x1f, 0x8b, 8]) {
        return Err(Broken::Data);
    }
    let Some(flags) = bytes.get(3) else { return Ok(None) };
    if flags & 0xe0 != 0 {
        return Err(Broken::Data);
    }
    let len = || {
        let mut len = 10;
        if flags & 4 != 0 {
            len += 2 + u16::from_le_bytes([*bytes.get(len)?, *bytes.get(len + 1)?]) as usize;
        }
        // The name of the file, and a comment.
        for flag in [8, 16] {
            if flags & flag != 0 {
                len += bytes.get(len..)?.iter().position(|byte| *byte == 0)? + 1;
            }
        }
        len += if flags & 2 != 0 { 2 } else { 0 };
        (len <= bytes.len()).then_some(len)
    };
    Ok(len())
}
