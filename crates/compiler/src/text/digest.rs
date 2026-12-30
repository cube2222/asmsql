//! `md5`, `sha1`, `sha256` and its relatives.
//!
//! A text is hashed in blocks of 64 or 128 bytes, one after the other. The last block is a copy that's filled up: with a 1, zeros, and how many bits the text has. The result is
//! text as well, with two hexadecimal digits for each byte.

use super::{TEXT_SLACK, TextVars, WorkSize, length, md5::Md5, sha1::Sha1, sha256::Sha256, sha512::Sha512, text_at};
use backend::{B16, BitRange, Builder, Cond, Mask, P, Q, Val, Var, X};
use std::array::from_fn;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DigestKind {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

/// Calls a generic function with the type for a kind.
macro_rules! of_kind {
    ($kind:expr, $function:ident($($argument:expr),*)) => {
        match $kind {
            DigestKind::Md5 => $function::<Md5>($($argument),*),
            DigestKind::Sha1 => $function::<Sha1>($($argument),*),
            DigestKind::Sha224 => $function::<Sha256<56>>($($argument),*),
            DigestKind::Sha256 => $function::<Sha256<64>>($($argument),*),
            DigestKind::Sha384 => $function::<Sha512<96>>($($argument),*),
            DigestKind::Sha512 => $function::<Sha512<128>>($($argument),*),
        }
    };
}

impl DigestKind {
    pub fn work_size(self, texts: usize) -> WorkSize {
        of_kind!(self, work_size(texts))
    }

    /// A simple version, for tests and constants.
    pub fn simple(self, text: &[u8]) -> Vec<u8> {
        of_kind!(self, simple(text))
    }

    /// Emits it for a single string. This starts new blocks. New strings go to `strings`, which moves on.
    pub fn emit(self, f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        of_kind!(self, emit(f, text, strings))
    }
}

/// A way to hash blocks, which keeps its state in registers.
pub trait Digest {
    /// The bytes of a block, and what the last one has for the length of the text.
    const BLOCK: usize;
    const LENGTH: usize;
    /// How many digits the result has. If the state has more, they're left out.
    const DIGITS: usize;
    /// Whether the first byte of a number has its lowest bits.
    const IS_LITTLE_ENDIAN: bool;

    /// The bytes of the state after all of these blocks.
    fn of_blocks<'a>(blocks: impl Iterator<Item = &'a [u8]>) -> Vec<u8>;

    /// Starts with a new text.
    fn new(f: &mut Builder) -> Self;

    fn add_block(&self, f: &mut Builder, block: Var<P>);

    /// The bytes of the result, 16 in each vector.
    fn finish(&self, f: &mut Builder) -> Vec<Val<B16>>;
}

fn simple<D: Digest>(text: &[u8]) -> Vec<u8> {
    let mut bytes = [text, &[0x80]].concat();
    bytes.resize((bytes.len() + D::LENGTH).next_multiple_of(D::BLOCK) - 8, 0);
    let bits = 8 * text.len() as u64;
    bytes.extend(if D::IS_LITTLE_ENDIAN { bits.to_le_bytes() } else { bits.to_be_bytes() });
    let state = D::of_blocks(bytes.chunks(D::BLOCK));
    state[..D::DIGITS / 2].iter().flat_map(|byte| format!("{byte:02x}").into_bytes()).collect()
}

fn work_size<D: Digest>(texts: usize) -> WorkSize {
    // After the last one, there's room for two blocks, which are only needed until its digits take their place. Zeros can go a bit further.
    WorkSize { strings: texts * D::DIGITS + 2 * D::BLOCK + 16, ..WorkSize::default() }
}

fn emit<D: Digest>(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let (start, len) = (text.start(f), length(f, text.first));
    let (at, len) = (f.variable(start), f.variable(len));
    let digest = D::new(f);
    let blocks = f.lsr_x(len, D::BLOCK.ilog2() as usize);
    let blocks = f.variable(blocks);
    let no = f.mov_x_imm(0);
    let has_last = f.variable(no);
    let (after, finish) = (f.label(), f.label());

    let next = f.place_here();
    f.branch_zero(blocks, after);
    digest.add_block(f, at);
    let more = f.add_p_imm(at, D::BLOCK);
    f.set(at, more);
    let fewer = f.sub_x_imm(blocks, 1);
    f.set(blocks, fewer);
    f.jump(next);

    f.place(after);
    f.branch_not_zero(has_last, finish);
    // What's left goes to where the digits will be. If there's no room for the length, it takes two blocks.
    let left = f.and_x_imm(len, Mask(BitRange { start: 0, len: D::BLOCK.ilog2() }));
    let zero = f.constant::<B16>([0; 16]);
    let end = f.add_p(strings, left);
    // It can only read this many bytes after the end. So if that's not enough for all of a block, there may be nothing in its second half, and something else goes there.
    for half in (0..D::BLOCK).step_by(TEXT_SLACK) {
        let (needed, there) = (f.constant::<X>(half as u64), f.add_p_imm(at, half));
        let from = f.select_p(left, Cond::AboveEq, needed, there, at.fixed());
        let bytes: [Val<Q>; TEXT_SLACK / 16] = from_fn(|i| f.ldr_q(from, 16 * i));
        bytes.into_iter().enumerate().for_each(|(i, bytes)| f.str_q(bytes, strings, half + 16 * i));
    }
    // All of the last block after the text, up to where its length goes.
    (0..(D::BLOCK + D::LENGTH - size_of::<u64>()).div_ceil(16)).for_each(|i| f.str_q(zero.cast::<Q>(), end, 16 * i));
    let first = f.mov_x_imm(0x80);
    f.strb(first, end, 0);
    let mut bits = f.lsl_x(len, 3);
    if !D::IS_LITTLE_ENDIAN {
        bits = f.rev_x(bits);
    }
    let (one, two) = (f.constant::<X>(1), f.constant::<X>(2));
    let room = f.constant::<X>((D::BLOCK - D::LENGTH) as u64);
    let count = f.select_x(left, Cond::Below, room, one, two);
    let end = f.lsl_x(count, D::BLOCK.ilog2() as usize);
    let end = f.add_p(strings, end);
    let end = f.sub_p_imm(end, size_of::<u64>());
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
