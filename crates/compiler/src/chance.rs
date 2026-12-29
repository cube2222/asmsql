//! Random numbers without a generator: the number for a row is calculated from the number that the row has, and a key.
//!
//! Both are the block that seven rounds of AES mix, with constants as the keys of the rounds. ARS in [Random123](https://doi.org/10.1145/2063384.2063405) works like that as well. There,
//! five rounds are the fewest that pass all statistical tests, and seven are recommended. Nobody should use these numbers for secrets.

use crate::hash::bytes;
use backend::{B16, Builder, D2, Val, aes_round};

/// The digits of pi.
const ROUNDS: [[u64; 2]; 7] = [
    [0x243f_6a88_85a3_08d3, 0x1319_8a2e_0370_7344],
    [0xa409_3822_299f_31d0, 0x082e_fa98_ec4e_6c89],
    [0x4528_21e6_38d0_1377, 0xbe54_66cf_34e9_0c6c],
    [0xc0ac_29b7_c97c_50dd, 0x3f84_d5b5_b547_0917],
    [0x9216_d5d9_8979_fb1b, 0xd131_0ba6_98df_b5ac],
    [0x2ffd_72db_d01a_dfb7, 0xb8e1_afed_6a26_7e96],
    [0xba7c_9045_f12c_7f99, 0x24a1_9947_b391_6cf7],
];

/// 64 random bits for a number and a key.
pub fn random_bits(number: i64, key: i64) -> i64 {
    let state = ROUNDS.iter().fold(bytes([number as u64, key as u64]), |state, round| aes_round(state, bytes(*round)));
    i64::from_le_bytes(*state.first_chunk().expect("it has 16 bytes"))
}

/// The same for two numbers at once.
pub fn emit_random_bits(f: &mut Builder, numbers: Val<D2>, key: i64) -> Val<D2> {
    let key: Val<D2> = f.constant([key as u64; 2]);
    let blocks = [f.uzp1_2d(numbers, key), f.uzp2_2d(numbers, key)];
    let [low, high] = blocks.map(|block| {
        let mut state: Val<B16> = block.cast();
        for round in ROUNDS {
            let round: Val<D2> = f.constant(round);
            state = f.aes_16b(state, round.cast());
        }
        state.cast::<D2>()
    });
    f.uzp1_2d(low, high)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever the numbers and the keys have in common, each bit is 1 for half of them, and has nothing to do with the bit for the next number, or for the next key.
    #[test]
    fn bits_are_independent() {
        const COUNT: usize = 1 << 16;
        // With this many, the share of ones is hardly ever further from a half than this.
        let is_half = |ones: u32| (ones as f64 - COUNT as f64 / 2.0).abs() < 5.0 * (COUNT as f64).sqrt() / 2.0;
        for step in [1, 7, 1 << 20, 1 << 40] {
            for key in [0, 1, -1, i64::MAX] {
                let of = |i: usize, key: i64| random_bits(i as i64 * step, key);
                let mut ones = [[0u32; 64]; 4];
                for i in 0..COUNT {
                    let bits = of(i, key);
                    for (counts, others) in ones.iter_mut().zip([0, of(i + 1, key), of(i, key.wrapping_add(1)), bits.rotate_left(1)]) {
                        counts.iter_mut().enumerate().for_each(|(bit, count)| *count += ((bits ^ others) >> bit & 1) as u32);
                    }
                }
                for (number, counts) in ones.iter().enumerate() {
                    assert_eq!(counts.iter().position(|ones| !is_half(*ones)), None, "step {step}, key {key}, test {number}");
                }
            }
        }
    }
}
