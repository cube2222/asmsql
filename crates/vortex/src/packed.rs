//! Numbers that are packed with a fixed number of bits, in the order of [FastLanes](https://github.com/spiraldb/fastlanes), and those that don't fit.
//!
//! There are always 1,024 numbers in a block, also in the last one. With 32 bits for an unpacked number, a block has 32 rows, and each of these has 32 numbers next to each other. A row starts at the
//! same bit in 32 words of 32 bits:
//!
//! ```text
//! 24 bits, words of 32 bits    row 0: numbers 0..32, bits 0..24 of the first words        row 8:  numbers 64..96, bits 0..24 of the words 6
//!                              row 1: numbers 128..160, the 8 bits after that, and 16 of the next words
//! ```
//!
//! The order of the rows is made for differences between neighbors, which the frozen encodings don't have.

use crate::{
    array::{Array, Ascending},
    types::Number,
};
use extension::{broken, require};

/// How many numbers a block has.
pub const BLOCK: usize = 1024;

pub struct Packed<'a> {
    pub bytes: &'a [u8],
    /// How many bits each number has, and how many an unpacked one has.
    pub width: usize,
    pub word: usize,
    /// How many numbers of the first block come before the first one.
    pub offset: usize,
}

/// Which 16 numbers of 128 a row starts with, given the number of the row divided by 8. It's the same the other way around.
const ORDER: [usize; 8] = [0, 4, 2, 6, 1, 5, 3, 7];

/// The number of its block that a row starts with.
pub const fn first_of_row(row: usize) -> usize {
    ORDER[row / 8] * 16 + row % 8 * 128
}

impl<'a> Packed<'a> {
    pub fn new(bytes: &'a [u8], number: Number, width: usize, offset: usize, len: usize) -> Self {
        let word = number.bits();
        require(!number.is_float() && width <= word && offset < BLOCK, "it has packed numbers with more bits than their type");
        let size = len.checked_add(offset).and_then(|len| len.div_ceil(BLOCK).checked_mul(BLOCK / 8 * width));
        require(size == Some(bytes.len()), "it has more packed numbers than there are bytes for, or fewer");
        Packed { bytes, width, word, offset }
    }

    /// Without a sign.
    pub fn value(&self, number: usize) -> u64 {
        let Packed { width, word, .. } = *self;
        if width == 0 {
            return 0;
        }
        let number = number + self.offset;
        let (block, number) = (number / BLOCK, number % BLOCK);
        let lanes = BLOCK / word;
        // The place in its row, and the number of that.
        let lane = number % lanes;
        let row = ORDER[(number % 128 - lane % 128) / 16] * 8 + number / 128;
        let (first, shift) = (row * width / word, row * width % word);
        let size = word / 8;
        let at = |place: usize| {
            let start = block * BLOCK / 8 * width + (place * lanes + lane) * size;
            let mut all = [0; 16];
            all[..size].copy_from_slice(&self.bytes[start..start + size]);
            u128::from_le_bytes(all)
        };
        let mut bits = at(first) >> shift;
        if shift + width > word {
            bits |= at(first + 1) << (word - shift);
        }
        (bits & ((1 << width) - 1)) as u64
    }
}

/// Appends the bytes of single numbers, given all bytes of the packed ones, and how many bits each of them has with and without packing. All of them count from the first one of the first block.
pub fn pick(bytes: &[u8], word: usize, width: usize, numbers: impl Iterator<Item = usize>, out: &mut Vec<u8>) {
    match word {
        8 => pick_sized::<1>(bytes, width, numbers, out),
        16 => pick_sized::<2>(bytes, width, numbers, out),
        32 => pick_sized::<4>(bytes, width, numbers, out),
        _ => pick_sized::<8>(bytes, width, numbers, out),
    }
}

/// See [`Packed::value`]. The next word of a lane always comes 128 bytes later.
fn pick_sized<const SIZE: usize>(bytes: &[u8], width: usize, numbers: impl Iterator<Item = usize>, out: &mut Vec<u8>) {
    let (word, lanes) = (8 * SIZE, BLOCK / 8 / SIZE);
    let mask = u64::MAX >> (64 - width);
    let load = |at: usize| {
        let mut all = [0; 8];
        all[..SIZE].copy_from_slice(&bytes[at..at + SIZE]);
        u64::from_le_bytes(all)
    };
    for number in numbers {
        let (block, number) = (number / BLOCK, number % BLOCK);
        let lane = number % lanes;
        let first = (ORDER[number % 128 / 16 - lane % 128 / 16] * 8 + number / 128) * width;
        let (at, shift) = (block * BLOCK / 8 * width + (first / word * lanes + lane) * SIZE, first % word);
        let low = load(at) >> shift;
        let bits = if shift + width > word { low | load(at + 128) << (word - shift) } else { low };
        out.extend(&(bits & mask).to_le_bytes()[..SIZE]);
    }
}

/// Values that take the place of others, because these don't fit into an encoding.
pub struct Patches<'a> {
    /// Where they belong, in order, and how much these are too large by.
    pub positions: Ascending<'a>,
    pub offset: usize,
    pub values: Box<Array<'a>>,
}

impl<'a> Patches<'a> {
    /// The number of the value that a row has, if there's one.
    pub fn find(&self, row: usize) -> Option<usize> {
        let row = row.checked_add(self.offset).unwrap_or_else(|| broken("a size in it is far too large"));
        // If one is there twice, the last one counts.
        let positions = self.positions.all();
        positions.partition_point(|position| *position <= row).checked_sub(1).filter(|number| positions[*number] == row)
    }
}
