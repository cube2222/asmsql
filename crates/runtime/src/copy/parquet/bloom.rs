//! Bloom filters, with which a reader that looks for a single value can leave out row groups that certainly don't have it. See
//! [the format](https://github.com/apache/parquet-format/blob/master/BloomFilter.md): blocks of 32 bytes, in which each value sets 8 bits.

use super::{columns::Values, schema::Physical, thrift::Struct, xxh64::hash};
use compiler::unsigned;

/// Each value sets a bit in every word of a block. These numbers say which one.
const SALTS: [u32; 8] = [0x47b6_137b, 0x4497_4d91, 0x8824_ad5b, 0xa2b7_289d, 0x7054_95c7, 0x2df1_424b, 0x9efc_4947, 0x5c6b_fb31];

/// A filter is only worth it if the column has at least so many times its size. Otherwise, reading the column hardly takes longer.
const SMALLEST_COLUMN: usize = 16;

/// The filter for a column with so many bytes, if there should be one. The values can be only the different ones.
pub fn filter(values: &Values, physical: Physical, column: usize) -> Option<Vec<u8>> {
    // Between 8 and 16 bits for each, with which about one in 40 to one in 1,000 others seem to be there. Some readers need a power of two.
    let size = values.len().next_power_of_two().max(32);
    if values.len() == 0 || size * SMALLEST_COLUMN > column {
        return None;
    }
    let mut blocks = vec![[0u32; 8]; size / 32];
    let mut add = |bytes: &[u8]| {
        let hash = hash(bytes);
        let block = &mut blocks[((hash >> 32) * (size / 32) as u64 >> 32) as usize];
        block.iter_mut().zip(SALTS).for_each(|(word, salt)| *word |= 1 << ((hash as u32).wrapping_mul(salt) >> 27));
    };
    match (values, physical) {
        (Values::Small(numbers), Physical::Int32) => numbers.iter().for_each(|number| add(&number.to_le_bytes())),
        (Values::Long(numbers), Physical::Int64) => numbers.iter().for_each(|number| add(&number.to_le_bytes())),
        (Values::Long(numbers), Physical::UInt64) => numbers.iter().for_each(|number| add(&unsigned(*number).to_le_bytes())),
        (Values::Bytes(texts), Physical::Bytes) => texts.iter().for_each(add),
        // Nobody looks for a single float, and 0 and -0 would be different ones.
        _ => return None,
    }
    let empty = || Struct::default().structure(1, Struct::default());
    let header = Struct::default().int(1, size as i32).structure(2, empty()).structure(3, empty()).structure(4, empty()).finish();
    Some([header, blocks.iter().flatten().flat_map(|word| word.to_le_bytes()).collect()].concat())
}
