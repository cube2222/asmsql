//! `sha1`, as text: 40 hexadecimal digits.
//!
//! Each of the 80 steps of a [block](super::digest) needs the one before. New CPUs have instructions for it, but hardly anybody needs this anymore, so it's the simple way.
//!
//! [RFC 3174](https://www.rfc-editor.org/rfc/rfc3174)

use super::digest::Digest;
use backend::{B16, BitRange, Builder, D2, Mask, P, Val, Var, X};
use std::array::from_fn;

const START: [u32; 5] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476, 0xc3d2_e1f0];

/// The number that a step adds, which is the same in each of the four rounds.
const NUMBERS: [u32; 4] = [0x5a82_7999, 0x6ed9_eba1, 0x8f1b_bcdc, 0xca62_c1d6];

const STEPS: usize = 80;

/// Its state. Only the low 32 bits of the numbers matter, and the others can be anything.
pub struct Sha1([Var<X>; 5]);

impl Digest for Sha1 {
    const BLOCK: usize = 64;
    const LENGTH: usize = 8;
    const DIGITS: usize = 40;
    const IS_LITTLE_ENDIAN: bool = false;

    fn of_blocks<'a>(blocks: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
        let mut state = START;
        for block in blocks {
            let mut words: Vec<u32> = block.chunks(4).map(|bytes| u32::from_be_bytes(bytes.try_into().expect("it has 4"))).collect();
            for step in 16..STEPS {
                words.push((words[step - 3] ^ words[step - 8] ^ words[step - 14] ^ words[step - 16]).rotate_left(1));
            }
            let [mut a, mut b, mut c, mut d, mut e] = state;
            for (step, word) in words.into_iter().enumerate() {
                let mixed = match step / 20 {
                    0 => b & c | !b & d,
                    2 => b & c | b & d | c & d,
                    _ => b ^ c ^ d,
                };
                let sum = a.rotate_left(5).wrapping_add(mixed).wrapping_add(e).wrapping_add(word).wrapping_add(NUMBERS[step / 20]);
                (a, b, c, d, e) = (sum, a, b.rotate_left(30), c, d);
            }
            state = from_fn(|i| state[i].wrapping_add([a, b, c, d, e][i]));
        }
        state.iter().flat_map(|number| number.to_be_bytes()).collect()
    }

    fn new(f: &mut Builder) -> Sha1 {
        Sha1(START.map(|number| {
            let number = f.constant::<X>(number as u64);
            f.variable(number)
        }))
    }

    fn add_block(&self, f: &mut Builder, block: Var<P>) {
        let [mut a, mut b, mut c, mut d, mut e] = self.0.map(|number| f.get(number));
        let mut words: Vec<Val<X>> = vec![];
        for step in 0..STEPS {
            let word = if step < 16 {
                // The first byte has the highest bits.
                let bytes = f.ldr_w(block, 4 * step);
                let turned = f.rev_x(bytes);
                f.lsr_x(turned, 32)
            } else {
                let mixed = f.eor_x(words[step - 3], words[step - 8]);
                let mixed = f.eor_x(mixed, words[step - 14]);
                let mixed = f.eor_x(mixed, words[step - 16]);
                f.ror_w(mixed, 31)
            };
            words.push(word);
            let number = f.constant::<X>(NUMBERS[step / 20] as u64);
            let sum = f.add_x(e, word);
            let sum = f.add_x(sum, number);
            let sum = match step / 20 {
                0 => {
                    let mixed = f.eor_x(c, d);
                    let mixed = f.and_x(mixed, b);
                    let mixed = f.eor_x(mixed, d);
                    f.add_x(sum, mixed)
                }
                2 => {
                    // Both sides never have the same bit, so it's also their sum.
                    let both = f.and_x(c, d);
                    let sum = f.add_x(sum, both);
                    let mixed = f.eor_x(c, d);
                    let mixed = f.and_x(mixed, b);
                    f.add_x(sum, mixed)
                }
                _ => {
                    let mixed = f.eor_x(c, d);
                    let mixed = f.eor_x(mixed, b);
                    f.add_x(sum, mixed)
                }
            };
            let turned = f.ror_w(a, 27);
            let next = f.add_x(sum, turned);
            (a, b, c, d, e) = (next, a, f.ror_w(b, 2), c, d);
        }
        for (number, more) in self.0.into_iter().zip([a, b, c, d, e]) {
            let sum = f.add_x(number, more);
            f.set(number, sum);
        }
    }

    fn finish(&self, f: &mut Builder) -> Vec<Val<B16>> {
        // The first byte of each number has its highest bits, so two of them are turned around together.
        let mut both = |first: usize, second: Option<usize>| {
            let high = f.lsl_x(self.0[first], 32);
            let bytes = match second {
                Some(second) => {
                    let low = f.and_x_imm(self.0[second], Mask(BitRange { start: 0, len: 32 }));
                    f.orr_x(high, low)
                }
                None => high,
            };
            f.rev_x(bytes)
        };
        let [first, second, third] = [both(0, Some(1)), both(2, Some(3)), both(4, None)];
        let bytes = f.fmov_d_x(first);
        let last = f.fmov_d_x(third);
        vec![f.ins_high(bytes.cast::<D2>(), second).cast(), last.cast()]
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_results() {
        // The first two are from the RFC.
        for (text, digits) in [
            ("abc", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            ("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq", "84983e441c3bd26ebaae4aa1f95129e5e54670f1"),
            ("", "da39a3ee5e6b4b0d3255bfef95601890afd80709"),
            ("The quick brown fox jumps over the lazy dog", "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12"),
        ] {
            assert_eq!(String::from_utf8(crate::text::DigestKind::Sha1.simple(text.as_bytes())).unwrap(), digits, "{text}");
        }
    }
}
