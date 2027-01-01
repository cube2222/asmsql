//! Writes Snappy with random elements of all kinds that the format allows. The unit tests of the
//! decompressor also use this file.
//!
//! `below` returns random numbers that are smaller than its argument.

use crate::Random;

/// Compresses data into random elements, not necessarily well.
pub fn compress(data: &[u8], below: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    let mut elements = vec![];
    // Where some earlier bytes with the same hash are.
    let mut seen = vec![0; 1 << 12];
    let slot = |at: usize| data[at..].first_chunk().map(|b| (u32::from_le_bytes(*b).wrapping_mul(0x1e35_a7bd) >> 20) as usize);
    let (literals, longest) = (below(4), [10, 100, usize::MAX][below(3)]);
    let mut at = 0;
    while at < data.len() {
        let matches = |offset: usize| (0..64.min(data.len() - at)).take_while(|i| data[at + i] == data[at + i - offset]).count();
        let mut offsets = vec![];
        if at > 0 {
            offsets.extend(slot(at).map(|slot| at - seen[slot]).filter(|offset| *offset > 0));
            offsets.extend([1, 4, 8, random_offset(at, below)].map(|offset| offset.min(at)));
        }
        let best = offsets.into_iter().map(|offset| (matches(offset), offset)).max().filter(|(len, _)| *len > 0);
        let len = match best {
            Some((most, offset)) if below(4) >= literals => {
                let len = if below(2) == 0 { most } else { 1 + below(most) };
                copy(offset, len, &mut elements, below);
                len
            }
            _ => {
                let len = literal_len(below).min(longest).min(data.len() - at);
                literal(&data[at..at + len], &mut elements, below);
                len
            }
        };
        for i in at..at + len {
            if let Some(slot) = slot(i)
                && below(2) == 0
            {
                seen[slot] = i;
            }
        }
        at += len;
    }
    page(data.len(), &elements)
}

pub fn literal_len(below: &mut impl FnMut(usize) -> usize) -> usize {
    1 + match below(10) {
        0..5 => below(60),
        5 => below(1000),
        6 => below(5000),
        _ => 4000 + below(80_000),
    }
}

/// How far back a copy goes. Most of them are near.
pub fn random_offset(output: usize, below: &mut impl FnMut(usize) -> usize) -> usize {
    let far = [1, 20, 2000, 70_000, usize::MAX][below(5)].min(output);
    1 + below(far)
}

/// Adds a literal.
pub fn literal(bytes: &[u8], elements: &mut Vec<u8>, below: &mut impl FnMut(usize) -> usize) {
    // The length can take more bytes than it needs.
    let len = bytes.len();
    let needed = [60, 1 << 8, 1 << 16].iter().filter(|most| len > **most).count();
    let extra = if needed == 0 && below(10) > 0 { 0 } else { needed.max(1) + below(5 - needed.max(1)) };
    elements.push(if extra == 0 { len - 1 } else { 59 + extra } as u8 * 4);
    elements.extend(&(len as u32 - 1).to_le_bytes()[..extra]);
    elements.extend(bytes);
}

/// Adds a copy of up to 64 bytes.
pub fn copy(offset: usize, len: usize, elements: &mut Vec<u8>, below: &mut impl FnMut(usize) -> usize) {
    if offset < 2048 && (4..12).contains(&len) && below(10) > 0 {
        elements.extend([(offset >> 8 << 5 | (len - 4) << 2 | 1) as u8, offset as u8]);
    } else if offset < 1 << 16 && below(20) > 0 {
        elements.push((len as u8 - 1) << 2 | 2);
        elements.extend((offset as u16).to_le_bytes());
    } else {
        elements.push((len as u8 - 1) << 2 | 3);
        elements.extend((offset as u32).to_le_bytes());
    }
}

/// Puts the elements after the length of their output.
pub fn page(mut len: usize, elements: &[u8]) -> Vec<u8> {
    let mut page = vec![];
    while len >= 0x80 {
        page.push(len as u8 | 0x80);
        len >>= 7;
    }
    page.push(len as u8);
    page.extend(elements);
    page
}

/// A page with elements that compressors rarely write, and its output.
pub fn random_page(random: &mut Random) -> (Vec<u8>, Vec<u8>) {
    let below = &mut |n| random.below(n);
    let (mut elements, mut output) = (vec![], vec![]);
    let literals = 1 + below(3);
    for _ in 0..below(60) {
        if output.is_empty() || below(3) < literals {
            let len = literal_len(below);
            let bytes: Vec<u8> = (0..len).map(|_| below(256) as u8).collect();
            literal(&bytes, &mut elements, below);
            output.extend(bytes);
        } else {
            let (offset, len) = (random_offset(output.len(), below), 1 + below(64));
            copy(offset, len, &mut elements, below);
            (0..len).for_each(|_| output.push(output[output.len() - offset]));
        }
    }
    (page(output.len(), &elements), output)
}
