//! The kernels that all queries and threads share.

use backend::Kernel;
use compiler::{
    ConvertFn, Converter, CopyFn, KeyFindFn, KeyFinder, NullsFn, SortFn, Sorter, copy_matches, csv,
    json::{self, BracketsFn, JsonFindFn, JsonFinder, UnescapeFn},
    planes::{self, DifferencesFn, PlaneKernel, PlanesFn},
};
pub use extension::{Compiled, compile, working_time};
use extension::SharedKernels;
use std::sync::OnceLock;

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

/// The kernel for a step of sorting. The first caller generates it.
pub fn sorter(sorter: Sorter) -> SortFn {
    static KERNELS: SharedKernels<Sorter> = SharedKernels::new();
    unsafe { KERNELS.get(sorter, Sorter::generate) }
}

/// The kernel that finds keys in the stored tables of joins. The first caller generates it.
pub fn key_finder(finder: KeyFinder) -> KeyFindFn {
    static KERNELS: SharedKernels<KeyFinder> = SharedKernels::new();
    unsafe { KERNELS.get(finder, |finder| finder.generate()) }
}

/// The kernel that makes a list of all rows with some keys. The first caller generates it.
pub fn match_copier() -> CopyFn {
    static KERNEL: OnceLock<Kernel> = OnceLock::new();
    unsafe { KERNEL.get_or_init(|| compile(copy_matches)).function() }
}
