//! Kernels that decompress DEFLATE, the format in gzip, zlib and some Parquet files. ([RFC 1951](https://www.rfc-editor.org/rfc/rfc1951))
//!
//! It has literals, and copies of what came shortly before, each with codes of 1 to 15 bits. In files with text, CSV or JSON, more than 90% of all bytes come from copies. What takes
//! time in other decoders is that no CPU can guess what comes next: a literal or a copy, and how long it is. So there are two steps here:
//!
//! ```text
//! bits    ─ decode ─→  tokens    "a", then 12 bytes from 340 before
//!                                nothing, then 5 bytes from 17 before
//!         ─ copy ───→  bytes
//! ```
//!
//! 1. **[Decoding](decoder)** makes a [token](Token) of 8 bytes in each step, without any branch. It always looks up a distance, and leaves it out if there's no copy. Most of the time is
//!    waiting for these lookups. So it goes through several places of a block at once. All but the first one are guesses, but codes fall into step on their own, usually after 5 to 20 of
//!    them. From the first place on that the part before also gets to, everything is right.
//! 2. **[Copying](copier)** is the only step that needs the output before.
//! 3. **[Tracing](tracer)** does the same with 16 bits for each byte, if nobody knows yet what the output before is. That says where the last bytes come from, and that's all that the next
//!    thread needs to go on.

mod copy;
mod decode;
mod trace;

pub use copy::{COPY_SLACK, Copier, CopyFn, Copying, copier};
pub use decode::{DecodeFn, Decoding, PARTS, decoder};
pub use trace::{TRACE_SLACK, TraceFn, Tracing, tracer};

use backend::BitRange;

/// How many bits can select an entry in the first table for literals and lengths, at least and at most. It has to fit into the L1 cache, because compressed bits need all entries equally
/// often.
pub const SYMBOL_BITS: std::ops::RangeInclusive<u32> = 9..=12;
/// The same for distances.
pub const DISTANCE_BITS: std::ops::RangeInclusive<u32> = 7..=9;

/// The longest code.
pub const MOST_BITS: usize = 15;

/// How far back copies can be, and how long.
pub const WINDOW: usize = 32 << 10;
pub const LONGEST: usize = 258;

/// The most bytes that a token stands for.
pub const LONGEST_TOKEN: usize = 3 + LONGEST;

/// Up to three literals, and then a copy, unless its length is 0:
///
/// ```text
/// bits 0 to 15    the distance
/// bit 16          whether the distance isn't in the first table
/// bit 17          whether the symbol isn't in the first table, or it's the end of a block
/// bits 18 to 41   the literals
/// bits 42 to 43   how many
/// bits 44 to 52   the length of the copy
/// bits 53 to 63   the lowest bits of the place where it starts
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Token(pub u64);

const LITERALS: u32 = 18;
const COUNT: BitRange = BitRange { start: 42, len: 2 };
const LENGTH: BitRange = BitRange { start: 44, len: 9 };
const PLACE: u32 = 53;
/// Both bits that say that something is missing.
const MISSING: BitRange = BitRange { start: 16, len: 2 };
const MISSING_DISTANCE: BitRange = BitRange { start: 16, len: 1 };
const MISSING_SYMBOL: BitRange = BitRange { start: 17, len: 1 };

impl Token {
    pub fn literals(self) -> [u8; 3] {
        let bytes = (self.0 >> LITERALS).to_le_bytes();
        [bytes[0], bytes[1], bytes[2]]
    }

    pub fn count(self) -> usize {
        COUNT.of(self.0) as usize
    }

    pub fn length(self) -> usize {
        LENGTH.of(self.0) as usize
    }

    pub fn distance(self) -> usize {
        (self.0 & 0xffff) as usize
    }

    /// The lowest bits of the place where it starts.
    pub fn place(self) -> u64 {
        self.0 >> PLACE
    }

    /// The same place without anything there.
    pub fn without(self) -> Token {
        Token(self.place() << PLACE)
    }

    /// How many bits come between the start of this token and the start of one after it, if that's less than [`PLACES`](Self::PLACES).
    pub fn bits_until(self, after: Token) -> u64 {
        after.place().wrapping_sub(self.place()) % Self::PLACES
    }

    pub const PLACES: u64 = 1 << (64 - PLACE);

    /// How many bytes it stands for.
    pub fn len(self) -> usize {
        self.count() + self.length()
    }

    /// Whether the kernel couldn't decode it. If it's the end of a block, how many bits that takes.
    pub fn missing(self) -> Option<Missing> {
        if self.0 >> MISSING_SYMBOL.start & 1 == 1 {
            return Some(if self.0 & field(IS_END, 1) != 0 { Missing::End { bits: END_BITS.of(self.0) as u32 } } else { Missing::Broken });
        }
        // Without a copy, it doesn't need one.
        (self.0 >> MISSING_DISTANCE.start & 1 == 1).then_some(Missing::Broken)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    End { bits: u32 },
    /// No code starts like that.
    Broken,
}

/// In a symbol that isn't in the first table: where its second table starts, and how many bits select one of the entries there. Or how long the code for the end of a block is.
const SECOND_START: BitRange = BitRange { start: 18, len: 13 };
const SECOND_BITS: BitRange = BitRange { start: 31, len: 4 };
const END_BITS: BitRange = BitRange { start: 35, len: 4 };
const IS_END: BitRange = BitRange { start: 39, len: 1 };

/// The same for a distance.
const SECOND_DISTANCE_START: BitRange = BitRange { start: 0, len: 10 };
const SECOND_DISTANCE_BITS: BitRange = BitRange { start: 10, len: 4 };

/// What the next bits stand for, as a literal, a length, or two or three symbols. It's a token without its distance, but uses the bits around it as well:
///
/// ```text
/// bits 0 to 7     how many bits all of it takes, with the additional ones of a length
/// bits 8 to 13    how many of them come before the additional ones
/// bits 54 to 58   all of them are set if there's a copy
/// bits 59 to 63   as many of these are set as there are additional bits
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct Symbol(pub u64);

const COPY_MASK: BitRange = BitRange { start: 54, len: 5 };
const EXTRA_MASK: BitRange = BitRange { start: 59, len: 5 };

const fn field(range: BitRange, value: u64) -> u64 {
    value << range.start
}

impl Symbol {
    /// No code starts like that.
    pub const BROKEN: Symbol = Symbol(field(MISSING_SYMBOL, 1));

    pub const fn literal(byte: u8) -> Symbol {
        Symbol((byte as u64) << LITERALS | field(COUNT, 1))
    }

    /// The smallest length, and how many additional bits there are.
    pub const fn length(smallest: usize, more: u32) -> Symbol {
        Symbol(field(LENGTH, smallest as u64) | field(COPY_MASK, 31) | field(EXTRA_MASK, (1 << more) - 1) | more as u64)
    }

    pub const fn end() -> Symbol {
        // The number of bits comes with the code.
        Symbol(field(MISSING_SYMBOL, 1) | field(IS_END, 1))
    }

    /// Where a second table is, whose entries are selected by this many of the bits after the first ones.
    pub const fn second(start: usize, bits: u32) -> Symbol {
        Symbol(field(MISSING_SYMBOL, 1) | field(SECOND_START, start as u64) | field(SECOND_BITS, bits as u64))
    }

    /// The same with a code of this many bits.
    pub const fn with_code(self, bits: u32) -> Symbol {
        if !self.is_missing() {
            Symbol(self.0 + (bits as u64) + ((bits as u64) << 8))
        } else if self.0 & field(IS_END, 1) != 0 {
            Symbol(self.0 | field(END_BITS, bits as u64))
        } else {
            self
        }
    }

    pub const fn is_missing(self) -> bool {
        self.0 & field(MISSING_SYMBOL, 1) != 0
    }

    /// Whether it's only literals.
    pub const fn is_literal(self) -> bool {
        self.0 & (field(MISSING_SYMBOL, 1) | field(COPY_MASK, 1)) == 0
    }

    /// How many bits its codes have.
    pub const fn code_bits(self) -> u32 {
        (self.0 >> 8 & 63) as u32
    }

    /// Literals, and then another symbol.
    #[inline(always)]
    pub const fn then(self, next: Symbol) -> Symbol {
        const ALL_LITERALS: u64 = 0xff_ffff << LITERALS;
        Symbol(self.0 + (next.0 & !ALL_LITERALS) + ((next.0 & ALL_LITERALS) << (8 * (self.0 >> COUNT.start & 3))))
    }
}

/// What the next bits stand for if a distance comes there:
///
/// ```text
/// bits 0 to 7     how many bits all of it takes
/// bits 8 to 13    how many of them are its code
/// bits 16 to 31   the smallest distance, or where a second table is
/// bit 32          whether it isn't in this table
/// bits 51 to 63   as many of these are set as there are additional bits
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct Distance(pub u64);

const EXTRA_DISTANCE_MASK: u32 = 51;

impl Distance {
    pub const BROKEN: Distance = Distance(field(MISSING_DISTANCE, 1) << 16);

    pub const fn new(smallest: usize, more: u32) -> Distance {
        Distance((smallest as u64) << 16 | ((1 << more) - 1) << EXTRA_DISTANCE_MASK | more as u64)
    }

    pub const fn second(start: usize, bits: u32) -> Distance {
        Distance((field(MISSING_DISTANCE, 1) | field(SECOND_DISTANCE_START, start as u64) | field(SECOND_DISTANCE_BITS, bits as u64)) << 16)
    }

    pub const fn with_code(self, bits: u32) -> Distance {
        Distance(self.0 + bits as u64 + ((bits as u64) << 8))
    }
}

const fn bits(start: u32, len: u32) -> BitRange {
    BitRange { start, len }
}
