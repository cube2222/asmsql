//! The hash function for keys. Generated code has its own versions of it, one with SIMD and one
//! without, which have to give the same result.
//!
//! Its first bits choose the partition, and the ones after that the slot in a hash table. The last
//! ones are weaker.
//!
//! Texts have another one, whose results then go into this one like any other number.

use crate::{Bytes, SHORT_TEXT, generate::first_bytes, text::{address, length}};
use backend::{B16, Builder, Cond, D2, Function, Label, P, Q, Val, Var, X, aes_round};
use std::array::from_fn;

pub const MULTIPLIER: u32 = 0x9e37_79b1;
pub const LAST_MULTIPLIER: u32 = 0x85eb_ca77;
pub const SHIFT: usize = 15;

/// Where the hashes of a part of a statement start. Every grouping in there has [its own](Hashing::of_grouping).
///
/// Hash tables are in the order of the hashes, and so are the rows that are made from them. If another grouping with the same hashes reads these rows, thousands of them in a row
/// belong to neighboring slots of a table that's much smaller than all rows. Each of them then has to pass more and more of the others, so the time grows with the square of
/// their number: grouping 6 million groups again took half a minute. That's why a grouping can't be made from this directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hashing {
    pub seed: u32,
    /// Only these bits are used. Anything but all of them is for tests.
    pub mask: u32,
}

/// How the hashes of a single grouping are calculated. The default is for everything that isn't one, and whose order doesn't matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GroupHashing {
    pub seed: u32,
    /// Only these bits are used. Anything but all of them is for tests.
    pub mask: u32,
}

impl Default for Hashing {
    fn default() -> Self {
        Hashing { seed: 0, mask: u32::MAX }
    }
}

impl Default for GroupHashing {
    fn default() -> Self {
        GroupHashing { seed: 0, mask: u32::MAX }
    }
}

impl Hashing {
    /// For a part of a statement, by its number. See [`seed_for_file`] for `seed`.
    pub fn of_part(number: usize, seed: u32, mask: u32) -> Self {
        Hashing { seed: hash(seed, [number as u32]), mask }
    }

    /// For one of the groupings of a part, by its number.
    pub fn of_grouping(self, number: usize) -> GroupHashing {
        GroupHashing { seed: hash(self.seed, [number as u32 + 1]), mask: self.mask }
    }

    /// For groupings before all others of the same part, which are numbered on their own.
    pub fn of_groups_before(self) -> Self {
        Hashing { seed: hash(self.seed, [u32::MAX]), ..self }
    }
}

/// A seed for a statement that writes its rows to a file. Whoever reads that would otherwise start with the same seed again. It goes by the versions of the files that the
/// statement reads. So it's also another one if the same statement reads what it has written before, as in `COPY (SELECT DISTINCT * FROM 'a.csv') TO 'a.csv'`, but it stays
/// the same for as long as they do. All other statements use 0.
pub fn seed_for_file(versions: impl IntoIterator<Item = Vec<u8>>) -> u32 {
    versions.into_iter().fold(1, |seed, version| hash(seed, [of_text(&version) as u32]))
}

/// Values with 64 bits are two words, first the low one.
pub fn hash(seed: u32, words: impl IntoIterator<Item = u32>) -> u32 {
    let mixed = words.into_iter().fold(seed, |hash: u32, word| {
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

pub fn bytes([low, high]: [u64; 2]) -> [u8; 16] {
    (u128::from(high) << 64 | u128::from(low)).to_le_bytes()
}

/// A simple version of the hash for texts, which is made of rounds of AES. A changed byte only reaches 4 others in the first
/// round, and all of them in the second one.
///
/// So each register goes through two rounds on its own, before they are combined. After a single one, a second change in
/// another register would too often cancel the first one, for example if two numbers only differ in a few digits.
pub fn of_text(text: &[u8]) -> i32 {
    long_of_text(text) as i32
}

/// The same with 64 bits.
pub fn long_of_text(text: &[u8]) -> i64 {
    let Bytes { first, rest } = Bytes::new(text);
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
    i64::from_le_bytes(*state.first_chunk().unwrap())
}

/// The kernel for the hashes of many texts, see [`TextFn`](crate::TextFn).
pub fn of_texts() -> Function {
    let mut f = Builder::new();
    let (input, left, out) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>());
    let done = f.label();
    let hash = TextHash::new(&mut f);
    f.branch_zero(left, done);

    let next = f.place_here();
    let (result, long) = hash.hash_at(&mut f, input);
    f.str_w(result, out, 0);
    for (pointer, by) in [(input, size_of::<Bytes>()), (out, 4)] {
        let after = f.add_p_imm(pointer, by);
        f.set(pointer, after);
    }
    let fewer = f.sub_x_imm(left, 1);
    f.set(left, fewer);
    f.branch_not_zero(left, next);
    f.jump(done);
    hash.place(&mut f, long);

    f.place(done);
    let ok = f.mov_x_imm(0);
    f.ret(ok);
    f.finish()
}

/// Emits the hash of a single text, given its two numbers.
pub fn emit_text(f: &mut Builder, first: Var<X>, rest: Var<X>) -> Val<X> {
    let result = emit_long(f, first, rest);
    f.smov_x_s(result.cast())
}

/// The same with 64 bits.
pub fn emit_long_text(f: &mut Builder, first: Var<X>, rest: Var<X>) -> Val<X> {
    let result = emit_long(f, first, rest);
    f.fmov_x_d(result.cast())
}

fn emit_long(f: &mut Builder, first: Var<X>, rest: Var<X>) -> Val<B16> {
    let hash = TextHash::new(f);
    let (long, finish) = (f.label(), f.label());
    let len = length(f, first);
    let len = f.variable(len);
    f.branch_x_imm(len, Cond::Above, SHORT_TEXT, long);
    let low = f.fmov_d_x(first);
    let text = f.ins_high(low.cast::<D2>(), rest);
    hash.start_short(f, text.cast());
    f.jump(finish);

    f.place(long);
    let at = address(f, rest);
    let at = f.variable(at);
    let first = f.dup_2d(first);
    hash.start_long(f, first, at, len);

    f.place(finish);
    hash.finish(f)
}

/// The hash of a text in generated code. It's either a short one, or one with an address.
pub struct TextHash {
    keys: [Val<B16>; REGISTERS],
    state: Var<B16>,
}

/// The code for a long text in a loop, which still has to be placed after it. So short ones don't have to jump over that.
pub struct LongText {
    text: Var<B16>,
    len: Var<X>,
    address: Var<P>,
    start: Label,
    finish: Label,
}

impl TextHash {
    pub fn new(f: &mut Builder) -> Self {
        TextHash { keys: KEYS.map(|key| f.constant::<D2>(key).cast::<B16>()), state: f.uninitialized() }
    }

    /// The hash of a text, given where its two numbers are. All 64 bits are usable, and the low half is what [`of_text`] returns.
    /// This starts new blocks.
    pub fn hash_at(&self, f: &mut Builder, address: Var<P>) -> (Val<X>, LongText) {
        let (start, finish) = (f.label(), f.label());
        let text = f.ldr_q(address, 0);
        let text = f.variable(text.cast::<B16>());
        let len = f.ldr_w(address, 0);
        let len = f.variable(len);
        f.branch_x_imm(len, Cond::Above, SHORT_TEXT, start);
        self.start_short(f, text.fixed());

        f.place(finish);
        let result = self.finish(f);
        (f.fmov_x_d(result.cast()), LongText { text, len, address, start, finish })
    }

    /// Places the code for a long text. Nothing continues here.
    pub fn place(&self, f: &mut Builder, LongText { text, len, address, start, finish }: LongText) {
        f.place(start);
        let at = f.ldr_p(address, 8);
        let at = f.variable(at);
        let first = f.dup_lane_2d(text.fixed().cast(), 0);
        self.start_long(f, first, at, len);
        f.jump(finish);
    }

    /// Takes both of its numbers.
    fn start_short(&self, f: &mut Builder, text: Val<B16>) {
        let mixed = f.aes_16b(text, self.keys[0]);
        f.set(self.state, mixed);
    }

    /// Takes the first of its numbers, twice. Changes the variables with the address and the length.
    fn start_long(&self, f: &mut Builder, first: Val<D2>, at: Var<P>, len: Var<X>) {
        let last = f.label();
        f.set(self.state, first.cast());
        f.branch_x_imm(len, Cond::BelowEq, BLOCK, last);
        let again = f.place_here();
        self.mix(f, at, None);
        let after = f.add_p_imm(at, BLOCK);
        f.set(at, after);
        let fewer = f.sub_x_imm(len, BLOCK);
        f.set(len, fewer);
        f.branch_x_imm(len, Cond::Above, BLOCK, again);

        f.place(last);
        let mask = first_bytes(f, len);
        self.mix(f, at, Some(mask));
    }

    /// Adds a block of the text, or only some of its bytes.
    fn mix(&self, f: &mut Builder, at: Var<P>, mask: Option<[Val<Q>; REGISTERS]>) {
        let [(a, b), (c, d)] = [0, 32].map(|offset| f.ldp_q(at, offset));
        let mut registers = [a, b, c, d];
        if let Some(mask) = mask {
            registers = from_fn(|i| f.and::<Q>(registers[i], mask[i]));
        }
        let [a, b, c, d]: [Val<B16>; REGISTERS] = from_fn(|i| {
            let mixed = f.aes_16b(registers[i].cast::<B16>(), self.keys[i]);
            f.aes_16b(mixed, self.keys[0])
        });
        let halves: [Val<B16>; 2] = [f.eor(a, b), f.eor(c, d)];
        let mixed: Val<B16> = f.eor(halves[0], halves[1]);
        let mixed = f.aes_16b(self.state, mixed);
        f.set(self.state, mixed);
    }

    /// The first 32 bits are the hash that [`of_text`] returns.
    fn finish(&self, f: &mut Builder) -> Val<B16> {
        let mixed = f.aes_16b(self.state, self.keys[1]);
        f.aes_16b(mixed, self.keys[2])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Rows in the order of their hashes, as they come from a grouping. For the next one, any few of them in a row have to be spread over the whole table.
    #[test]
    fn groupings_have_different_orders() {
        const ROWS: u32 = 1 << 18;
        for words in [|i: u32| [i, 0], |i: u32| [i << 12, 0], |i: u32| [i % 500, i / 500], |i: u32| [i.wrapping_mul(0x9e37_79b1), i >> 3]] {
            let files = [&b"a"[..], b"b"].map(|version| seed_for_file([version.to_vec()]));
            let of_files = [((0, files[0]), (0, 0)), ((0, files[0]), (0, files[1])), ((2, files[1]), (0, 0))];
            let of_part = |number: usize, seed: u32| Hashing::of_part(number, seed, u32::MAX);
            let of_parts = [(0, 1), (1, 0), (1, 2), (3, 4), (3, 5), (6, 200)].map(|(before, after)| ((before, 0), (after, 0)));
            let pairs = of_parts.into_iter().chain(of_files).map(|(before, after)| [before, after].map(|(number, seed)| of_part(number, seed).of_grouping(0)));
            // Several groupings of the same part.
            let within = [0, 1, 7].map(|number| of_part(number, 0)).into_iter().flat_map(|part| [[part.of_grouping(0), part.of_grouping(1)], [part.of_grouping(2), part.of_grouping(5)], [part.of_groups_before().of_grouping(0), part.of_grouping(0)]]);
            for [before, after] in pairs.chain(within) {
                let [before, after] = [before, after].map(|hashing| hashing.seed);
                let mut rows: Vec<u32> = (0..ROWS).collect();
                rows.sort_by_cached_key(|row| hash(before, words(*row)));
                for some in rows.chunks_exact(1 << 12) {
                    let mut buckets = [0; 64];
                    some.iter().for_each(|row| buckets[(hash(after, words(*row)) >> 26) as usize] += 1);
                    // 64 on average.
                    assert!(buckets.iter().all(|count| (10..150).contains(count)), "{before:?} and {after:?}: {buckets:?}");
                }
            }
        }
    }

    /// Checks that the bits that choose partitions and slots are as good as random ones, and that no more texts share a
    /// hash than by chance. The chance that random numbers don't pass is far below one in a million.
    fn check(name: &str, texts: impl IntoIterator<Item = Vec<u8>>) {
        let texts: HashSet<Vec<u8>> = texts.into_iter().collect();
        let hashes: Vec<u32> = texts.iter().map(|text| hash(0, [of_text(text) as u32])).collect();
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
