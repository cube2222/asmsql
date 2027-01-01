//! Generates a compressor for Snappy.
//!
//! The format is a sequence of literals, which are bytes as they are, and copies of earlier bytes. A table says where the same 4 bytes were last. Where nothing repeats, it
//! looks at fewer and fewer places, so that data that can't be compressed hardly takes any time. See the
//! [format](https://github.com/google/snappy/blob/main/format_description.txt).

use crate::generate::copy::copy;
use backend::{BitRange, Builder, Cond, Function, Label, Mask, P, Val, Var, X};
use std::mem::offset_of;

/// Offsets have at most 16 bits, so every block starts from nothing.
pub const SNAPPY_BLOCK: usize = 1 << 16;

/// How many places a compressor remembers.
pub const SNAPPY_PLACES: usize = 1 << BITS;
const BITS: usize = 14;

/// How much can be read after the input, and written after the output.
pub const SNAPPY_COMPRESSOR_SLACK: usize = 64;

/// The last bytes of a block are always left, because nothing that short is worth looking for.
const END: usize = 16;

/// Where a compressor is.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CompressorState {
    /// The start of the block and its end.
    pub input: *const u8,
    pub input_end: *const u8,
    /// How far it has come. Whoever calls it has to add the rest as a literal.
    pub done: *const u8,
    /// There has to be room for a sixth more than the block.
    pub output: *mut u8,
    /// Where each 4 bytes were last, by their hash. All of them have to be 0 for each block.
    pub places: *mut u16,
}

/// Compresses a block of at most [`SNAPPY_BLOCK`] bytes. Always returns 0. It must be possible to read and write [`SNAPPY_COMPRESSOR_SLACK`] bytes after both ends.
pub type CompressFn = unsafe extern "C" fn(*mut CompressorState) -> u64;

/// The longest copy.
const LONGEST: usize = 64;

struct Compressor {
    f: Builder,
    input: Var<P>,
    end: Var<P>,
    /// From here on, it doesn't look for copies.
    last: Var<P>,
    places: Var<P>,
    out: Var<P>,
    /// Everything before this is written.
    done: Var<P>,
    at: Var<P>,
    /// An earlier place that may have the same bytes.
    from: Var<P>,
}

pub fn snappy_compressor() -> Function {
    let mut f = Builder::new();
    let state = f.parameter::<P>();
    let [input, end, places, out] = [offset_of!(CompressorState, input), offset_of!(CompressorState, input_end), offset_of!(CompressorState, places), offset_of!(CompressorState, output)].map(|at| {
        let pointer = f.ldr_p(state, at);
        f.variable(pointer)
    });
    let (last, done, at) = (f.sub_p_imm(end, END), f.get(input), f.add_p_imm(input, 1));
    let (last, done, at, from) = (f.variable(last), f.variable(done), f.variable(at), f.uninitialized());
    let mut c = Compressor { f, input, end, last, places, out, done, at, from };
    let [search, found, matched, finish] = std::array::from_fn(|_| c.f.label());

    c.f.place(search);
    c.search(found, finish);
    c.f.place(found);
    c.literal();
    c.f.place(matched);
    c.copy(finish);
    // Right after a copy, there's often another one.
    let before = c.f.sub_p_imm(c.at, 1);
    let bytes = c.f.ldur_x(before, 0);
    let place = c.place(bytes);
    let before = c.f.distance(before, c.input);
    c.f.strh(before, place, 0);
    let bytes = c.f.lsr_x(bytes, 8);
    c.look_up(bytes, matched);
    step(&mut c.f, c.at, 1);
    c.f.jump(search);

    let Compressor { mut f, done, out, .. } = c;
    f.place(finish);
    f.str_p(done, state, offset_of!(CompressorState, done));
    f.str_p(out, state, offset_of!(CompressorState, output));
    let nothing = f.mov_x_imm(0);
    f.ret(nothing);
    f.finish()
}

fn step(f: &mut Builder, pointer: Var<P>, by: usize) {
    let next = f.add_p_imm(pointer, by);
    f.set(pointer, next);
}

impl Compressor {
    /// What's remembered for the first 4 of these bytes.
    fn place(&mut self, bytes: Val<X>) -> Val<P> {
        let f = &mut self.f;
        let multiplier = f.constant::<X>(0x1e35_a7bd);
        let hash = f.mul_w(bytes, multiplier);
        let slot = f.lsr_x(hash, 32 - BITS);
        f.add_p_scaled(self.places, slot, 1)
    }

    /// Goes to `found` if the same 4 bytes were there before. Remembers the current ones.
    fn look_up(&mut self, bytes: Val<X>, found: Label) {
        let place = self.place(bytes);
        let f = &mut self.f;
        let earlier = f.ldurh(place, 0);
        let now = f.distance(self.at, self.input);
        f.strh(now, place, 0);
        let from = f.add_p(self.input, earlier);
        f.set(self.from, from);
        let earlier = f.ldur_w(from, 0);
        let bytes = f.and_x_imm(bytes, Mask(BitRange { start: 0, len: 32 }));
        f.branch_x(earlier, Cond::Eq, bytes, found);
    }

    /// Looks for the next 4 bytes that were there before.
    fn search(&mut self, found: Label, finish: Label) {
        let start = self.f.constant::<X>(32);
        let tries = self.f.variable(start);
        let next = self.f.place_here();
        self.f.branch_p(self.at, Cond::AboveEq, self.last, finish);
        let bytes = self.f.ldur_w(self.at, 0);
        self.look_up(bytes, found);
        let f = &mut self.f;
        let by = f.lsr_x(tries, 5);
        let at = f.add_p(self.at, by);
        f.set(self.at, at);
        let more = f.add_x_imm(tries, 1);
        f.set(tries, more);
        f.jump(next);
    }

    /// Writes everything up to the current place as it is. That's at least one byte.
    fn literal(&mut self) {
        let f = &mut self.f;
        let [long, finished] = std::array::from_fn(|_| f.label());
        let len = f.distance(self.at, self.done);
        let less = f.sub_x_imm(len, 1);
        let (len, less) = (f.variable(len), f.variable(less));
        f.branch_x_imm(less, Cond::AboveEq, 60, long);
        let tag = f.lsl_x(less, 2);
        f.strb(tag, self.out, 0);
        step(f, self.out, 1);
        let bytes = f.ldr_q(self.done, 0);
        f.str_q(bytes, self.out, 0);
        let more = f.label();
        f.branch_x_imm(less, Cond::AboveEq, 16, more);
        let out = f.add_p(self.out, len);
        f.set(self.out, out);
        f.jump(finished);
        f.place(more);
        for at in [16, 32, 48] {
            let bytes = f.ldr_q(self.done, at);
            f.str_q(bytes, self.out, at);
        }
        let out = f.add_p(self.out, len);
        f.set(self.out, out);
        f.jump(finished);

        f.place(long);
        // With one or two bytes for the length, after the tag.
        let one = f.compare_x_imm(less, Cond::Below, 256);
        let tag = f.constant::<X>(61 << 2);
        let four = f.lsl_x(one, 2);
        let tag = f.sub_x(tag, four);
        let len_after = f.lsl_x(less, 8);
        let tag = f.orr_x(tag, len_after);
        f.str_w(tag, self.out, 0);
        let three = f.constant::<X>(3);
        let size = f.sub_x(three, one);
        let out = f.add_p(self.out, size);
        f.set(self.out, out);
        let (from, to, left) = (f.get(self.done), f.get(self.out), f.get(len));
        copy(f, from, to, left);
        let out = f.add_p(self.out, len);
        f.set(self.out, out);
        f.place(finished);
    }

    /// Writes everything that's the same from both places on, and goes on after it. 4 bytes are the same in any case.
    fn copy(&mut self, finish: Label) {
        let f = &mut self.f;
        let [different, found, long, write] = std::array::from_fn(|_| f.label());
        let (next, from) = (f.add_p_imm(self.at, 4), f.add_p_imm(self.from, 4));
        let (next, from) = (f.variable(next), f.variable(from));
        // Most copies are short, and the next one has to wait until the length is known. That takes longer with SIMD.
        let short = f.label();
        let (a, b) = (f.ldur_x(next, 0), f.ldur_x(from, 0));
        let bits = f.eor_x(a, b);
        let bits = f.variable(bits);
        f.branch_not_zero(bits, short);
        step(f, next, 8);
        step(f, from, 8);
        let more = f.place_here();
        let (a, b) = (f.ldr_q(next, 0), f.ldr_q(from, 0));
        let same = f.cmeq_16b(a.cast(), b.cast());
        // 4 bits for each of them.
        let same = f.nibbles_16b(same);
        let (same, all) = (f.fmov_x_d(same), f.constant::<X>(u64::MAX));
        let others = f.eor_x(same, all);
        let others = f.variable(others);
        f.branch_not_zero(others, different);
        step(f, next, 16);
        step(f, from, 16);
        f.branch_p(next, Cond::Below, self.end, more);
        f.jump(found);
        f.place(different);
        let first = f.trailing_zeros_x(others);
        let bytes = f.lsr_x(first, 2);
        let place = f.add_p(next, bytes);
        f.set(next, place);
        f.jump(found);
        f.place(short);
        let first = f.trailing_zeros_x(bits);
        let bytes = f.lsr_x(first, 3);
        let place = f.add_p(next, bytes);
        f.set(next, place);

        f.place(found);
        // What comes after the end can be the same by chance.
        let (len, most) = (f.distance(next, self.at), f.distance(self.end, self.at));
        let len = f.select_x(len, Cond::Above, most, most, len);
        let (len, offset) = (f.variable(len), f.distance(self.at, self.from));
        let offset = f.variable(offset);
        let at = f.add_p(self.at, len);
        f.set(self.at, at);
        f.set(self.done, at);
        f.branch_x_imm(len, Cond::Above, LONGEST, long);

        f.place(write);
        let (is_short, is_near) = (f.compare_x_imm(len, Cond::Below, 12), f.compare_x_imm(offset, Cond::Below, 2048));
        let is_short = f.and_x(is_short, is_near);
        // Two bytes: the last 8 bits of the offset, then the first 3, the length less 4 in 3 bits, and a 1.
        let (low, high) = (f.lsl_x(offset, 8), f.lsr_x(offset, 8));
        let (low, high) = (f.and_x_imm(low, Mask(BitRange { start: 8, len: 8 })), f.lsl_x(high, 5));
        let less = f.sub_x_imm(len, 4);
        let less = f.lsl_x(less, 2);
        let short = f.orr_x(low, high);
        let short = f.orr_x(short, less);
        let short = f.add_x_imm(short, 1);
        // Three bytes: all bits of the offset, the length less 1 in 6 bits, and a 2.
        let (high, less) = (f.lsl_x(offset, 8), f.sub_x_imm(len, 1));
        let less = f.lsl_x(less, 2);
        let usual = f.orr_x(high, less);
        let usual = f.add_x_imm(usual, 2);
        let zero = f.constant::<X>(0);
        let tag = f.select_x(is_short, Cond::Ne, zero, short, usual);
        f.str_w(tag, self.out, 0);
        let three = f.constant::<X>(3);
        let size = f.sub_x(three, is_short);
        let out = f.add_p(self.out, size);
        f.set(self.out, out);
        f.branch_p(self.at, Cond::AboveEq, self.last, finish);
        let after = f.label();
        f.jump(after);

        // Several copies, of which the last one also has at least 4 bytes.
        f.place(long);
        let sixty = f.constant::<X>(60);
        let (least, all) = (f.constant::<X>(68), f.constant::<X>(LONGEST as u64));
        let now = f.select_x(len, Cond::Below, least, sixty, all);
        let (rest, less) = (f.sub_x(len, now), f.sub_x_imm(now, 1));
        let (less, high) = (f.lsl_x(less, 2), f.lsl_x(offset, 8));
        let tag = f.orr_x(high, less);
        let tag = f.add_x_imm(tag, 2);
        f.str_w(tag, self.out, 0);
        step(f, self.out, 3);
        f.set(len, rest);
        f.branch_x_imm(len, Cond::Above, LONGEST, long);
        f.jump(write);
        f.place(after);
    }
}
