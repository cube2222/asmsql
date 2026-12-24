//! The hash function for keys. Generated code has its own versions of it, one with SIMD and one
//! without, which have to give the same result.
//!
//! Its first bits choose the partition, and the ones after that the slot in a hash table. The last
//! ones are weaker.
//!
//! Texts have another one, whose results then go into this one like any other number.

use crate::{SHORT_TEXT, Text, generate::first_bytes};
use backend::{B16, Builder, Cond, D2, Function, P, Q, Val, Var, X, aes_round};
use std::array::from_fn;

pub const MULTIPLIER: u32 = 0x9e37_79b1;
pub const LAST_MULTIPLIER: u32 = 0x85eb_ca77;
pub const SHIFT: usize = 15;

/// Values with 64 bits are two words, first the low one.
pub fn hash(words: impl IntoIterator<Item = u32>) -> u32 {
    let mixed = words.into_iter().fold(0, |hash: u32, word| {
        let hash = (hash ^ word).wrapping_mul(MULTIPLIER);
        hash ^ hash >> SHIFT
    });
    mixed.wrapping_mul(LAST_MULTIPLIER)
}

/// Texts are read in blocks of this many registers. Even the last block is read as a whole, so that most texts take the
/// same path, and the CPU doesn't have to guess how long they are.
const REGISTERS: usize = 4;
const BLOCK: usize = REGISTERS * 16;

/// The first digits of pi.
const KEYS: [[u64; 2]; REGISTERS] = [
    [0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7344],
    [0xa409_3822_299f_31d0, 0x082e_fa98_ec4e_6c89],
    [0x4528_21e6_38d0_1377, 0xbe54_66cf_34e9_0c6c],
    [0xc0ac_29b7_c97c_50dd, 0x3f84_d5b5_b547_0917],
];

fn bytes([low, high]: [u64; 2]) -> [u8; 16] {
    (u128::from(high) << 64 | u128::from(low)).to_le_bytes()
}

/// A simple version of the hash for texts, which is made of rounds of AES. A changed byte only reaches 4 others in the first
/// round, and all of them in the second one.
///
/// So each register goes through two rounds on its own, before they are combined. After a single one, a second change in
/// another register would too often cancel the first one, for example if two numbers only differ in a few digits.
pub fn of_text(text: &[u8]) -> i32 {
    let Text { first, rest } = Text::new(text);
    let mut state = if text.len() <= SHORT_TEXT {
        aes_round(bytes([first, rest]), bytes(KEYS[0]))
    } else {
        text.chunks(BLOCK).fold(bytes([first, first]), |state, block| {
            let mixed = KEYS.iter().enumerate().map(|(number, key)| {
                let register = from_fn(|i| block.get(number * 16 + i).copied().unwrap_or(0));
                aes_round(aes_round(register, bytes(*key)), bytes(KEYS[0]))
            });
            let mixed = mixed.reduce(|a, b| from_fn(|i| a[i] ^ b[i])).unwrap();
            aes_round(state, mixed)
        })
    };
    for key in &KEYS[1..3] {
        state = aes_round(state, bytes(*key));
    }
    i32::from_le_bytes(*state.first_chunk().unwrap())
}

/// The kernel for the hashes of many texts, see [`TextFn`](crate::TextFn).
pub fn of_texts() -> Function {
    let mut f = Builder::new();
    let (input, left, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let (long, last, finish, done) = (f.label(), f.label(), f.label(), f.label());
    let state: Var<B16> = f.uninitialized();
    let keys = KEYS.map(|key| f.constant::<D2>(key).cast::<B16>());
    f.branch_zero(left, done);

    let next = f.place_here();
    let text = f.ldr_q(input, 0);
    let text = f.variable(text.cast::<B16>());
    let len = f.ldr_w(input, 0);
    let len = f.variable(len);
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);
    let mixed = f.aes_16b(text, keys[0]);
    f.set(state, mixed);

    f.place(finish);
    let mixed = f.aes_16b(state, keys[1]);
    let mixed = f.aes_16b(mixed, keys[2]);
    let hash = f.fmov_x_d(mixed.cast());
    f.str_w(hash, out, 0);
    for (pointer, by) in [(input, size_of::<Text>()), (out, 4)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.jump(done);

    f.place(long);
    let at = f.ldr_p(input, 8);
    let at = f.variable(at);
    let first = f.dup_lane_2d(text.fixed().cast(), 0);
    f.set(state, first.cast());
    let mix = |f: &mut Builder, mask: Option<[Val<Q>; REGISTERS]>| {
        let [(a, b), (c, d)] = [0, 32].map(|offset| f.ldp_q(at, offset));
        let mut registers = [a, b, c, d];
        if let Some(mask) = mask {
            registers = from_fn(|i| f.and::<Q>(registers[i], mask[i]));
        }
        let [a, b, c, d]: [Val<B16>; REGISTERS] = from_fn(|i| {
            let mixed = f.aes_16b(registers[i].cast::<B16>(), keys[i]);
            f.aes_16b(mixed, keys[0])
        });
        let halves: [Val<B16>; 2] = [f.eor(a, b), f.eor(c, d)];
        let mixed: Val<B16> = f.eor(halves[0], halves[1]);
        let mixed = f.aes_16b(state, mixed);
        f.set(state, mixed);
    };
    f.branch_x_imm(len, Cond::BelowEq, BLOCK, last);
    let again = f.place_here();
    mix(&mut f, None);
    let after = f.add_p_imm(at, BLOCK);
    f.set(at, after);
    let fewer = f.sub_x_imm(len, BLOCK);
    f.set(len, fewer);
    f.branch_x_imm(len, Cond::Above, BLOCK, again);

    f.place(last);
    let mask = first_bytes(&mut f, len);
    mix(&mut f, Some(mask));
    f.jump(finish);

    f.place(done);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    f.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Checks that the bits that choose partitions and slots are as good as random ones, and that no more texts share a
    /// hash than by chance. The chance that random numbers don't pass is far below one in a million.
    fn check(name: &str, texts: impl IntoIterator<Item = Vec<u8>>) {
        let texts: HashSet<Vec<u8>> = texts.into_iter().collect();
        let hashes: Vec<u32> = texts.iter().map(|text| hash([of_text(text) as u32])).collect();
        let count = hashes.len() as f64;
        for (skip, bits) in [(0, 8), (8, 8), (0, 12), (8, 12), (16, 8), (24, 8)] {
            let mut buckets = vec![0; 1 << bits];
            hashes.iter().for_each(|hash| buckets[(hash << skip >> (32 - bits)) as usize] += 1);
            let expected = count / buckets.len() as f64;
            let sum: f64 = buckets.iter().map(|count| (*count as f64 - expected).powi(2) / expected).sum();
            let free = buckets.len() as f64 - 1.0;
            assert!((sum - free).abs() < 6.0 * (2.0 * free).sqrt(), "{name}: bits {skip} to {} are uneven, {sum:.0} instead of {free}", skip + bits);
        }
        let shared = count - hashes.iter().collect::<HashSet<_>>().len() as f64;
        let expected = count * count / 2f64.powi(33);
        assert!(shared <= expected + 6.0 * expected.sqrt() + 3.0, "{name}: {shared} of {count} share a hash, instead of {expected:.1}");
    }

    #[test]
    fn texts_are_spread_evenly() {
        let numbers = || 0..200_000;
        check("numbers", numbers().map(|i| i.to_string().into_bytes()));
        check("numbers with the same length", numbers().map(|i| format!("{i:012}").into_bytes()));
        check("longer numbers", numbers().map(|i| format!("{i:020}").into_bytes()));
        check("multiples", numbers().map(|i| (i * 1000).to_string().into_bytes()));
        check("dates", numbers().map(|i| format!("2024-{:02}-{:02} {:02}:{:02}:{:02}", i % 12 + 1, i / 12 % 28 + 1, i / 336 % 24, i / 8064 % 60, i % 60).into_bytes()));
        check("only the length", (0..20_000).map(|len| vec![0; len % 5000]).chain((0..20_000).map(|len| vec![b' '; len / 4])).chain(numbers().map(|i| i.to_string().into_bytes())));
        for len in [40, 63, 64, 65, 129, 300] {
            let prefix = vec![b'x'; len];
            check("a long start", numbers().map(|i| [&prefix[..], i.to_string().as_bytes()].concat()));
            check("a long end", numbers().map(|i| [i.to_string().as_bytes(), &prefix].concat()));
            check("in the middle", numbers().map(|i| [&prefix[..len / 2], format!("{i:06}").as_bytes(), &prefix[len / 2..]].concat()));
        }
        // All texts that differ from the same one in a single byte, or in two bits.
        for len in [8, 12, 13, 16, 17, 40, 64, 100, 200] {
            let change = |changes: &[(usize, u8)]| {
                let mut text = vec![b'a'; len];
                changes.iter().for_each(|(at, by)| text[*at] ^= by);
                text
            };
            let bytes = (0..len).flat_map(|at| (0..=255).map(move |by| (at, by)));
            let bits = |i: usize| (i / 8, 1 << (i % 8));
            let pairs = (0..len * 8).flat_map(|a| (0..a).map(move |b| [a, b].map(bits))).step_by(1 + len * len / 6000);
            check("a changed byte or two bits", bytes.map(|byte| change(&[byte])).chain(pairs.map(|pair| change(&pair))));
        }
        let words = ["red", "green", "blue", "small", "large", "0123456789abcdef", "0123456789abcdeg", "\0", "\0\0"];
        check("words in any order", numbers().map(|i| (0..6).map(|at| words[i / 9usize.pow(at) % 9]).collect::<Vec<_>>().join(" ").into_bytes()));
        let blocks = |i: usize| (0..8).flat_map(move |at| [b'a' + (i >> (2 * at) & 3) as u8; 16]).collect::<Vec<u8>>();
        check("repeated blocks", (0..1 << 16).map(blocks));
    }
}
