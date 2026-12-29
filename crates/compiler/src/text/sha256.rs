//! `sha256`, as text: 64 hexadecimal digits.
//!
//! The CPU has instructions for this, which do 4 of the 64 rounds of a [block](super::digest) at once. They also calculate the words that these add: the first 16 are the
//! block itself, and each later one comes from four of the 16 before it.
//!
//! [FIPS 180-4](https://nvlpubs.nist.gov/nistpubs/FIPS/NIST.FIPS.180-4.pdf)

use super::digest::{self, Digest};
use backend::{B16, Builder, P, S4, Val, Var};
use std::{array::from_fn, sync::LazyLock};

/// The first 32 bits after the point of the square roots of the first 8 primes.
static START: LazyLock<[u32; 8]> = LazyLock::new(|| of_primes(f64::sqrt));

/// The same for the cube roots of the first 64, which the rounds add.
static ROUNDS: LazyLock<[u32; 64]> = LazyLock::new(|| of_primes(f64::cbrt));

fn of_primes<const N: usize>(root: impl Fn(f64) -> f64) -> [u32; N] {
    let mut primes = (2..).filter(|number| (2..*number).all(|divisor| number % divisor > 0));
    from_fn(|_| (root(primes.next().expect("there are more") as f64).fract() * (1_u64 << 32) as f64) as u32)
}

/// A simple version, for tests and constants.
pub fn simple(text: &[u8]) -> Vec<u8> {
    let mut state = *START;
    for block in digest::blocks::<Sha256>(text) {
        let mut words: Vec<u32> = block.as_chunks().0.iter().map(|bytes| u32::from_be_bytes(*bytes)).collect();
        for i in 16..64 {
            let (before, last) = (words[i - 15], words[i - 2]);
            let mixed = [before.rotate_right(7) ^ before.rotate_right(18) ^ before >> 3, last.rotate_right(17) ^ last.rotate_right(19) ^ last >> 10];
            words.push([words[i - 16], words[i - 7], mixed[1]].into_iter().fold(mixed[0], u32::wrapping_add));
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for (word, number) in words.into_iter().zip(*ROUNDS) {
            let mixed = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let first = [h, e & f ^ !e & g, number, word].into_iter().fold(mixed, u32::wrapping_add);
            let second = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22)).wrapping_add(a & b ^ a & c ^ b & c);
            (h, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(first), c, b, a, first.wrapping_add(second));
        }
        state = from_fn(|i| state[i].wrapping_add([a, b, c, d, e, f, g, h][i]));
    }
    digest::to_digits(state.iter().flat_map(|number| number.to_be_bytes()))
}

/// Its state, 4 numbers in each half.
pub struct Sha256([Var<S4>; 2]);

/// Turns around the bytes of each number.
fn turned(f: &mut Builder, bytes: Val<B16>) -> Val<B16> {
    let places = f.constant::<B16>(from_fn(|i| (i ^ 3) as u8));
    f.tbl_16b(bytes, places)
}

impl Digest for Sha256 {
    const DIGITS: usize = 64;
    const IS_LITTLE_ENDIAN: bool = false;

    fn new(f: &mut Builder) -> Sha256 {
        Sha256(from_fn(|half| {
            let start = f.constant::<S4>(from_fn(|i| START[4 * half + i]));
            f.variable(start)
        }))
    }

    fn add_block(&self, f: &mut Builder, block: Var<P>) {
        let mut words: [Val<S4>; 4] = from_fn(|i| {
            let bytes = f.ldr_q(block, 16 * i);
            turned(f, bytes.cast()).cast()
        });
        let [mut abcd, mut efgh] = self.0.map(|half| f.get(half));
        for (number, rounds) in ROUNDS.as_chunks().0.iter().enumerate() {
            let rounds = f.constant::<S4>(*rounds);
            let sum = f.add_4s(words[0], rounds);
            (abcd, efgh) = (f.sha256h(abcd, efgh, sum), f.sha256h2(efgh, abcd, sum));
            // The last 16 words come from others that are there by then.
            let next = if number < 12 {
                let next = f.sha256su0(words[0], words[1]);
                f.sha256su1(next, words[2], words[3])
            } else {
                words[0]
            };
            words = [words[1], words[2], words[3], next];
        }
        for (half, more) in self.0.into_iter().zip([abcd, efgh]) {
            let sum = f.add_4s(half, more);
            f.set(half, sum);
        }
    }

    fn finish(&self, f: &mut Builder) -> Vec<Val<B16>> {
        self.0.map(|half| {
            let half = f.get(half);
            turned(f, half.cast())
        }).to_vec()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn known_results() {
        // From the standard, and the empty text.
        for (text, digits) in [
            ("", "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            ("abc", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            ("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq", "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"),
        ] {
            assert_eq!(String::from_utf8(super::simple(text.as_bytes())).unwrap(), digits, "{text}");
        }
    }
}
