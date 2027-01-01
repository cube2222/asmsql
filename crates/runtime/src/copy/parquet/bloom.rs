//! Decides which columns get a [Bloom filter](crate::bloom), and makes it.

use super::{columns::Values, schema::Physical, thrift::Struct};
use compiler::unsigned;
use ::kernels::bloom::{BLOCK, Block, add, hash, place};

/// A filter is only worth it if the column has at least so many times its size. Otherwise, reading the column hardly takes longer.
const SMALLEST_COLUMN: usize = 16;

/// The filter for a column with so many bytes, if there should be one. The values can be only the different ones.
pub fn filter(values: &Values, physical: Physical, column: usize) -> Option<Vec<u8>> {
    // Between 8 and 16 bits for each, with which about one in 40 to one in 1,000 others seem to be there. Some readers need a power of two.
    let size = values.len().next_power_of_two().max(BLOCK);
    if values.len() == 0 || size * SMALLEST_COLUMN > column {
        return None;
    }
    let mut blocks = vec![Block::default(); size / BLOCK];
    let mut add = |bytes: &[u8]| {
        let hash = hash(bytes);
        add(&mut blocks[place(hash, size / BLOCK)], hash);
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
