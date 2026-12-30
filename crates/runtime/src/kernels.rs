//! Turns functions into kernels, and keeps the ones that all queries and threads share.

use crate::broken::fail;
use backend::{Function, Kernel, Pool};
use compiler::{
    CompressFn, ConvertFn, Converter, CopyFn, DecodeFn, Decoder, KeyFindFn, KeyFinder, NullsFn, Snappy, SnappyFn, SortFn, Sorter, TextDecodeFn, TextDecoder, copy_matches, csv,
    ColumnType, Type,
    json::{self, BracketsFn, JsonFindFn, JsonFinder, UnescapeFn},
    levels::{self, MOST_LEVEL_BITS, ReachedFn, RowsFn, StartsFn, UnpackFn},
    lists::{self, RangesFn, RangesKind, SameFn},
    planes::{self, DifferencesFn, PlaneKernel, PlanesFn},
    deflate, zstd,
};
use std::{
    cell::Cell,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{
        LazyLock, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

/// How many kernels were generated, and how long that took, added up over all threads.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Compiled {
    pub kernels: usize,
    pub time: Duration,
}

static KERNELS: AtomicUsize = AtomicUsize::new(0);
static NANOSECONDS: AtomicU64 = AtomicU64::new(0);

impl Compiled {
    /// Since the process started.
    pub fn so_far() -> Self {
        Compiled { kernels: KERNELS.load(Relaxed), time: Duration::from_nanos(NANOSECONDS.load(Relaxed)) }
    }

    pub fn since(self, before: Self) -> Self {
        Compiled { kernels: self.kernels - before.kernels, time: self.time - before.time }
    }
}

pub fn compile(generate: impl FnOnce() -> Function) -> Kernel {
    let start = Instant::now();
    let kernel = generate().try_allocate(Pool::ALL).and_then(|function| Kernel::try_new(&function));
    // Nothing else can tell before that how much code there will be. It takes thousands of columns or conditions.
    let kernel = kernel.unwrap_or_else(|| fail(compiler::Error::Unsupported("so many columns, conditions or calculations at once. The code for them would get too large".into()).into()));
    let time = start.elapsed();
    KERNELS.fetch_add(1, Relaxed);
    NANOSECONDS.fetch_add(time.as_nanos() as u64, Relaxed);
    COMPILED_HERE.set(COMPILED_HERE.get() + time);
    kernel
}

thread_local! {
    static COMPILED_HERE: Cell<Duration> = const { Cell::new(Duration::ZERO) };
}

/// A clock that stands still while this thread generates code. For measuring how long something takes that happens many times.
pub fn working_time() -> Duration {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    START.elapsed().saturating_sub(COMPILED_HERE.get())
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

/// The kernel that converts fields of text files. The first caller generates it.
pub fn converter(converter: Converter) -> ConvertFn {
    static KERNELS: Shared<Converter> = Shared::new();
    unsafe { KERNELS.get(converter, Converter::generate) }
}

/// The kernel that marks values, lines and quotes in CSV files. The first caller generates it, as for all of these.
pub fn marker(marker: csv::Marker) -> csv::MarkFn {
    static KERNELS: Shared<csv::Marker> = Shared::new();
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
    static KERNELS: Shared<(usize, Option<u8>)> = Shared::new();
    unsafe { KERNELS.get((width, quote), csv::nulls) }
}

/// The same for JSON.
pub fn json_nulls(width: usize) -> NullsFn {
    static KERNELS: Shared<usize> = Shared::new();
    unsafe { KERNELS.get(width, json::nulls) }
}

/// The kernel that finds fields in lines of JSON.
pub fn json_finder(finder: JsonFinder) -> JsonFindFn {
    static KERNELS: Shared<JsonFinder> = Shared::new();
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

/// The kernel for a Snappy decompressor. The first caller generates it.
pub fn snappy(variant: Snappy) -> SnappyFn {
    static KERNELS: [OnceLock<Kernel>; Snappy::ALL.len()] = [const { OnceLock::new() }; Snappy::ALL.len()];
    unsafe { KERNELS[variant as usize].get_or_init(|| compile(|| variant.generate())).function() }
}

/// The one for compressing.
pub fn snappy_compressor() -> CompressFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(compiler::snappy_compressor)).function() }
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

/// The kernel that unpacks levels of nested columns with this many bits. The first caller generates it, as for the next ones.
pub fn unpack_levels(width: usize) -> UnpackFn {
    static KERNELS: [OnceLock<Kernel>; MOST_LEVEL_BITS + 1] = [const { OnceLock::new() }; MOST_LEVEL_BITS + 1];
    unsafe { KERNELS[width].get_or_init(|| compile(|| levels::unpack(width))).function() }
}

/// The kernels that split rows into their bytes, and that put them together again.
pub fn planes(kernel: PlaneKernel) -> PlanesFn {
    static KERNELS: [OnceLock<Kernel>; 2] = [const { OnceLock::new() }; 2];
    unsafe { KERNELS[kernel as usize].get_or_init(|| compile(|| kernel.generate())).function() }
}

/// The kernel that finds out which bits aren't the same in all numbers.
pub fn differences() -> DifferencesFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(planes::differences)).function() }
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
    static KERNELS: Shared<Type> = Shared::new();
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
    static KERNELS: Shared<RangesKind> = Shared::new();
    unsafe { KERNELS.get(kind, lists::ranges) }
}

/// The kernel for a step of sorting. The first caller generates it.
pub fn sorter(sorter: Sorter) -> SortFn {
    static KERNELS: Shared<Sorter> = Shared::new();
    unsafe { KERNELS.get(sorter, Sorter::generate) }
}

/// The kernel that finds keys in the stored tables of joins. The first caller generates it.
pub fn key_finder(finder: KeyFinder) -> KeyFindFn {
    static KERNELS: Shared<KeyFinder> = Shared::new();
    unsafe { KERNELS.get(finder, |finder| finder.generate()) }
}

/// The kernel that makes a list of all rows with some keys. The first caller generates it.
pub fn match_copier() -> CopyFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(copy_matches)).function() }
}

/// Kernels for something that there can be many of, by what they are for. They are never dropped.
///
/// Threads look them up for each batch. So that mustn't write anything that others read: with 32 cores, even a lock that all of them only took for reading needed far more time than the
/// query. Here, each entry is only written once, when it's added at the end of a list.
struct Shared<K: 'static> {
    lists: [Place<K>; LISTS],
}

type Place<K> = OnceLock<Box<Entry<K>>>;

/// There are rarely more than a few dozen kernels of a kind, so nearly all lists have one entry at most.
const LISTS: usize = 64;

struct Entry<K: 'static> {
    key: K,
    kernel: Kernel,
    next: Place<K>,
}

impl<K: Clone + Eq + Hash> Shared<K> {
    const fn new() -> Self {
        Shared { lists: [const { OnceLock::new() }; LISTS] }
    }

    /// The first caller generates the kernel, and others who need the same one wait for that.
    ///
    /// # Safety
    /// See [`Kernel::function`].
    unsafe fn get<F: Copy>(&self, key: K, generate: fn(K) -> Function) -> F {
        let mut hasher = DefaultHasher::new();
        key.hash(&mut hasher);
        let mut place = &self.lists[hasher.finish() as usize % LISTS];
        loop {
            let entry = place.get_or_init(|| Box::new(Entry { key: key.clone(), kernel: compile(|| generate(key.clone())), next: OnceLock::new() }));
            if entry.key == key {
                return unsafe { entry.kernel.function() };
            }
            place = &entry.next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use backend::{Builder, X};

    /// A function that returns a number.
    fn number(number: u64) -> Function {
        let mut f = Builder::new();
        let result = f.constant::<X>(number);
        f.ret(result);
        f.finish()
    }

    /// With far more keys than lists, from several threads that start in different places.
    #[test]
    fn shared_kernels() {
        static KERNELS: Shared<u64> = Shared::new();
        std::thread::scope(|scope| {
            for thread in 0..4 {
                scope.spawn(move || {
                    for i in 0..1000 {
                        let key = (i + thread * 77) % 500;
                        let kernel: unsafe extern "C" fn() -> u64 = unsafe { KERNELS.get(key, number) };
                        assert_eq!(unsafe { kernel() }, key);
                    }
                });
            }
        });
        let entries = |list: &Place<u64>| std::iter::successors(list.get(), |entry| entry.next.get()).count();
        assert_eq!(KERNELS.lists.iter().map(entries).sum::<usize>(), 500);
    }
}
