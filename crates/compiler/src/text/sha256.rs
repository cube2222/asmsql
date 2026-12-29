//! `sha256`, as text with 64 hexadecimal digits, and `sha224`, which starts with other numbers and leaves out the last 8 digits.
//!
//! The CPU has instructions for this, which do 4 of the 64 rounds of a [block](super::digest) at once. They also calculate the words that these add: the first 16 are the
//! block itself, and each later one comes from four of the 16 before it.
//!
//! [FIPS 180-4](https://nvlpubs.nist.gov/nistpubs/FIPS/NIST.FIPS.180-4.pdf)

use super::digest::Digest;
use backend::{B16, Builder, P, S4, Val, Var};
use std::{array::from_fn, sync::LazyLock};

/// The first 32 bits after the point of the square roots of the first 8 primes.
static START: LazyLock<[u32; 8]> = LazyLock::new(|| of_primes(f64::sqrt));

/// For `sha224`: the next 32 bits of the ones of the 8 primes after that.
const OTHER_START: [u32; 8] = [0xc1059ed8, 0x367cd507, 0x3070dd17, 0xf70e5939, 0xffc00b31, 0x68581511, 0x64f98fa7, 0xbefa4fa4];

/// The same for the cube roots of the first 64, which the rounds add.
static ROUNDS: LazyLock<[u32; 64]> = LazyLock::new(|| of_primes(f64::cbrt));

fn of_primes<const N: usize>(root: impl Fn(f64) -> f64) -> [u32; N] {
    let mut primes = (2..).filter(|number| (2..*number).all(|divisor| number % divisor > 0));
    from_fn(|_| (root(primes.next().expect("there are more") as f64).fract() * (1_u64 << 32) as f64) as u32)
}

/// Its state, 4 numbers in each half.
pub struct Sha256<const DIGITS: usize>([Var<S4>; 2]);

fn start(digits: usize) -> [u32; 8] {
    if digits == 64 { *START } else { OTHER_START }
}

/// Turns around the bytes of each number.
fn turned(f: &mut Builder, bytes: Val<B16>) -> Val<B16> {
    let places = f.constant::<B16>(from_fn(|i| (i ^ 3) as u8));
    f.tbl_16b(bytes, places)
}

impl<const DIGITS: usize> Digest for Sha256<DIGITS> {
    const BLOCK: usize = 64;
    const LENGTH: usize = 8;
    const DIGITS: usize = DIGITS;
    const IS_LITTLE_ENDIAN: bool = false;

    fn of_blocks<'a>(blocks: impl Iterator<Item = &'a [u8]>) -> Vec<u8> {
        let mut state = start(DIGITS);
        for block in blocks {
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
        state.iter().flat_map(|number| number.to_be_bytes()).collect()
    }

    fn new(f: &mut Builder) -> Self {
        let numbers = start(DIGITS);
        Sha256(from_fn(|half| {
            let start = f.constant::<S4>(from_fn(|i| numbers[4 * half + i]));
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
            assert_eq!(String::from_utf8(crate::text::DigestKind::Sha256.simple(text.as_bytes())).unwrap(), digits, "{text}");
        }
        assert_eq!(crate::text::DigestKind::Sha224.simple(b"abc"), b"23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7");
    }
}
