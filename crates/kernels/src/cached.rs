//! The kernels that all queries and threads share. The first one that needs a kernel generates it.

use crate::generate::{
    deflate,
    snappy::{self, CompressFn, Snappy, SnappyFn},
    zstd,
};
use backend::Kernel;
use extension::compile;
use std::sync::OnceLock;

/// The kernel for a Snappy decompressor. The first caller generates it.
pub fn snappy(variant: Snappy) -> SnappyFn {
    static KERNELS: [OnceLock<Kernel>; Snappy::ALL.len()] = [const { OnceLock::new() }; Snappy::ALL.len()];
    unsafe { KERNELS[variant as usize].get_or_init(|| compile(|| variant.generate())).function() }
}

/// The one for compressing.
pub fn snappy_compressor() -> CompressFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(snappy::snappy_compressor)).function() }
}

/// The kernel that decodes so many parts of data with gzip at once. The first caller generates it, as for the next one.
pub fn deflate_decoder(parts: usize) -> deflate::DecodeFn {
    static KERNELS: [OnceLock<Kernel>; deflate::PARTS] = [const { OnceLock::new() }; deflate::PARTS];
    unsafe { KERNELS[parts - 1].get_or_init(|| compile(|| deflate::decoder(parts))).function() }
}

/// The kernel that makes bytes of what comes out of that.
pub fn deflate_copier(copier: deflate::Copier) -> deflate::CopyFn {
    static KERNELS: [OnceLock<Kernel>; deflate::Copier::COUNT] = [const { OnceLock::new() }; deflate::Copier::COUNT];
    unsafe { KERNELS[copier.number()].get_or_init(|| compile(|| deflate::copier(copier))).function() }
}

/// The kernel that finds out where bytes come from, if nobody knows yet what's before them. There's one for copies with more than 16 bytes.
pub fn deflate_tracer(is_long: bool) -> deflate::TraceFn {
    static KERNELS: [OnceLock<Kernel>; 2] = [const { OnceLock::new() }; 2];
    unsafe { KERNELS[is_long as usize].get_or_init(|| compile(|| deflate::tracer(is_long))).function() }
}

/// The kernel that decodes literals of this many blocks at once, for zstd. The first caller generates it, as for the next two.
pub fn zstd_huffman(blocks: usize) -> zstd::HuffmanFn {
    static KERNELS: [OnceLock<Kernel>; 2] = [const { OnceLock::new() }; 2];
    unsafe { KERNELS[blocks - 1].get_or_init(|| compile(|| zstd::huffman(blocks))).function() }
}

/// The same for up to two symbols at once.
pub fn zstd_pair_huffman(blocks: usize) -> zstd::PairHuffmanFn {
    static KERNELS: [OnceLock<Kernel>; 2] = [const { OnceLock::new() }; 2];
    unsafe { KERNELS[blocks - 1].get_or_init(|| compile(|| zstd::pair_huffman(blocks))).function() }
}

/// The same for the sequences of blocks.
pub fn zstd_sequences(blocks: usize) -> zstd::SequencesFn {
    static KERNELS: [OnceLock<Kernel>; zstd::LANES] = [const { OnceLock::new() }; zstd::LANES];
    unsafe { KERNELS[blocks - 1].get_or_init(|| compile(|| zstd::sequences(blocks))).function() }
}

/// The kernel that copies what sequences say.
pub fn zstd_copy(copier: zstd::Copier) -> zstd::CopyFn {
    static KERNELS: [OnceLock<Kernel>; zstd::Copier::ALL.len()] = [const { OnceLock::new() }; zstd::Copier::ALL.len()];
    unsafe { KERNELS[copier as usize].get_or_init(|| compile(|| copier.generate())).function() }
}
