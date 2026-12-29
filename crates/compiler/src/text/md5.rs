//! `md5`, as text: 32 hexadecimal digits.
//!
//! Each of the 64 steps of a [block](super::digest) needs the one before. So it's about how long a single step takes, and most of these are 4 cycles here.
//!
//! [RFC 1321](https://www.rfc-editor.org/rfc/rfc1321)

use super::digest::Digest;
use backend::{B16, BitRange, Builder, D2, Mask, P, Val, Var, X};
use std::array::from_fn;

const START: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

/// How far the steps turn the bits. It's the same four numbers over and over in each of the rounds.
const TURNS: [[usize; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];

/// The number that a step adds.
fn constant(step: usize) -> u32 {
    ((step as f64 + 1.0).sin().abs() * (1_u64 << 32) as f64) as u32
}

/// Which 4 bytes of the block a step adds.
fn word(step: usize) -> usize {
    match step / 16 {
        0 => step,
        1 => 5 * step + 1,
        2 => 3 * step + 5,
        _ => 7 * step,
    }
    .rem_euclid(16)
}

const STEPS: usize = 64;

/// Its state. Only the low 32 bits of the numbers matter, and the others can be anything.
pub struct Md5([Var<X>; 4]);

impl Digest for Md5 {
    const BLOCK: usize = 64;
    const LENGTH: usize = 8;
    const DIGITS: usize = 32;
    const IS_LITTLE_ENDIAN: bool = true;

    fn of_blocks<'a>(blocks: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
        let mut state = START;
        for block in blocks {
            let [mut a, mut b, mut c, mut d] = state;
            for step in 0..STEPS {
                let mixed = match step / 16 {
                    0 => b & c | !b & d,
                    1 => d & b | !d & c,
                    2 => b ^ c ^ d,
                    _ => c ^ (b | !d),
                };
                let bytes = u32::from_le_bytes(block[4 * word(step)..][..4].try_into().expect("it has 4"));
                let sum = a.wrapping_add(mixed).wrapping_add(constant(step)).wrapping_add(bytes);
                (a, d, c, b) = (d, c, b, b.wrapping_add(sum.rotate_left(TURNS[step / 16][step % 4] as u32)));
            }
            state = from_fn(|i| state[i].wrapping_add([a, b, c, d][i]));
        }
        state.iter().flat_map(|number| number.to_le_bytes()).collect()
    }

    fn new(f: &mut Builder) -> Md5 {
        Md5(START.map(|number| {
            let number = f.constant::<X>(number as u64);
            f.variable(number)
        }))
    }

    fn add_block(&self, f: &mut Builder, block: Var<P>) {
        let [mut a, mut b, mut c, mut d] = self.0.map(|number| f.get(number));
        for step in 0..STEPS {
            let (bytes, number) = (f.ldr_w(block, 4 * word(step)), f.constant::<X>(constant(step) as u64));
            // The last result is `b`, so whatever needs it comes last.
            let sum = f.add_x(a, bytes);
            let sum = f.add_x(sum, number);
            let sum = match step / 16 {
                0 => {
                    let mixed = f.eor_x(c, d);
                    let mixed = f.and_x(mixed, b);
                    let mixed = f.eor_x(mixed, d);
                    f.add_x(sum, mixed)
                }
                1 => {
                    // Both sides never have the same bit, so it's also their sum.
                    let other = f.bic_x(c, d);
                    let sum = f.add_x(sum, other);
                    let mixed = f.and_x(b, d);
                    f.add_x(sum, mixed)
                }
                2 => {
                    let mixed = f.eor_x(c, d);
                    let mixed = f.eor_x(mixed, b);
                    f.add_x(sum, mixed)
                }
                _ => {
                    let mixed = f.orn_x(b, d);
                    let mixed = f.eor_x(mixed, c);
                    f.add_x(sum, mixed)
                }
            };
            let turned = f.ror_w(sum, 32 - TURNS[step / 16][step % 4]);
            (a, d, c, b) = (d, c, b, f.add_x(b, turned));
        }
        for (number, more) in self.0.into_iter().zip([a, b, c, d]) {
            let sum = f.add_x(number, more);
            f.set(number, sum);
        }
    }

    fn finish(&self, f: &mut Builder) -> Vec<Val<B16>> {
        let [low, high] = [[0, 1], [2, 3]].map(|[first, second]| {
            let first = f.and_x_imm(self.0[first], Mask(BitRange { start: 0, len: 32 }));
            f.add_x_lsl(first, self.0[second], 32)
        });
        let bytes = f.fmov_d_x(low);
        vec![f.ins_high(bytes.cast::<D2>(), high).cast()]
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_results() {
        // From the RFC.
        for (text, digits) in [
            ("", "d41d8cd98f00b204e9800998ecf8427e"),
            ("abc", "900150983cd24fb0d6963f7d28e17f72"),
            ("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789", "d174ab98d277d9f5a5611c2c9f419d9f"),
            ("12345678901234567890123456789012345678901234567890123456789012345678901234567890", "57edf4a22be3c955ac49da2e2107b67a"),
        ] {
            assert_eq!(String::from_utf8(crate::text::DigestKind::Md5.simple(text.as_bytes())).unwrap(), digits, "{text}");
        }
    }
}
