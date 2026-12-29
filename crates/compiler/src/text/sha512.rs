//! `sha512`, as text with 128 hexadecimal digits, and `sha384`, which starts with other numbers and leaves out the last 32 digits.
//!
//! That's the same as [`sha256`](super::sha256) with 64 bits for each number, 80 rounds, and blocks that are twice as large. The CPU has instructions that do 2 rounds at once.
//!
//! [FIPS 180-4](https://nvlpubs.nist.gov/nistpubs/FIPS/NIST.FIPS.180-4.pdf)

use super::digest::Digest;
use backend::{B16, Builder, D2, P, Val, Var};
use std::array::from_fn;

/// The first 64 bits after the point of the square roots of the first 8 primes, and of the next 8 for `sha384`.
const START: [u64; 8] = [
    0x6a09e667f3bcc908, 0xbb67ae8584caa73b, 0x3c6ef372fe94f82b, 0xa54ff53a5f1d36f1, 0x510e527fade682d1, 0x9b05688c2b3e6c1f, 0x1f83d9abfb41bd6b, 0x5be0cd19137e2179,
];
const OTHER_START: [u64; 8] = [
    0xcbbb9d5dc1059ed8, 0x629a292a367cd507, 0x9159015a3070dd17, 0x152fecd8f70e5939, 0x67332667ffc00b31, 0x8eb44a8768581511, 0xdb0c2e0d64f98fa7, 0x47b5481dbefa4fa4,
];

/// The same for the cube roots of the first 80 primes, which the rounds add.
const ROUNDS: [u64; 80] = [
    0x428a2f98d728ae22, 0x7137449123ef65cd, 0xb5c0fbcfec4d3b2f, 0xe9b5dba58189dbbc,
    0x3956c25bf348b538, 0x59f111f1b605d019, 0x923f82a4af194f9b, 0xab1c5ed5da6d8118,
    0xd807aa98a3030242, 0x12835b0145706fbe, 0x243185be4ee4b28c, 0x550c7dc3d5ffb4e2,
    0x72be5d74f27b896f, 0x80deb1fe3b1696b1, 0x9bdc06a725c71235, 0xc19bf174cf692694,
    0xe49b69c19ef14ad2, 0xefbe4786384f25e3, 0x0fc19dc68b8cd5b5, 0x240ca1cc77ac9c65,
    0x2de92c6f592b0275, 0x4a7484aa6ea6e483, 0x5cb0a9dcbd41fbd4, 0x76f988da831153b5,
    0x983e5152ee66dfab, 0xa831c66d2db43210, 0xb00327c898fb213f, 0xbf597fc7beef0ee4,
    0xc6e00bf33da88fc2, 0xd5a79147930aa725, 0x06ca6351e003826f, 0x142929670a0e6e70,
    0x27b70a8546d22ffc, 0x2e1b21385c26c926, 0x4d2c6dfc5ac42aed, 0x53380d139d95b3df,
    0x650a73548baf63de, 0x766a0abb3c77b2a8, 0x81c2c92e47edaee6, 0x92722c851482353b,
    0xa2bfe8a14cf10364, 0xa81a664bbc423001, 0xc24b8b70d0f89791, 0xc76c51a30654be30,
    0xd192e819d6ef5218, 0xd69906245565a910, 0xf40e35855771202a, 0x106aa07032bbd1b8,
    0x19a4c116b8d2d0c8, 0x1e376c085141ab53, 0x2748774cdf8eeb99, 0x34b0bcb5e19b48a8,
    0x391c0cb3c5c95a63, 0x4ed8aa4ae3418acb, 0x5b9cca4f7763e373, 0x682e6ff3d6b2b8a3,
    0x748f82ee5defb2fc, 0x78a5636f43172f60, 0x84c87814a1f0ab72, 0x8cc702081a6439ec,
    0x90befffa23631e28, 0xa4506cebde82bde9, 0xbef9a3f7b2c67915, 0xc67178f2e372532b,
    0xca273eceea26619c, 0xd186b8c721c0c207, 0xeada7dd6cde0eb1e, 0xf57d4f7fee6ed178,
    0x06f067aa72176fba, 0x0a637dc5a2c898a6, 0x113f9804bef90dae, 0x1b710b35131c471b,
    0x28db77f523047d84, 0x32caab7b40c72493, 0x3c9ebe0a15c9bebc, 0x431d67c49c100d4c,
    0x4cc5d4becb3e42b6, 0x597f299cfc657e2a, 0x5fcb6fab3ad6faec, 0x6c44198c4a475817,
];

/// Its state, 2 numbers in each part.
pub struct Sha512<const DIGITS: usize>([Var<D2>; 4]);

fn start(digits: usize) -> [u64; 8] {
    if digits == 128 { START } else { OTHER_START }
}

/// Turns around the bytes of each number.
fn turned(f: &mut Builder, bytes: Val<B16>) -> Val<B16> {
    let places = f.constant::<B16>(from_fn(|i| (i ^ 7) as u8));
    f.tbl_16b(bytes, places)
}

/// The high half of one vector, and the low half of the next one.
fn between(f: &mut Builder, first: Val<D2>, second: Val<D2>) -> Val<D2> {
    f.ext_16b(first.cast(), second.cast(), 8).cast()
}

impl<const DIGITS: usize> Digest for Sha512<DIGITS> {
    const BLOCK: usize = 128;
    const LENGTH: usize = 16;
    const DIGITS: usize = DIGITS;
    const IS_LITTLE_ENDIAN: bool = false;

    fn of_blocks<'a>(blocks: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
        let mut state = start(DIGITS);
        for block in blocks {
            let mut words: Vec<u64> = block.as_chunks().0.iter().map(|bytes| u64::from_be_bytes(*bytes)).collect();
            for i in 16..80 {
                let (before, last) = (words[i - 15], words[i - 2]);
                let mixed = [before.rotate_right(1) ^ before.rotate_right(8) ^ before >> 7, last.rotate_right(19) ^ last.rotate_right(61) ^ last >> 6];
                words.push([words[i - 16], words[i - 7], mixed[1]].into_iter().fold(mixed[0], u64::wrapping_add));
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
            for (word, number) in words.into_iter().zip(ROUNDS) {
                let mixed = e.rotate_right(14) ^ e.rotate_right(18) ^ e.rotate_right(41);
                let first = [h, e & f ^ !e & g, number, word].into_iter().fold(mixed, u64::wrapping_add);
                let second = (a.rotate_right(28) ^ a.rotate_right(34) ^ a.rotate_right(39)).wrapping_add(a & b ^ a & c ^ b & c);
                (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(first), c, b, a, first.wrapping_add(second));
            }
            state = from_fn(|i| state[i].wrapping_add([a, b, c, d, e, f, g, h][i]));
        }
        state.iter().flat_map(|number| number.to_be_bytes()).collect()
    }

    fn new(f: &mut Builder) -> Self {
        let numbers = start(DIGITS);
        Sha512(from_fn(|part| {
            let start = f.constant::<D2>([numbers[2 * part], numbers[2 * part + 1]]);
            f.variable(start)
        }))
    }

    fn add_block(&self, f: &mut Builder, block: Var<P>) {
        let mut words: [Val<D2>; 8] = from_fn(|i| {
            let bytes = f.ldr_q(block, 16 * i);
            turned(f, bytes.cast()).cast()
        });
        let [mut ab, mut cd, mut ef, mut gh] = self.0.map(|part| f.get(part));
        for (number, rounds) in ROUNDS.as_chunks().0.iter().enumerate() {
            let rounds = f.constant::<D2>(*rounds);
            let sums = f.add_2d(words[0], rounds);
            // The first round needs `h`, which is in the high half.
            let sums = between(f, sums, sums);
            let sums = f.add_2d(gh, sums);
            let (fg, de) = (between(f, ef, gh), between(f, cd, ef));
            let added = f.sha512h(sums, fg, de);
            let next = f.add_2d(cd, added);
            (ab, cd, ef, gh) = (f.sha512h2(added, cd, ab), ab, next, ef);
            // The last 16 words come from others that are there by then.
            let next = if number < 32 {
                let next = f.sha512su0(words[0], words[1]);
                let middle = between(f, words[4], words[5]);
                f.sha512su1(next, words[7], middle)
            } else {
                words[0]
            };
            words = from_fn(|i| if i < 7 { words[i + 1] } else { next });
        }
        for (part, more) in self.0.into_iter().zip([ab, cd, ef, gh]) {
            let sum = f.add_2d(part, more);
            f.set(part, sum);
        }
    }

    fn finish(&self, f: &mut Builder) -> Vec<Val<B16>> {
        self.0.map(|part| {
            let part = f.get(part);
            turned(f, part.cast())
        }).to_vec()
    }
}

#[cfg(test)]
mod tests {
    use crate::text::DigestKind::{Sha384, Sha512};

    #[test]
    fn known_results() {
        // From the standard, and the empty text.
        for (kind, text, digits) in [
            (Sha512, "", "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"),
            (Sha512, "abc", "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"),
            (Sha384, "abc", "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"),
        ] {
            assert_eq!(String::from_utf8(kind.simple(text.as_bytes())).unwrap(), digits, "{text}");
        }
    }
}
