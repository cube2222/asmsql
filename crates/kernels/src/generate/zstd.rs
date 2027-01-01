//! Generates the parts of a zstd decompressor that take the most time.
//!
//! A block has two parts. The first one are literals, which are bytes of output, usually with Huffman codes. The second one are
//! sequences: how many literals to copy, and how many bytes of earlier output after that. Their numbers have codes with a state each,
//! which depends on all bits so far. So decoding both mostly means waiting for the previous code.
//!
//! That's why these kernels work on several streams at once, from the same block or from several ones, and why copying is a loop of its
//! own. Everything else is in the runtime: headers, tables, and what's left at the end of a stream.

mod copy;
mod huffman;
mod sequences;
mod small;
mod split;

pub use copy::{COPY_SLACK, Copier, CopyFn, CopyState, REPEAT, STEP};
pub use huffman::{
    Huffman, HuffmanFn, MOST_IN_ROUND, PAIR_BITS, PairHuffman, PairHuffmanFn, PairStream, STRIDE, SYMBOLS, Stream, huffman, pair, pair_huffman,
};
pub use sequences::{Entry, LANES, Lane, Sequence, SequencesFn, sequences};
pub use small::{AHEAD, LEAST_DISTANCE, MOST_IN_COPY, SMALL_SLACK, SmallCopiesFn, SmallCopy, small_copies};
pub use split::{PARTS, SplitFn, SplitState, split};

use backend::BitRange;

const fn bits(start: u32, len: u32) -> BitRange {
    BitRange { start, len }
}
