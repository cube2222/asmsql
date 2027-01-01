//! Decodes sequences.
//!
//! Each of a sequence's three numbers has a table. An entry of it gives the number, or its smallest value and how many bits to add, and
//! which entries can come next. The bits of all of them are next to each other, and are read backwards from the end of the stream:
//!
//! ```text
//! offset, length, literals   the bits to add to each number
//! literals, length, offset   the bits to add to the next entries
//! ```

use super::bits;
use backend::{BitRange, Builder, Cond, Function, Mask, P, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// The most blocks whose sequences can be decoded at once.
pub const LANES: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sequence {
    pub literals: u32,
    /// How many bytes to copy after that.
    pub len: u32,
    /// How far they are away, plus 3, or which of the last three distances it is.
    pub offset: u32,
}

/// Where decoding a block is.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Lane {
    /// 7 bytes before the start of the stream. The bytes from here on have to be readable.
    pub stream: *const u8,
    /// How many bits are left.
    pub left: u64,
    /// The next entries for the literals, the length and the offset, by number.
    pub states: [u64; 3],
    pub output: *mut Sequence,
}

/// An entry of a table, which fits into 64 bits:
///
/// | Bits | |
/// |---|---|
/// | 0-5 | how many bits to add to the next entry |
/// | 6-11 | how many bits to add to the number |
/// | 12-18 | both together |
/// | 19-47 | the smallest value of the number |
/// | 48-63 | the first possible next entry |
///
/// The first three can be added up for three entries.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(transparent)]
pub struct Entry(pub u64);

const EXTRA: BitRange = bits(6, 6);
const TOTAL: BitRange = bits(12, 7);
const BASE: BitRange = bits(19, 29);
const NEXT: usize = 48;

impl Entry {
    /// For numbers from `base` on, with this many bits to add. The next entry still has to be added.
    pub const fn new(base: u32, extra: u32) -> Self {
        Entry((extra as u64) << EXTRA.start | (extra as u64) << TOTAL.start | (base as u64) << BASE.start)
    }

    pub const fn with_next(self, first: usize, bits: u32) -> Self {
        Entry(self.0 + ((first as u64) << NEXT | (bits as u64) << TOTAL.start | bits as u64))
    }

    pub const fn next(self) -> u64 {
        self.0 >> NEXT
    }

    pub const fn next_bits(self) -> u64 {
        self.0 & 0x3f
    }

    pub const fn base(self) -> u32 {
        (self.0 >> BASE.start) as u32 & ((1 << BASE.len) - 1)
    }

    pub const fn extra(self) -> u64 {
        self.0 >> EXTRA.start & 0x3f
    }
}

/// Decodes `count` sequences of each lane, but stops before one that takes more than [`MOST_BITS`], or more than are left. Lanes that come before it are one
/// ahead then. The last sequence of a block isn't followed by the bits for the next entries, so that's up to the caller.
pub type SequencesFn = unsafe extern "C" fn(states: *const Entry, lanes: *mut Lane, count: usize) -> u64;

/// How many bits are always valid after loading 64 of them from the byte that has the next one.
const MOST_BITS: usize = 56;

struct Registers {
    stream: Var<P>,
    left: Var<X>,
    states: [Var<X>; 3],
    output: Var<P>,
}

/// The kernel for this many lanes.
pub fn sequences(lanes: usize) -> Function {
    let mut f = Builder::new();
    let (tables, state, count) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<X>());
    let at = |lane: usize, field: usize| lane * size_of::<Lane>() + field;
    let state_at = |lane: usize, number: usize| at(lane, offset_of!(Lane, states) + number * 8);
    let lanes: Vec<Registers> = (0..lanes)
        .map(|i| {
            let stream = f.ldr_p(state, at(i, offset_of!(Lane, stream)));
            let output = f.ldr_p(state, at(i, offset_of!(Lane, output)));
            let left = f.ldr_x(state, at(i, offset_of!(Lane, left)));
            let states = from_fn(|number| {
                let state = f.ldr_x(state, state_at(i, number));
                f.variable(state)
            });
            Registers { stream: f.variable(stream), left: f.variable(left), states, output: f.variable(output) }
        })
        .collect();
    let ones = f.constant::<X>(u64::MAX);
    let done = f.label();

    let start = f.place_here();
    for lane in &lanes {
        one(&mut f, tables, lane, ones, done);
    }
    let left = f.sub_x_imm(count, 1);
    f.set(count, left);
    f.branch_not_zero(count, start);

    f.place(done);
    for (i, lane) in lanes.iter().enumerate() {
        f.str_x(lane.left, state, at(i, offset_of!(Lane, left)));
        f.str_p(lane.output, state, at(i, offset_of!(Lane, output)));
        for (number, value) in lane.states.iter().enumerate() {
            f.str_x(*value, state, state_at(i, number));
        }
    }
    let zero = f.mov_x_imm(0);
    f.ret(zero);
    f.finish()
}

/// Decodes a sequence, or jumps to `stuck` without changing anything.
fn one(f: &mut Builder, tables: Var<P>, lane: &Registers, ones: Val<X>, stuck: backend::Label) {
    let entries = lane.states.map(|state| f.ldr_x_at(tables, state));
    let [literals, len, offset] = entries;
    let sum = f.add_x(literals, len);
    let sum = f.add_x(sum, offset);
    let total = f.ubfx_x(sum, TOTAL);
    f.branch_x_imm(total, Cond::Above, MOST_BITS, stuck);
    f.branch_x(total, Cond::Above, lane.left, stuck);

    // The byte with the next bit is the highest one. In it, `left % 8` bits are left.
    let byte = f.lsr_x(lane.left, 3);
    let word = f.ldr_x_byte(lane.stream, byte);
    let end = f.orr_x_imm(lane.left, Mask(bits(3, 3)));
    let shift = f.sub_x(end, total);
    let left = f.sub_x(lane.left, total);
    f.set(lane.left, left);

    // From here on, the bits that are needed next are the lowest ones. That's the opposite of the order that they are stored in.
    let mut rest = f.lsr_x_by(word, shift);
    let mut low = |f: &mut Builder, count: Val<X>| {
        let mask = f.lsl_x_by(ones, count);
        let value = f.bic_x(rest, mask);
        rest = f.lsr_x_by(rest, count);
        value
    };
    for (state, entry) in [(2, offset), (1, len), (0, literals)] {
        // The number of bits is at the bottom, and shifts only look at 6 bits.
        let value = low(f, entry);
        let next = f.add_x_lsr(value, entry, NEXT);
        f.set(lane.states[state], next);
    }
    let [literals, len, offset] = entries.map(|entry| {
        let extra = f.lsr_x(entry, EXTRA.start as usize);
        let value = low(f, extra);
        let base = f.ubfx_x(entry, BASE);
        f.add_x(value, base)
    });
    f.stp_w(literals, len, lane.output, offset_of!(Sequence, literals));
    f.str_w(offset, lane.output, offset_of!(Sequence, offset));
    let next = f.add_p_imm(lane.output, size_of::<Sequence>());
    f.set(lane.output, next);
}
