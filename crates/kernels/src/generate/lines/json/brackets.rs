//! Marks what's needed to find out where objects start and end, for files that don't have one in each line:
//!
//! ```text
//! file       [⏎··{"a":·["}"],⏎···"b":·2}⏎]
//! opening    1···1·····1··················     also in strings
//! closing    ···········1·1·············1·1
//! strings    ·····11···11·······11········     from the first quote to the one before the last
//! breaks     ·1·············1···········1
//! ```
//!
//! A piece of a file can start within a string, and only what comes before says whether it does. If so, everything that seemed to be in a
//! string is outside, and the other way round. So this counts brackets for both.
//!
//! It also copies the file, with spaces instead of line breaks. After that, it only takes a few changes until there's one object in each line.

use super::tokens::{BLOCK, any, bits, is, load, without_escaped};
use backend::{B16, Builder, D2, Function, P, S4, Val, Var, X};
use std::{array::from_fn, mem::offset_of};

/// The marks of 64 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockMarks {
    pub opening: u64,
    pub closing: u64,
    pub strings: u64,
    pub breaks: u64,
}

/// Where the bytes are, and what's known about them.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Brackets {
    /// How many brackets were opened and closed outside of strings, and anywhere. What a single call adds has 32 bits.
    pub outside: [u64; 2],
    pub all: [u64; 2],
    /// Whole blocks, and where to copy them to, which can be the same place.
    pub bytes: *const u8,
    pub text: *mut u8,
    pub marks: *mut BlockMarks,
    /// All bits are set if the next byte is in a string, and otherwise none.
    pub in_string: u64,
    /// 1 if the next byte is escaped.
    pub is_escaped: u64,
    /// Not 0 if there's a line break in a string, and if there's one outside.
    pub breaks_in: u64,
    pub breaks_outside: u64,
}

/// Goes through this many blocks (at least one). Always returns 0.
pub type BracketsFn = unsafe extern "C" fn(*mut Brackets, usize) -> u64;

pub fn brackets() -> Function {
    let mut f = Builder::new();
    let (state, count) = (f.parameter::<P>(), f.parameter::<X>());
    let [bytes, text, marks] = [offset_of!(Brackets, bytes), offset_of!(Brackets, text), offset_of!(Brackets, marks)].map(|offset| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    });
    let numbers = [offset_of!(Brackets, in_string), offset_of!(Brackets, is_escaped), offset_of!(Brackets, breaks_in), offset_of!(Brackets, breaks_outside)];
    let [in_string, is_escaped, breaks_in, breaks_outside] = numbers.map(|offset| {
        let number = f.ldr_x(state, offset);
        f.variable(number)
    });
    let [outside, all]: [Var<S4>; 2] = from_fn(|_| {
        let zero = f.constant::<S4>([0; 4]);
        f.variable(zero)
    });
    let left = f.variable(count.fixed());
    let (has_escapes, done) = (f.label(), f.label());
    let next = f.place_here();
    for escapes in [false, true] {
        f.set_rare(escapes);
        if escapes {
            f.place(has_escapes);
        }
        let block = load(&mut f, bytes.fixed());
        let slashes = is(&mut f, block, b'\\');
        if !escapes {
            let any = any(&mut f, slashes);
            let any = f.orr_x(any, is_escaped);
            f.branch_not_zero(any, has_escapes);
        }
        // The brackets of both kinds only differ in this bit.
        let bit = f.constant::<B16>([b'[' ^ b'{'; 16]);
        let folded = block.map(|bytes| f.orr(bytes, bit));
        let hits = [is(&mut f, folded, b'{'), is(&mut f, folded, b'}'), is(&mut f, block, b'"'), is(&mut f, block, b'\n')];
        let places = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
        let halves = hits.map(|hits| {
            let [a, b, c, d] = hits.map(|hits| f.and(hits, places));
            let (low, high) = (f.addp_16b(a, b), f.addp_16b(c, d));
            f.addp_16b(low, high)
        });
        let brackets = f.addp_16b(halves[0], halves[1]);
        let others = f.addp_16b(halves[2], halves[3]);
        let spaces = f.constant::<B16>([b' '; 16]);
        let copied: [Val<B16>; 4] = from_fn(|i| f.bsl_q(hits[3][i], spaces, block[i]).cast());
        f.stp_q(copied[0], copied[1], text, 0);
        f.stp_q(copied[2], copied[3], text, 32);

        let quotes = f.fmov_x_d(others.cast());
        let breaks = f.umov_x_high(others.cast());
        let quotes = if escapes {
            let slashes = bits(&mut f, slashes);
            without_escaped(&mut f, quotes, slashes, is_escaped)
        } else {
            quotes
        };
        // An odd number of quotes up to here means that it's in a string, or that it isn't if this has started in one.
        let ones = f.constant(u64::MAX);
        let quotes = f.fmov_d_x(quotes);
        let odd = f.pmull_1q(quotes, ones);
        let odd = f.fmov_x_d(odd.cast());
        let strings = f.eor_x(odd, in_string);
        let last = f.asr_x(strings, 63);
        f.set(in_string, last);
        let (within, without) = (f.and_x(breaks, strings), f.bic_x(breaks, strings));
        for (all, some) in [(breaks_in, within), (breaks_outside, without)] {
            let some = f.orr_x(all, some);
            f.set(all, some);
        }

        let both = f.dup_2d(strings);
        let real = f.bic_q(brackets, both);
        let one = f.constant::<B16>([1; 16]);
        for (sum, brackets) in [(outside, real.cast()), (all, brackets)] {
            let counts = f.cnt_16b(brackets);
            let more = f.udot_4s(sum, counts, one);
            f.set(sum, more);
        }
        f.str_q(brackets, marks, offset_of!(BlockMarks, opening));
        f.stp_x(strings, breaks, marks, offset_of!(BlockMarks, strings));

        for (pointer, by) in [(bytes, BLOCK), (text, BLOCK), (marks, size_of::<BlockMarks>())] {
            let after = f.add_p_imm(pointer, by);
            f.set(pointer, after);
        }
        let fewer = f.sub_x_imm(left, 1);
        f.set(left, fewer);
        f.branch_not_zero(left, next);
        f.jump(done);
    }
    f.set_rare(false);

    f.place(done);
    for (offset, number) in numbers.into_iter().zip([in_string, is_escaped, breaks_in, breaks_outside]) {
        f.str_x(number, state, offset);
    }
    for (offset, sum) in [(offset_of!(Brackets, outside), outside), (offset_of!(Brackets, all), all)] {
        let sum = f.uaddlp_2d(sum);
        let before: Val<D2> = f.ldr_q(state, offset).cast();
        let sum = f.add_2d(sum, before);
        f.str_q(sum, state, offset);
    }
    let zero = f.mov_x_imm(0);
    f.ret(zero);
    f.finish()
}
