//! The hash that Bloom filters in Parquet files are made of. See [its specification](https://github.com/Cyan4973/xxHash/blob/v0.7.0/doc/xxhash_spec.md). The seed is always 0.

const PRIMES: [u64; 5] = [0x9e37_79b1_85eb_ca87, 0xc2b2_ae3d_27d4_eb4f, 0x1656_67b1_9e37_79f9, 0x85eb_ca77_c2b2_ae63, 0x27d4_eb2f_1656_67c5];

fn round(state: u64, input: u64) -> u64 {
    state.wrapping_add(input.wrapping_mul(PRIMES[1])).rotate_left(31).wrapping_mul(PRIMES[0])
}

pub fn hash(bytes: &[u8]) -> u64 {
    let (blocks, mut rest) = bytes.as_chunks::<32>();
    let mut hash = if blocks.is_empty() {
        PRIMES[4]
    } else {
        let mut states = [PRIMES[0].wrapping_add(PRIMES[1]), PRIMES[1], 0, 0u64.wrapping_sub(PRIMES[0])];
        for block in blocks {
            for (state, input) in states.iter_mut().zip(block.as_chunks::<8>().0) {
                *state = round(*state, u64::from_le_bytes(*input));
            }
        }
        let mixed = states.iter().zip([1, 7, 12, 18]).fold(0u64, |hash, (state, by)| hash.wrapping_add(state.rotate_left(by)));
        states.iter().fold(mixed, |hash, state| (hash ^ round(0, *state)).wrapping_mul(PRIMES[0]).wrapping_add(PRIMES[3]))
    };
    hash = hash.wrapping_add(bytes.len() as u64);
    while let Some((input, after)) = rest.split_first_chunk::<8>() {
        hash = (hash ^ round(0, u64::from_le_bytes(*input))).rotate_left(27).wrapping_mul(PRIMES[0]).wrapping_add(PRIMES[3]);
        rest = after;
    }
    if let Some((input, after)) = rest.split_first_chunk::<4>() {
        hash = (hash ^ (u32::from_le_bytes(*input) as u64).wrapping_mul(PRIMES[0])).rotate_left(23).wrapping_mul(PRIMES[1]).wrapping_add(PRIMES[2]);
        rest = after;
    }
    for byte in rest {
        hash = (hash ^ (*byte as u64).wrapping_mul(PRIMES[4])).rotate_left(11).wrapping_mul(PRIMES[0]);
    }
    hash = (hash ^ hash >> 33).wrapping_mul(PRIMES[1]);
    hash = (hash ^ hash >> 29).wrapping_mul(PRIMES[2]);
    hash ^ hash >> 32
}

#[cfg(test)]
mod tests {
    use super::*;

    /// From other implementations.
    #[test]
    fn known_hashes() {
        for (text, expected) in [("", 0xef46_db37_51d8_e999), ("a", 0xd24e_c4f1_a98c_6e5b), ("abc", 0x44bc_2cf5_ad77_0999), ("Nobody inspects the spammish repetition", 0xfbce_a83c_8a37_8bf1)] {
            assert_eq!(hash(text.as_bytes()), expected, "{text}");
        }
    }
}
