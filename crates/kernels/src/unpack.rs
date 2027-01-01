//! Unpacks a few codes of any width, without a kernel for each of them. That's for short stretches, where a call would take longer than all the rest.

use std::{arch::aarch64::{int32x4_t, uint8x16_t, uint32x4_t, vandq_u32, vdupq_n_u32, vld1q_s32, vld1q_u8, vqtbl1q_u8, vreinterpretq_u32_u8, vshlq_u32}, array::from_fn};

/// How to unpack groups of 8 codes with this many bits.
#[derive(Clone, Copy)]
pub struct Unpacker {
    width: usize,
    /// Which bytes the first four codes are in, and which ones the others, from where the fifth one starts.
    tables: [uint8x16_t; 2],
    shifts: [int32x4_t; 2],
    mask: uint32x4_t,
}

impl Unpacker {
    /// With more bits, a code doesn't always fit into four bytes.
    pub const MOST_BITS: usize = 25;

    pub fn new(width: usize) -> Self {
        assert!(width <= Self::MOST_BITS);
        // In bits, from the byte where the half starts.
        let place = |half: usize, i: usize| (half * 4 + i) * width - half * width / 2 * 8;
        unsafe {
            let tables = [0, 1].map(|half| vld1q_u8(from_fn::<u8, 16, _>(|i| (place(half, i / 4) / 8 + i % 4) as u8).as_ptr()));
            let shifts = [0, 1].map(|half| vld1q_s32(from_fn::<i32, 4, _>(|i| -((place(half, i) % 8) as i32)).as_ptr()));
            Unpacker { width, tables, shifts, mask: vdupq_n_u32((1 << width) - 1) }
        }
    }

    /// How many bytes are read for so many groups, although not all of them belong to these.
    pub fn bytes(&self, groups: usize) -> usize {
        groups.saturating_sub(1) * self.width + self.width / 2 + 16
    }

    /// # Safety
    /// [`bytes`](Self::bytes) says how many can be read there.
    #[inline(always)]
    pub unsafe fn group(&self, from: *const u8) -> [uint32x4_t; 2] {
        [0, 1].map(|half| unsafe {
            let bytes = vqtbl1q_u8(vld1q_u8(from.add(half * self.width / 2)), self.tables[half]);
            vandq_u32(vshlq_u32(vreinterpretq_u32_u8(bytes), self.shifts[half]), self.mask)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_widths() {
        for width in 0..=Unpacker::MOST_BITS {
            let codes: [u32; 24] = from_fn(|i| (i as u32 + 1).wrapping_mul(0x9e37_79b9) >> 3 & ((1 << width) - 1));
            let unpacker = Unpacker::new(width);
            // Nothing else may be read, and what's there mustn't matter.
            let mut packed = vec![0u8; 3 * width];
            codes.iter().enumerate().for_each(|(i, code)| (0..width).for_each(|bit| packed[(i * width + bit) / 8] |= ((code >> bit & 1) as u8) << ((i * width + bit) % 8)));
            packed.resize(unpacker.bytes(3).max(packed.len()), 0xff);
            for (i, expected) in codes.as_chunks::<8>().0.iter().enumerate() {
                let found: [u32; 8] = unsafe { std::mem::transmute(unpacker.group(packed[i * width..].as_ptr())) };
                assert_eq!(found, *expected, "{width} bits");
            }
        }
    }
}
