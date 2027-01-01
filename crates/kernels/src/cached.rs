//! The kernels that all queries and threads share. The first one that needs a kernel generates it.

use crate::generate::{
    decode::{DecodeFn, Decoder},
    decode_text::{TextDecodeFn, TextDecoder},
    deflate,
    lines::{
        ConvertFn, Converter, NullsFn, csv,
        json::{self, BracketsFn, JsonFindFn, JsonFinder, UnescapeFn},
    },
    levels::{self, MOST_LEVEL_BITS, ReachedFn, RowsFn, StartsFn, UnpackFn},
    lists::{self, RangesFn, RangesKind, SameFn},
    snappy::{self, CompressFn, Snappy, SnappyFn},
    zstd,
};
use backend::Kernel;
use extension::{ColumnType, SharedKernels, Type, compile};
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

/// The kernel that turns sequences into small copies.
pub fn zstd_split() -> zstd::SplitFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(zstd::split)).function() }
}

/// The kernel that makes small copies, and with `is_far`, fetches what they need before that.
pub fn zstd_small_copies(is_far: bool) -> zstd::SmallCopiesFn {
    static KERNELS: [OnceLock<Kernel>; 2] = [const { OnceLock::new() }; 2];
    unsafe { KERNELS[is_far as usize].get_or_init(|| compile(|| zstd::small_copies(if is_far { zstd::AHEAD } else { 0 }))).function() }
}

/// The kernel for a decoder. The first caller generates it. This runs several times for each batch and column. If it's
/// inlined, most of finding the number happens while compiling.
#[inline(always)]
pub fn decode(decoder: Decoder) -> DecodeFn {
    static DECODERS: [OnceLock<Kernel>; Decoder::COUNT] = [const { OnceLock::new() }; Decoder::COUNT];
    unsafe { DECODERS[decoder.number()].get_or_init(|| compile(|| decoder.generate())).function() }
}

/// The kernel that finds strings which are stored in this way. The first caller generates it.
pub fn decode_text(decoder: TextDecoder) -> TextDecodeFn {
    static KERNELS: [OnceLock<Kernel>; TextDecoder::ALL.len()] = [const { OnceLock::new() }; TextDecoder::ALL.len()];
    unsafe { KERNELS[decoder as usize].get_or_init(|| compile(|| decoder.generate())).function() }
}

/// The kernel that unpacks levels of nested columns with this many bits. The first caller generates it, as for the next ones.
pub fn unpack_levels(width: usize) -> UnpackFn {
    static KERNELS: [OnceLock<Kernel>; MOST_LEVEL_BITS + 1] = [const { OnceLock::new() }; MOST_LEVEL_BITS + 1];
    unsafe { KERNELS[width].get_or_init(|| compile(|| levels::unpack(width))).function() }
}

/// The kernel that finds out which levels are large enough.
pub fn levels_reached() -> ReachedFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(levels::reached)).function() }
}

/// The kernel that finds the levels where a list starts.
pub fn level_starts() -> StartsFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(levels::starts)).function() }
}

/// The kernel that finds the row of each value in lists.
pub fn level_rows() -> RowsFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(levels::rows)).function() }
}

/// The kernel that finds the numbers of this type that are the same as another one.
pub fn same_numbers(of: Type) -> SameFn {
    static KERNELS: SharedKernels<Type> = SharedKernels::new();
    unsafe { KERNELS.get(number_like(of), lists::same) }
}

/// Of all types with numbers that are copied and compared in the same way, always the same one.
pub fn number_like(of: Type) -> Type {
    match of.stored() {
        _ if of.is_float() => of,
        ColumnType::Int32 => Type::Int32,
        ColumnType::Int64 => Type::Int64,
        ColumnType::Text => Type::Text,
    }
}

/// The kernel that makes lists from the values of a column.
pub fn make_lists(kind: RangesKind) -> RangesFn {
    static KERNELS: SharedKernels<RangesKind> = SharedKernels::new();
    unsafe { KERNELS.get(kind, lists::ranges) }
}

/// The kernel that converts fields of text files. The first caller generates it.
pub fn converter(converter: Converter) -> ConvertFn {
    static KERNELS: SharedKernels<Converter> = SharedKernels::new();
    unsafe { KERNELS.get(converter, Converter::generate) }
}

/// The kernel that marks values, lines and quotes in CSV files. The first caller generates it, as for all of these.
pub fn marker(marker: csv::Marker) -> csv::MarkFn {
    static KERNELS: SharedKernels<csv::Marker> = SharedKernels::new();
    unsafe { KERNELS.get(marker, csv::Marker::generate) }
}

/// The kernel that removes the marks of what's in quotes.
pub fn unquote() -> csv::UnquoteFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(csv::unquote)).function() }
}

/// The kernel that finds lines by their marks, either all of them, or only those that have something in them.
pub fn lines(with_empty: bool) -> csv::LinesFn {
    static KERNELS: [OnceLock<Kernel>; 2] = [const { OnceLock::new() }; 2];
    unsafe { KERNELS[with_empty as usize].get_or_init(|| compile(|| csv::lines(with_empty))).function() }
}

/// The kernel that finds the nulls among the values that couldn't be converted, given how many bytes each one takes, and what quotes are.
pub fn nulls(width: usize, quote: Option<u8>) -> NullsFn {
    static KERNELS: SharedKernels<(usize, Option<u8>)> = SharedKernels::new();
    unsafe { KERNELS.get((width, quote), csv::nulls) }
}

/// The same for JSON.
pub fn json_nulls(width: usize) -> NullsFn {
    static KERNELS: SharedKernels<usize> = SharedKernels::new();
    unsafe { KERNELS.get(width, json::nulls) }
}

/// The kernel that finds fields in lines of JSON.
pub fn json_finder(finder: JsonFinder) -> JsonFindFn {
    static KERNELS: SharedKernels<JsonFinder> = SharedKernels::new();
    unsafe { KERNELS.get(finder, JsonFinder::generate) }
}

/// The kernel that marks brackets in JSON.
pub fn brackets() -> BracketsFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(json::brackets)).function() }
}

/// The kernel for strings in JSON with escaped characters, either few or many of them. The first caller generates it.
pub fn unescape(has_many: bool) -> UnescapeFn {
    static KERNELS: [OnceLock<Kernel>; 2] = [const { OnceLock::new() }; 2];
    unsafe { KERNELS[has_many as usize].get_or_init(|| compile(|| json::unescape(has_many))).function() }
}
