//! Decodes literals with Huffman codes.
//!
//! The literals of a block are usually in four streams, which can be decoded independently of each other. In each of them, a code can
//! only be found after the one before, which takes 6 cycles. That's enough time for one from eight streams.

use super::bits;
use backend::{Builder, Function, Mask, P, Val, Var, X};
use std::mem::offset_of;

/// How many symbols are decoded in each round, and from each stream. Codes have up to 11 bits, and 57 are always there.
pub const SYMBOLS: usize = 5;

/// How many symbols are between the output of one stream and the next.
pub const STRIDE: usize = 512;

/// Where a stream is, which is read backwards.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Stream {
    /// The next bits, starting at the highest one. The lowest one that is set marks their end.
    pub bits: u64,
    /// Where they were loaded from. The ones that were used already are included.
    pub at: *const u8,
}

/// Four streams with the same codes.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Huffman {
    /// For each number that the next bits can be, how many of them the first code has, and in the byte above that, its symbol.
    pub codes: *const u16,
    /// By how much to shift the next bits to get that number.
    pub shift: u64,
    pub streams: [Stream; 4],
}

/// Decodes this many rounds for all streams, and writes what `codes` has for each symbol to `output`. Stops being correct after the end
/// of a stream, but only reads up to 7 bytes for each round before its start.
pub type HuffmanFn = unsafe extern "C" fn(*mut Huffman, output: *mut u16, rounds: usize) -> u64;

struct Registers {
    codes: Var<P>,
    shift: Var<X>,
    bits: Var<X>,
    at: Var<P>,
}

/// The kernel for the streams of this many blocks.
pub fn huffman(blocks: usize) -> Function {
    let mut f = Builder::new();
    let (state, output, rounds) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<X>());
    let place = |stream: usize| stream / 4 * size_of::<Huffman>() + offset_of!(Huffman, streams) + stream % 4 * size_of::<Stream>();
    let mut streams = vec![];
    for block in 0..blocks {
        let codes = f.ldr_p(state, block * size_of::<Huffman>() + offset_of!(Huffman, codes));
        let shift = f.ldr_x(state, block * size_of::<Huffman>() + offset_of!(Huffman, shift));
        let (codes, shift) = (f.variable(codes), f.variable(shift));
        for stream in 0..4 {
            let bits = f.ldr_x(state, place(block * 4 + stream) + offset_of!(Stream, bits));
            let at = f.ldr_p(state, place(block * 4 + stream) + offset_of!(Stream, at));
            streams.push(Registers { codes, shift, bits: f.variable(bits), at: f.variable(at) });
        }
    }

    let start = f.place_here();
    // All symbols of a stream come after each other, because CPUs are much slower at storing to eight places in turns.
    for (i, stream) in streams.iter().enumerate() {
        for symbol in 0..SYMBOLS {
            let number = f.lsr_x_by(stream.bits, stream.shift);
            let code = f.ldrh_at(stream.codes, number);
            let rest = f.lsl_x_by(stream.bits, code);
            f.set(stream.bits, rest);
            f.strh(code, output, (i * STRIDE + symbol) * 2);
        }
        load(&mut f, stream.bits, stream.at);
    }
    let next = f.add_p_imm(output, SYMBOLS * 2);
    f.set(output, next);
    let left = f.sub_x_imm(rounds, 1);
    f.set(rounds, left);
    f.branch_not_zero(rounds, start);

    for (i, stream) in streams.iter().enumerate() {
        f.str_x(stream.bits, state, place(i) + offset_of!(Stream, bits));
        f.str_p(stream.at, state, place(i) + offset_of!(Stream, at));
    }
    let zero = f.mov_x_imm(0);
    f.ret(zero);
    f.finish()
}

/// Where a stream is whose output goes right to its place.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PairStream {
    pub stream: Stream,
    pub output: *mut u8,
}

/// Four streams with the same codes, for up to two symbols at once.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PairHuffman {
    /// For each number that the next [`PAIR_BITS`] bits can be, see [`pair`].
    pub pairs: *const u32,
    pub streams: [PairStream; 4],
}

/// How many bits select an entry in the table with pairs. That's as many as the longest code can have.
pub const PAIR_BITS: usize = 11;

/// How often each stream is looked up in one round. The symbols of this many entries fit into a register.
const LOOKUPS: usize = 4;

/// The most output that a stream has in one round. As many bytes are always written.
pub const MOST_IN_ROUND: usize = LOOKUPS * 2;

/// What's in a table with pairs: how many bits belong to codes in the lowest byte, how many bits their symbols have in the one above, and
/// then one or two symbols.
pub const fn pair(symbols: [u8; 2], count: u32, bits: u32) -> u32 {
    (symbols[1] as u32) << 24 | (symbols[0] as u32) << 16 | (count * 8) << 8 | bits
}

/// Decodes this many rounds for all streams. There must be room for [`MOST_IN_ROUND`] bytes in each of them.
pub type PairHuffmanFn = unsafe extern "C" fn(*mut PairHuffman, rounds: usize) -> u64;

/// The kernel for pairs from the streams of this many blocks.
pub fn pair_huffman(blocks: usize) -> Function {
    let mut f = Builder::new();
    let (state, rounds) = (f.parameter::<P>(), f.parameter::<X>());
    let place = |stream: usize| stream / 4 * size_of::<PairHuffman>() + offset_of!(PairHuffman, streams) + stream % 4 * size_of::<PairStream>();
    let mut streams = vec![];
    for block in 0..blocks {
        let pairs = f.ldr_p(state, block * size_of::<PairHuffman>() + offset_of!(PairHuffman, pairs));
        let pairs = f.variable(pairs);
        for stream in block * 4..block * 4 + 4 {
            let bits = f.ldr_x(state, place(stream) + offset_of!(PairStream, stream.bits));
            let at = f.ldr_p(state, place(stream) + offset_of!(PairStream, stream.at));
            let output = f.ldr_p(state, place(stream) + offset_of!(PairStream, output));
            streams.push((pairs, f.variable(bits), f.variable(at), f.variable(output)));
        }
    }

    let start = f.place_here();
    for streams in streams.chunks(4) {
        let mut all: [Option<(Val<X>, Val<X>)>; 4] = [None; 4];
        for _ in 0..LOOKUPS {
            for ((pairs, next_bits, ..), all) in streams.iter().zip(&mut all) {
                let number = f.lsr_x(*next_bits, 64 - PAIR_BITS);
                let pair = f.ldr_w_at(*pairs, number);
                let rest = f.lsl_x_by(*next_bits, pair);
                f.set(*next_bits, rest);
                let symbols = f.lsr_x(pair, 16);
                *all = Some(match *all {
                    None => (symbols, f.lsr_x(pair, 8)),
                    // Shifts only look at the lowest 6 bits.
                    Some((before, len)) => {
                        let symbols = f.lsl_x_by(symbols, len);
                        (f.orr_x(before, symbols), f.add_x_lsr(len, pair, 8))
                    }
                });
            }
        }
        for ((_, next_bits, at, output), all) in streams.iter().zip(all) {
            let (symbols, len) = all.expect("there is at least one lookup");
            f.str_x(symbols, *output, 0);
            let bytes = f.ubfx_x(len, bits(3, 4));
            let next = f.add_p(*output, bytes);
            f.set(*output, next);
            load(&mut f, *next_bits, *at);
        }
    }
    let left = f.sub_x_imm(rounds, 1);
    f.set(rounds, left);
    f.branch_not_zero(rounds, start);

    for (i, (_, bits, at, output)) in streams.iter().enumerate() {
        f.str_x(*bits, state, place(i) + offset_of!(PairStream, stream.bits));
        f.str_p(*at, state, place(i) + offset_of!(PairStream, stream.at));
        f.str_p(*output, state, place(i) + offset_of!(PairStream, output));
    }
    let zero = f.mov_x_imm(0);
    f.ret(zero);
    f.finish()
}

/// Loads the next bits of a stream, starting with those of the last byte that weren't used.
fn load(f: &mut Builder, next_bits: Var<X>, at: Var<P>) {
    let used = f.trailing_zeros_x(next_bits);
    let bytes = f.lsr_x(used, 3);
    let from = f.sub_p(at, bytes);
    f.set(at, from);
    let word = f.ldr_x(at, 0);
    let marked = f.orr_x_imm(word, Mask(bits(0, 1)));
    let used = f.and_x_imm(used, Mask(bits(0, 3)));
    let next = f.lsl_x_by(marked, used);
    f.set(next_bits, next);
}
