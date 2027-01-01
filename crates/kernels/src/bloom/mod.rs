//! The Bloom filters of Parquet files. They say whether a value may be in a column, or that it certainly isn't. See
//! [the format](https://github.com/apache/parquet-format/blob/master/BloomFilter.md).

mod xxh64;

pub use xxh64::hash;

/// Each value sets a bit in every word of a block.
pub type Block = [u32; 8];

/// How many bytes a block has.
pub const BLOCK: usize = size_of::<Block>();

/// These numbers say which bits a value has.
const SALTS: Block = [0x47b6_137b, 0x4497_4d91, 0x8824_ad5b, 0xa2b7_289d, 0x7054_95c7, 0x2df1_424b, 0x9efc_4947, 0x5c6b_fb31];

/// Which of so many blocks belongs to a value with this [hash].
pub fn place(hash: u64, blocks: usize) -> usize {
    ((hash >> 32) * blocks as u64 >> 32) as usize
}

fn bits(hash: u64) -> Block {
    SALTS.map(|salt| 1 << ((hash as u32).wrapping_mul(salt) >> 27))
}

pub fn add(block: &mut Block, hash: u64) {
    block.iter_mut().zip(bits(hash)).for_each(|(word, bit)| *word |= bit);
}

/// Whether a value may be there, given its block as it's stored.
pub fn may_have(block: &[u8; BLOCK], hash: u64) -> bool {
    block.as_chunks::<4>().0.iter().zip(bits(hash)).all(|(word, bit)| u32::from_le_bytes(*word) & bit != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_found_again() {
        let mut blocks = vec![Block::default(); 100];
        let hashes = |numbers: std::ops::Range<u64>| numbers.map(|number| hash(&number.to_le_bytes()));
        hashes(0..2000).for_each(|hash| add(&mut blocks[place(hash, 100)], hash));
        let stored: Vec<u8> = blocks.iter().flatten().flat_map(|word| word.to_le_bytes()).collect();
        let is_known = |hash: &u64| may_have(&stored.as_chunks::<BLOCK>().0[place(*hash, 100)], *hash);
        assert!(hashes(0..2000).all(|hash| is_known(&hash)));
        // With 12.8 bits for each, it should be about 0.4%.
        assert!(hashes(2000..12_000).filter(is_known).count() < 100);
    }
}
