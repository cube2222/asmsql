//! What `md5` and `sha256` have in common.
//!
//! A text is hashed in blocks of 64 bytes, one after the other. The last block is a copy that's filled up: with a 1, zeros, and how many bits the text has. The result is
//! text as well, with two hexadecimal digits for each byte.

use super::{TextVars, WorkSize, length, text_at};
use backend::{B16, BitRange, Builder, Cond, Mask, P, Q, Val, Var, X};
use std::array::from_fn;

pub const BLOCK: usize = 64;
/// What the last one says about the text's length.
const LENGTH: usize = 8;

/// A way to hash blocks, which keeps its state in registers.
pub trait Digest {
    /// How many digits the result has.
    const DIGITS: usize;
    /// Whether the first byte of a number has its lowest bits.
    const IS_LITTLE_ENDIAN: bool;

    /// Starts with a new text.
    fn new(f: &mut Builder) -> Self;

    fn add_block(&self, f: &mut Builder, block: Var<P>);

    /// The bytes of the result, 16 in each vector.
    fn finish(&self, f: &mut Builder) -> Vec<Val<B16>>;
}

/// All blocks of a text, for simple versions.
pub fn blocks<D: Digest>(text: &[u8]) -> Vec<[u8; BLOCK]> {
    let mut bytes = [text, &[0x80]].concat();
    bytes.resize((bytes.len() + LENGTH).next_multiple_of(BLOCK) - LENGTH, 0);
    let bits = 8 * text.len() as u64;
    bytes.extend(if D::IS_LITTLE_ENDIAN { bits.to_le_bytes() } else { bits.to_be_bytes() });
    bytes.as_chunks().0.to_vec()
}

pub fn to_digits(bytes: impl Iterator<Item = u8>) -> Vec<u8> {
    bytes.flat_map(|byte| format!("{byte:02x}").into_bytes()).collect()
}

pub fn work_size<D: Digest>(lens: impl Iterator<Item = usize>) -> WorkSize {
    // After the last one, there's room for two blocks, which are only needed until its digits take their place.
    WorkSize { strings: lens.map(|_| D::DIGITS).sum::<usize>() + 2 * BLOCK, ..WorkSize::default() }
}

/// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
pub fn emit<D: Digest>(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (at, len) = (f.variable(start), f.variable(len));
    let digest = D::new(f);
    let blocks = f.lsr_x(len, BLOCK.ilog2() as usize);
    let blocks = f.variable(blocks);
    let no = f.mov_x_imm(0);
    let has_last = f.variable(no);
    let (after, finish) = (f.label(), f.label());

    let next = f.place_here();
    f.branch_zero(blocks, after);
    digest.add_block(f, at);
    let more = f.add_p_imm(at, BLOCK);
    f.set(at, more);
    let fewer = f.sub_x_imm(blocks, 1);
    f.set(blocks, fewer);
    f.jump(next);

    f.place(after);
    f.branch_not_zero(has_last, finish);
    // What's left goes to where the digits will be. If there's no room for the length, it takes two blocks.
    let left = f.and_x_imm(len, Mask(BitRange { start: 0, len: BLOCK.ilog2() }));
    let zero = f.constant::<B16>([0; 16]);
    let bytes: [Val<Q>; 4] = from_fn(|i| f.ldr_q(at, 16 * i));
    (0..4).for_each(|i| f.str_q(bytes[i], strings, 16 * i));
    let end = f.add_p(strings, left);
    (0..4).for_each(|i| f.str_q(zero.cast::<Q>(), end, 16 * i));
    let first = f.mov_x_imm(0x80);
    f.strb(first, end, 0);
    let mut bits = f.lsl_x(len, 3);
    if !D::IS_LITTLE_ENDIAN {
        bits = f.rev_x(bits);
    }
    let (one, two) = (f.constant::<X>(1), f.constant::<X>(2));
    let room = f.constant::<X>((BLOCK - LENGTH) as u64);
    let count = f.select_x(left, Cond::Below, room, one, two);
    let end = f.lsl_x(count, BLOCK.ilog2() as usize);
    let end = f.add_p(strings, end);
    let end = f.sub_p_imm(end, LENGTH);
    f.str_x(bits, end, 0);
    let from = f.get(strings);
    f.set(at, from);
    f.set(blocks, count);
    let yes = f.mov_x_imm(1);
    f.set(has_last, yes);
    f.jump(next);

    f.place(finish);
    let bytes = digest.finish(f);
    write_digits(f, &bytes, strings);
    let digits = f.constant::<X>(D::DIGITS as u64);
    let result = text_at(f, digits, strings.fixed());
    let after = f.add_p_imm(strings, D::DIGITS);
    f.set(strings, after);
    result
}

fn write_digits(f: &mut Builder, bytes: &[Val<B16>], to: Var<P>) {
    let (digits, low_bits) = (f.constant::<B16>(*b"0123456789abcdef"), f.constant::<B16>([0x0f; 16]));
    for (number, bytes) in bytes.iter().enumerate() {
        let halves = [f.ushr_16b(*bytes, 4), f.and::<B16>(*bytes, low_bits)];
        let [first, second] = halves.map(|half| f.tbl_16b(digits, half));
        let both = [f.zip1_16b(first, second), f.zip2_16b(first, second)];
        both.into_iter().enumerate().for_each(|(half, both)| f.str_q(both.cast::<Q>(), to, 16 * (2 * number + half)));
    }
}
