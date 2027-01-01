//! Parquet's encoding for small numbers: some of them bit by bit, or a single one that comes many times in a row.

use crate::compress::varint;

/// Encodes numbers with so many bits each.
pub fn encode<T: Copy + Eq + Into<u32>>(numbers: &[T], width: u32, out: &mut Vec<u8>) {
    // Reading short runs takes longer than the same numbers bit by bit.
    let least = (256 / width as usize).max(8);
    // Those from here on aren't written yet. Bit by bit, there are always a multiple of 8, except at the end.
    let (mut start, mut at) = (0, 0);
    while let Some(group) = numbers[at..].first_chunk::<8>() {
        let first = group[0];
        if !group.iter().fold(true, |same, number| same & (*number == first)) {
            at += 8;
            continue;
        }
        let same = numbers[at..].chunks(8).take_while(|group| group.iter().fold(true, |same, number| same & (*number == first))).map(<[T]>::len).sum::<usize>();
        let more = numbers[at + same..].iter().take_while(|number| **number == first).count();
        if same + more < least {
            at += 8 * (same / 8).max(1);
            continue;
        }
        pack(&numbers[start..at], width, out);
        varint(out, (same + more) as u64 * 2);
        out.extend_from_slice(&first.into().to_le_bytes()[..width.div_ceil(8) as usize]);
        at += same + more;
        start = at;
    }
    pack(&numbers[start..], width, out);
}

fn pack<T: Copy + Into<u32>>(numbers: &[T], width: u32, out: &mut Vec<u8>) {
    if numbers.is_empty() {
        return;
    }
    let groups = numbers.len().div_ceil(8);
    varint(out, groups as u64 * 2 + 1);
    let end = out.len() + groups * width as usize;
    out.reserve(groups * width as usize + 8);
    let (mut bits, mut count) = (0u64, 0);
    for number in numbers {
        let number: u64 = (*number).into() as u64;
        bits |= number << count;
        count += width;
        if count >= 64 {
            out.extend_from_slice(&bits.to_le_bytes());
            count -= 64;
            bits = number >> (width - count);
        }
    }
    out.extend_from_slice(&bits.to_le_bytes());
    out.resize(end, 0);
}

/// Adds numbers with so many bits each, up to 64, without saying how many there are. They have to fill whole bytes.
pub fn pack_bits(numbers: &[u64], width: u32, out: &mut Vec<u8>) {
    let (mut bits, mut count) = (0u128, 0);
    for number in numbers {
        bits |= (*number as u128) << count;
        count += width;
        if count >= 64 {
            out.extend_from_slice(&(bits as u64).to_le_bytes());
            bits >>= 64;
            count -= 64;
        }
    }
    out.extend_from_slice(&bits.to_le_bytes()[..count as usize / 8]);
}

/// How many bits the numbers below this need. At least one, because some readers don't expect 0.
pub fn width_for(count: usize) -> u32 {
    (usize::BITS - count.saturating_sub(1).leading_zeros()).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A simple version of a reader.
    fn decode(mut bytes: &[u8], width: u32, count: usize) -> Vec<u32> {
        let mut numbers = vec![];
        while numbers.len() < count {
            let (mut header, mut shift) = (0u64, 0);
            loop {
                let byte = bytes[0];
                bytes = &bytes[1..];
                header |= ((byte & 0x7f) as u64) << shift;
                shift += 7;
                if byte < 0x80 {
                    break;
                }
            }
            if header & 1 == 0 {
                let len = width.div_ceil(8) as usize;
                let number = bytes[..len].iter().rev().fold(0, |number, byte| number << 8 | *byte as u32);
                numbers.extend(vec![number; header as usize / 2]);
                bytes = &bytes[len..];
            } else {
                let bits = header as usize / 2 * 8 * width as usize;
                let bit = |at: usize| (bytes[at / 8] >> (at % 8) & 1) as u32;
                numbers.extend((0..bits / width as usize).map(|number| (0..width as usize).map(|i| bit(number * width as usize + i) << i).sum::<u32>()));
                bytes = &bytes[bits / 8..];
            }
        }
        assert!(bytes.is_empty() && numbers.len() < count + 8);
        numbers.truncate(count);
        numbers
    }

    #[test]
    fn runs_and_others() {
        let mut state = 5;
        for round in 0..2000 {
            let mut next = |below: u64| random::next(&mut state) % below;
            let width = 1 + next(24) as u32;
            let mut numbers: Vec<u32> = vec![];
            for _ in 0..next(8) {
                let (count, is_run) = (next([5, 20, 600][round % 3]), next(2) == 0);
                let value = next(1 << width) as u32;
                numbers.extend((0..count).map(|_| if is_run { value } else { next(1 << width) as u32 }));
            }
            let mut bytes = vec![];
            encode(&numbers, width, &mut bytes);
            assert_eq!(decode(&bytes, width, numbers.len()), numbers, "{width} bits");
        }
        let mut bytes = vec![];
        encode(&[1u32; 1000], 1, &mut bytes);
        assert_eq!(bytes, [0xd0, 0x0f, 1]);
        assert_eq!([0, 1, 2, 3, 4, 5, 256, 257].map(width_for), [1, 1, 1, 2, 2, 3, 8, 9]);
    }
}
