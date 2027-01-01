//! Finds places where a block may start, without knowing anything about what comes before.
//!
//! A block with codes of its own starts like this, and none of these can be anything:
//!
//! ```text
//! 1 bit     whether it's the last one           0, because the last one isn't worth much
//! 2 bits    what kind of block                  2
//! 5 bits    how many literals and lengths       at most 286
//! 5 bits    how many distances                  at most 30
//! 4 bits    how many lengths of codes           each with 3 bits, and these codes have to be complete
//! ```
//!
//! The first four rule out 8 of 9 places, for many of them at once. Adding up the codes leaves one of 2,000, and for these, the whole description is read. After that, a place that isn't
//! a block is as rare as one in 600 MB, or it's a block of another file that's stored in this one. So nobody may rely on it: the part before has to end exactly there.
//!
//! The start of another file within the same one is also fine, as `bgzip` and `pigz` make them.

use super::{Start, header, tables::{Bits, Lengths}};
use std::ops::Range;

/// For each 4 lengths with 3 bits, how much of all codes these are, in parts of 128.
static USED: [u16; 1 << 12] = {
    let mut used = [0; 1 << 12];
    let mut lengths = 0;
    while lengths < used.len() {
        let mut i = 0;
        while i < 4 {
            let length = lengths >> (3 * i) & 7;
            used[lengths] += if length > 0 { 128 >> length } else { 0 };
            i += 1;
        }
        lengths += 1;
    }
    used
};

/// How many places are looked at together.
const PLACES: usize = 48;

/// Whether the block that starts at this bit is one that [`find`] looks for: it has codes of its own, and isn't the last one of a file.
pub fn is_usual(input: &[u8], place: u64) -> bool {
    Bits { input, at: place }.peek() & 7 == 4
}

/// The first place in this range of bits where a block or a file probably starts. Nothing is found in the last few bytes of the input.
pub fn find(input: &[u8], range: Range<u64>) -> Option<Start> {
    let mut first = range.start / 8;
    let mut skipped = range.start % 8;
    let word = |at: usize| u64::from_le_bytes(input[at..at + 8].try_into().expect("these are 8 bytes"));
    while 8 * first < range.end && first as usize + 16 <= input.len() {
        let next = word(first as usize);
        // Each bit is a place now, and what comes after it is in the same bit of the others.
        let bit = |number: u32| next >> number;
        let many_symbols = bit(4) & bit(5) & bit(6) & bit(7);
        let many_distances = bit(9) & bit(10) & bit(11) & bit(12);
        let mut places = !bit(0) & !bit(1) & bit(2) & !many_symbols & !many_distances & ((1 << PLACES) - 1);
        places = places >> skipped << skipped;
        // A file starts with a whole byte.
        let files = starts_of_files(next);
        if files != 0 {
            places |= files >> skipped << skipped;
        }
        skipped = 0;
        while places != 0 {
            let place = 8 * first + places.trailing_zeros() as u64;
            places &= places - 1;
            if place >= range.end {
                return None;
            }
            if files >> (place - 8 * first) & 1 == 1 && is_file(input, place) {
                return Some(Start { bit: place, is_file: true });
            }
            if is_block(input, place) {
                return Some(Start { bit: place, is_file: false });
            }
        }
        first += PLACES as u64 / 8;
    }
    None
}

/// The first bits of all bytes with `1f 8b`, apart from the last two bytes.
fn starts_of_files(next: u64) -> u64 {
    const EACH: u64 = 0x0101_0101_0101;
    let is_zero = |bytes: u64| bytes.wrapping_sub(EACH) & !bytes & (EACH << 7);
    // This can also say so for a byte after one where it's right.
    (is_zero((next ^ EACH * 0x1f) & 0xffff_ffff_ffff) & is_zero((next >> 8 ^ EACH * 0x8b) & 0xffff_ffff_ffff)) >> 7
}

fn is_file(input: &[u8], place: u64) -> bool {
    place % 8 == 0 && header(&input[(place / 8) as usize..]).is_ok_and(|len| len.is_some_and(|len| {
        let start = place + 8 * len as u64;
        // What comes first is one of the three kinds of blocks.
        Bits { input, at: start + 1 }.take(2) != 3
    }))
}

fn is_block(input: &[u8], place: u64) -> bool {
    let bits = Bits { input, at: place + 13 };
    if bits.at / 8 + 16 > input.len() as u64 {
        return false;
    }
    let codes = 4 + bits.clone().take(4);
    let lengths = Bits { at: bits.at + 4, ..bits }.peek() & ((1 << (3 * codes)) - 1);
    let used = |number: u32| USED[(lengths >> (12 * number) & 0xfff) as usize];
    if used(0) + used(1) + used(2) + used(3) + used(4) != 128 {
        return false;
    }
    Lengths::read(&mut Bits { input, at: place + 3 }).is_ok_and(|lengths| lengths.are_complete())
}
