//! Simple searches in bytes. The compiler doesn't find SIMD instructions for these by itself.

use std::arch::aarch64::{uint8x16_t, vceqq_u8, vdupq_n_u8, vget_lane_u64, vld1q_u8, vorrq_u8, vreinterpret_u64_u8, vreinterpretq_u16_u8, vshrn_n_u16};

/// The place of the first byte from `from` on that is one of these.
#[inline(always)]
pub fn find<const N: usize>(bytes: &[u8], from: usize, wanted: [u8; N]) -> Option<usize> {
    let (blocks, end) = bytes[from.min(bytes.len())..].as_chunks::<16>();
    for (i, block) in blocks.iter().enumerate() {
        let hits = nibbles(hits(block, wanted));
        if hits != 0 {
            return Some(from + i * 16 + hits.trailing_zeros() as usize / 4);
        }
    }
    let at = end.iter().position(|byte| wanted.contains(byte))?;
    Some(from + blocks.len() * 16 + at)
}

/// The same for a single byte that's usually further away.
#[inline(always)]
pub fn find_far(bytes: &[u8], mut from: usize, wanted: u8) -> Option<usize> {
    for blocks in bytes[from.min(bytes.len())..].as_chunks::<16>().0.as_chunks::<4>().0 {
        let [a, b, c, d] = blocks.each_ref().map(|block| hits(block, [wanted]));
        if nibbles(either(either(a, b), either(c, d))) != 0 {
            break;
        }
        from += 64;
    }
    find(bytes, from, [wanted])
}

/// How often a byte occurs.
pub fn count(bytes: &[u8], wanted: u8) -> usize {
    // The compiler does this with SIMD, because the sums of short parts fit into single bytes.
    let part = |part: &[u8]| part.iter().map(|byte| (*byte == wanted) as u8).sum::<u8>() as usize;
    bytes.chunks(u8::MAX as usize).map(part).sum()
}

#[inline(always)]
fn hits<const N: usize>(block: &[u8; 16], wanted: [u8; N]) -> uint8x16_t {
    let bytes = unsafe { vld1q_u8(block.as_ptr()) };
    let is = |byte: u8| unsafe { vceqq_u8(bytes, vdupq_n_u8(byte)) };
    wanted.into_iter().fold(is(wanted[0]), |hits, byte| either(hits, is(byte)))
}

#[inline(always)]
fn either(a: uint8x16_t, b: uint8x16_t) -> uint8x16_t {
    unsafe { vorrq_u8(a, b) }
}

/// Four bits for each byte that's a hit.
#[inline(always)]
fn nibbles(hits: uint8x16_t) -> u64 {
    unsafe { vget_lane_u64::<0>(vreinterpret_u64_u8(vshrn_n_u16::<4>(vreinterpretq_u16_u8(hits)))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_first_one() {
        for len in 0..200 {
            for at in 0..=len {
                let mut bytes = vec![b'a'; len];
                bytes[at..].fill(b'x');
                for from in [0, at / 2, at, len] {
                    let expected = (from.max(at) < len).then_some(from.max(at));
                    assert_eq!(find(&bytes, from, [b'x']), expected);
                    assert_eq!(find(&bytes, from, [b'y', b'x', b'z']), expected);
                    assert_eq!(find_far(&bytes, from, b'x'), expected);
                }
            }
        }
        assert_eq!(find(&[], 5, [0]), None);
    }

    #[test]
    fn counts() {
        for len in [0, 1, 254, 255, 256, 1000] {
            let bytes: Vec<u8> = (0..len).map(|i| if i % 3 == 0 { b'x' } else { b'a' }).collect();
            assert_eq!((count(&bytes, b'x'), count(&vec![b'x'; len], b'x')), (len.div_ceil(3), len));
        }
    }
}
