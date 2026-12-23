//! Decode kernels, which all queries and threads share.

use backend::{Kernel, Pool};
use compiler::{DecodeFn, Decoder};
use std::sync::OnceLock;

/// The kernel for a decoder. The first caller generates it.
pub fn decode(decoder: Decoder) -> DecodeFn {
    static KERNELS: [OnceLock<Kernel>; Decoder::COUNT] = [const { OnceLock::new() }; Decoder::COUNT];
    let kernel = KERNELS[decoder.number()].get_or_init(|| Kernel::new(&decoder.generate().allocate(Pool::ALL)));
    unsafe { kernel.function() }
}
