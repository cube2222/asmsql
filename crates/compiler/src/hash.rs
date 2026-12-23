//! The hash function for keys. Generated code has its own versions of it, one with SIMD and one
//! without, which have to give the same result.
//!
//! Its first bits choose the partition, and the ones after that the slot in a hash table. The last
//! ones are weaker.

pub const MULTIPLIER: u32 = 0x9e37_79b1;
pub const LAST_MULTIPLIER: u32 = 0x85eb_ca77;
pub const SHIFT: usize = 15;

pub const PARTITION_BITS: usize = 8;
pub const PARTITIONS: usize = 1 << PARTITION_BITS;

/// Values with 64 bits are two words, first the low one.
pub fn hash(words: impl IntoIterator<Item = u32>) -> u32 {
    let mixed = words.into_iter().fold(0, |hash: u32, word| {
        let hash = (hash ^ word).wrapping_mul(MULTIPLIER);
        hash ^ hash >> SHIFT
    });
    mixed.wrapping_mul(LAST_MULTIPLIER)
}
