//! Parquet's encoding for numbers that are close to the ones before: only the differences are stored, with as few bits as the largest one of a group needs. See
//! [`DELTA_BINARY_PACKED`](https://github.com/apache/parquet-format/blob/master/Encodings.md#delta-encoding-delta_binary_packed--5).

use super::hybrid::pack_bits;
use crate::compress::varint;

/// How many differences share the smallest one, and how many the number of bits. All readers know these sizes.
const BLOCK: usize = 128;
const GROUP: usize = 32;

/// A number that a column can have.
pub trait Number: Copy {
    const BITS: u32;
    /// This number less another one. If there's no room for that, it starts from the other end.
    fn less(self, other: Self) -> i64;
    fn long(self) -> i64;
}

impl Number for i32 {
    const BITS: u32 = 32;
    fn less(self, other: i32) -> i64 {
        self.wrapping_sub(other) as i64
    }
    fn long(self) -> i64 {
        self as i64
    }
}

impl Number for i64 {
    const BITS: u32 = 64;
    fn less(self, other: i64) -> i64 {
        self.wrapping_sub(other)
    }
    fn long(self) -> i64 {
        self
    }
}

fn zigzag(number: i64, out: &mut Vec<u8>) {
    varint(out, (number << 1 ^ number >> 63) as u64);
}

/// Adds the encoded numbers to `out`.
pub fn encode<T: Number>(numbers: &[T], out: &mut Vec<u8>) {
    varint(out, BLOCK as u64);
    varint(out, (BLOCK / GROUP) as u64);
    varint(out, numbers.len() as u64);
    let Some(first) = numbers.first() else { return zigzag(0, out) };
    zigzag(first.long(), out);
    let mut differences = [0i64; BLOCK];
    for (number, others) in numbers[1..].chunks(BLOCK).enumerate() {
        let before = &numbers[number * BLOCK..];
        for ((difference, this), before) in differences.iter_mut().zip(others).zip(before) {
            *difference = this.less(*before);
        }
        let differences = &mut differences[..others.len()];
        let least = differences.iter().copied().min().expect("chunks aren't empty");
        zigzag(least, out);
        // For numbers with 32 bits, that's also only right with 32.
        let mask = u64::MAX >> (64 - T::BITS);
        let bits = |group: &[i64]| u64::BITS - group.iter().fold(0, |all, difference| all | difference.wrapping_sub(least) as u64 & mask).leading_zeros();
        let widths: Vec<u32> = differences.chunks(GROUP).map(bits).collect();
        out.extend((0..BLOCK / GROUP).map(|group| widths.get(group).copied().unwrap_or(0) as u8));
        for (group, width) in differences.chunks(GROUP).zip(widths) {
            // The last group is filled up, and the ones after it aren't there.
            let all: [u64; GROUP] = std::array::from_fn(|i| group.get(i).map_or(0, |difference| difference.wrapping_sub(least) as u64 & mask));
            pack_bits(&all, width, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A simple reader, which only knows what the format says.
    fn decode(bytes: &[u8], bits: u32) -> Vec<i64> {
        let mut at = 0;
        let varint = |at: &mut usize| {
            let (mut number, mut shift) = (0u64, 0);
            loop {
                let byte = bytes[*at];
                *at += 1;
                number |= ((byte & 0x7f) as u64) << shift;
                shift += 7;
                if byte < 0x80 {
                    return number;
                }
            }
        };
        let zigzag = |number: u64| (number >> 1) as i64 ^ -((number & 1) as i64);
        let [block, groups, count] = [(); 3].map(|()| varint(&mut at) as usize);
        let mut last = zigzag(varint(&mut at));
        let mut numbers = vec![last];
        numbers.truncate(count);
        while numbers.len() < count {
            let least = zigzag(varint(&mut at));
            let widths = bytes[at..at + groups].to_vec();
            at += groups;
            for width in widths {
                assert!(width as u32 <= bits);
                if numbers.len() >= count {
                    break;
                }
                for i in 0..block / groups {
                    let bit = |bit: usize| (bytes[at + bit / 8] as u64 >> (bit % 8) & 1) << (bit - i * width as usize);
                    let difference: u64 = (i * width as usize..(i + 1) * width as usize).map(bit).sum();
                    last = last.wrapping_add(least).wrapping_add(difference as i64);
                    if bits == 32 {
                        last = last as i32 as i64;
                    }
                    if numbers.len() < count {
                        numbers.push(last);
                    }
                }
                at += block / groups * width as usize / 8;
            }
        }
        assert_eq!(at, bytes.len());
        numbers
    }

    #[test]
    fn numbers_come_back() {
        let mut state = 2;
        for round in 0..2000 {
            let mut next = |below: u64| random::next(&mut state) % below;
            let (count, bits) = (next([3, 40, 1000][round % 3]) as usize, next(64) as u32);
            let mut last = 0i64;
            let numbers: Vec<i64> = (0..count).map(|_| {
                let random = (next(u64::MAX) >> bits) as i64;
                last = if round % 2 == 0 { last.wrapping_add(random) } else { random };
                if next(50) == 0 { [i64::MIN, i64::MAX, 0][next(3) as usize] } else { last }
            }).collect();
            let mut bytes = vec![];
            encode(&numbers, &mut bytes);
            assert_eq!(decode(&bytes, 64), numbers);
            let small: Vec<i32> = numbers.iter().map(|number| (*number >> (bits % 33)) as i32).collect();
            let mut bytes = vec![];
            encode(&small, &mut bytes);
            assert_eq!(decode(&bytes, 32), small.iter().map(|number| *number as i64).collect::<Vec<_>>());
        }
    }
}
