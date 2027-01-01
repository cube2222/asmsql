//! The kernels that all queries and threads share.

use backend::Kernel;
use compiler::{CopyFn, KeyFindFn, KeyFinder, SortFn, Sorter, copy_matches, planes::{self, DifferencesFn, PlaneKernel, PlanesFn}};
pub use extension::{Compiled, compile, working_time};
use extension::SharedKernels;
use std::sync::OnceLock;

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
