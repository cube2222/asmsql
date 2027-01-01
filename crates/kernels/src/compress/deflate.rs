//! Compresses with gzip.
//!
//! It works like [zstd](super::zstd), but in a simpler way: literals and copies share one Huffman code, and copies are at most 258 bytes long, from at most 32 KB before.
//!
//! See the formats of [deflate](https://www.rfc-editor.org/rfc/rfc1951) and of [gzip](https://www.rfc-editor.org/rfc/rfc1952). A file is a single stream, but its parts are
//! compressed on their own, so that several threads can do that. Each of them ends with a whole byte, which takes an empty block.

use super::{bits::BitWriter, lengths::code_lengths};

/// How far back copies can be.
const WINDOW: usize = 32 << 10;
const LONGEST: usize = 258;

/// How many literals and copies a block has. Each of them has its own codes.
const IN_BLOCK: usize = 1 << 14;

/// The end of a block.
const END: usize = 256;

/// For each code of a length: the smallest one, and how many more bits it has.
const LENGTHS: [(u16, u8); 29] = {
    let mut codes = [(0, 0); 29];
    let (mut code, mut base) = (0, 3);
    while code < 28 {
        let bits = if code < 8 { 0 } else { code / 4 - 1 };
        codes[code] = (base, bits as u8);
        base += 1 << bits;
        code += 1;
    }
    codes[28] = (258, 0);
    codes
};

/// The same for distances.
const DISTANCES: [(u16, u8); 30] = {
    let mut codes = [(0, 0); 30];
    let (mut code, mut base) = (0, 1u32);
    while code < 30 {
        let bits = if code < 4 { 0 } else { code / 2 - 1 };
        codes[code] = (base as u16, bits as u8);
        base += 1 << bits;
        code += 1;
    }
    codes
};

static CODE_OF_LENGTH: [u8; LONGEST + 1] = {
    let mut all = [0; LONGEST + 1];
    let (mut code, mut len) = (0, 3);
    while len <= LONGEST {
        while code + 1 < 29 && LENGTHS[code + 1].0 as usize <= len {
            code += 1;
        }
        all[len] = code as u8;
        len += 1;
    }
    all
};

#[inline(always)]
fn code_of_distance(distance: u16) -> usize {
    let less = distance as u32 - 1;
    if less < 4 { less as usize } else { (2 * less.ilog2() + (less >> (less.ilog2() - 1) & 1)) as usize }
}

/// A literal if the distance is 0, and otherwise a copy.
#[derive(Clone, Copy)]
struct Step {
    len: u16,
    distance: u16,
}

/// What comes before the first part of a file. There's no name and no time in it, so that the same rows always give the same file.
pub const START: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];

/// What comes after the last one, given the [checksum](Checksum) and the size of everything before compressing.
pub fn end(checksum: u32, size: u64) -> Vec<u8> {
    // An empty block that's the last one, with the codes that need no table.
    [&[3, 0][..], &checksum.to_le_bytes(), &(size as u32).to_le_bytes()].concat()
}

/// Adds a part of a file to `out`.
pub fn compress(input: &[u8], out: &mut Vec<u8>) {
    let mut bits = BitWriter::after(std::mem::take(out));
    let bits_of_places = (usize::BITS - input.len().leading_zeros()).clamp(8, 15);
    let mut places = vec![0u32; 1 << bits_of_places];
    let word = |at: usize| unsafe { input.as_ptr().add(at).cast::<u64>().read_unaligned() };
    // 5 bytes, because shorter copies from far away save nothing.
    let slot = |word: u64| ((word << 24).wrapping_mul(0x9fb2_1c65_1e98_df25) >> (64 - bits_of_places)) as usize;
    let (mut at, last) = (0, input.len().saturating_sub(16));
    let mut steps: Vec<Step> = Vec::with_capacity(IN_BLOCK + 1);
    // Without anything to copy, it looks at fewer places.
    let mut start = 0;
    while at < input.len() {
        let mut done = at;
        while steps.len() < IN_BLOCK && at < input.len() {
            if at >= last {
                at = input.len();
            } else {
                let bytes = word(at);
                let from = std::mem::replace(&mut places[slot(bytes)], at as u32) as usize;
                if from >= at || at - from > WINDOW || (word(from) ^ bytes) << 24 != 0 {
                    at += 1 + ((at - done) >> 6);
                    continue;
                }
                let mut len = 5;
                while len + 8 <= LONGEST && at + len + 8 <= input.len() && word(at + len) == word(from + len) {
                    len += 8;
                }
                while len < LONGEST && at + len < input.len() && input[at + len] == input[from + len] {
                    len += 1;
                }
                steps.extend(input[done..at].iter().map(|byte| Step { len: *byte as u16, distance: 0 }));
                steps.push(Step { len: len as u16, distance: (at - from) as u16 });
                places[slot(word(at + 2))] = at as u32 + 2;
                at += len;
                done = at;
                if at < last {
                    places[slot(word(at - 1))] = at as u32 - 1;
                }
            }
        }
        let at_most = at.min(input.len());
        steps.extend(input[done..at_most].iter().map(|byte| Step { len: *byte as u16, distance: 0 }));
        at = at_most;
        write_block(&steps, &input[start..at], &mut bits);
        steps.clear();
        start = at;
    }
    // An empty block without compression, which starts at a whole byte.
    bits.add(0, 3);
    bits.align();
    bits.bytes.extend([0, 0, 0xff, 0xff]);
    *out = bits.bytes;
}

/// Writes a block with codes of its own, or as it is if that's smaller.
fn write_block(steps: &[Step], bytes: &[u8], out: &mut BitWriter) {
    let (mut symbols, mut distances) = ([0u32; 286], [0u32; 30]);
    symbols[END] = 1;
    for step in steps {
        if step.distance == 0 {
            symbols[step.len as usize] += 1;
        } else {
            symbols[257 + CODE_OF_LENGTH[step.len as usize] as usize] += 1;
            distances[code_of_distance(step.distance)] += 1;
        }
    }
    // There have to be two of each for a code that uses all of its room. Some decoders insist on that.
    for counts in [&mut symbols[..], &mut distances[..]] {
        for symbol in 0..2 {
            if counts.iter().filter(|count| **count > 0).count() < 2 && counts[symbol] == 0 {
                counts[symbol] = 1;
            }
        }
    }
    let (symbol_lengths, distance_lengths) = (code_lengths(&symbols, 15), code_lengths(&distances, 15));
    let table = Table::new(&symbol_lengths, &distance_lengths);
    let of_symbols: u64 = symbols.iter().zip(&symbol_lengths).enumerate().map(|(symbol, (count, length))| *count as u64 * (*length as u64 + if symbol > END { LENGTHS[symbol - 257].1 as u64 } else { 0 })).sum();
    let of_distances: u64 = distances.iter().zip(&distance_lengths).zip(DISTANCES).map(|((count, length), (_, more))| *count as u64 * (*length + more) as u64).sum();
    if (of_symbols + of_distances + table.bits()) / 8 >= bytes.len() as u64 {
        for part in bytes.chunks(65_535) {
            out.add(0, 3);
            out.align();
            let len = part.len() as u16;
            out.bytes.extend([len.to_le_bytes(), (!len).to_le_bytes()].concat());
            out.bytes.extend_from_slice(part);
        }
        return;
    }
    out.add(2 << 1, 3);
    table.write(out);
    let (symbols, distances) = (codes(&symbol_lengths), codes(&distance_lengths));
    let add = |(code, length): (u16, u8), out: &mut BitWriter| out.add(code as u64, length as u32);
    for Step { len, distance } in steps {
        if *distance == 0 {
            add(symbols[*len as usize], out);
        } else {
            let code = CODE_OF_LENGTH[*len as usize] as usize;
            let (base, more) = LENGTHS[code];
            add(symbols[257 + code], out);
            out.add((len - base) as u64, more as u32);
            out.flush();
            let code = code_of_distance(*distance);
            let (base, more) = DISTANCES[code];
            add(distances[code], out);
            out.add((distance - base) as u64, more as u32);
        }
        out.flush();
    }
    add(symbols[END], out);
    out.flush();
}

/// The codes for some lengths. Decoders read them from their first bit on, so these are turned around.
fn codes(lengths: &[u8]) -> Vec<(u16, u8)> {
    let mut counts = [0u16; 16];
    lengths.iter().filter(|length| **length > 0).for_each(|length| counts[*length as usize] += 1);
    let mut next = [0u16; 16];
    for length in 1..16 {
        next[length] = (next[length - 1] + counts[length - 1]) << 1;
    }
    let mut code = |length: &u8| {
        if *length == 0 {
            return (0, 0);
        }
        let next = &mut next[*length as usize];
        *next += 1;
        ((*next - 1).reverse_bits() >> (16 - length), *length)
    };
    lengths.iter().map(&mut code).collect()
}

/// How a decoder gets to know the lengths of the codes. They have codes themselves.
struct Table {
    counts: [usize; 2],
    /// Lengths, or 16 to 18 for several ones that are the same. Then the other number says how many.
    lengths: Vec<(u8, u8)>,
    codes: Vec<(u16, u8)>,
}

/// In which order the lengths of the codes for lengths are written.
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

impl Table {
    fn new(symbols: &[u8], distances: &[u8]) -> Table {
        let count = |lengths: &[u8], least: usize| lengths.iter().rposition(|length| *length > 0).map_or(0, |last| last + 1).max(least);
        let counts = [count(symbols, 257), count(distances, 1)];
        let all = [&symbols[..counts[0]], &distances[..counts[1]]].concat();
        let (mut lengths, mut at) = (vec![], 0);
        while at < all.len() {
            let length = all[at];
            let same = all[at..].iter().take_while(|other| **other == length).count();
            let (step, taken) = match (length, same) {
                (0, 11..) => ((18, (same.min(138) - 11) as u8), same.min(138)),
                (0, 3..) => ((17, same as u8 - 3), same),
                // The length itself comes first.
                (1.., 4..) => {
                    lengths.push((length, 0));
                    let more = (same - 1).min(6);
                    ((16, more as u8 - 3), more + 1)
                }
                _ => ((length, 0), 1),
            };
            lengths.push(step);
            at += taken;
        }
        let mut frequencies = [0; 19];
        lengths.iter().for_each(|(symbol, _)| frequencies[*symbol as usize] += 1);
        for symbol in 0..2 {
            if frequencies.iter().filter(|count| **count > 0).count() < 2 && frequencies[symbol] == 0 {
                frequencies[symbol] = 1;
            }
        }
        Table { counts, lengths, codes: codes(&code_lengths(&frequencies, 7)) }
    }

    fn of_codes(&self) -> usize {
        ORDER.iter().rposition(|symbol| self.codes[*symbol].1 > 0).map_or(4, |last| (last + 1).max(4))
    }

    fn bits(&self) -> u64 {
        let of_lengths: u64 = self.lengths.iter().map(|(symbol, _)| self.codes[*symbol as usize].1 as u64 + more_bits(*symbol) as u64).sum();
        17 + 3 * self.of_codes() as u64 + of_lengths
    }

    fn write(&self, out: &mut BitWriter) {
        out.add(self.counts[0] as u64 - 257, 5);
        out.add(self.counts[1] as u64 - 1, 5);
        out.add(self.of_codes() as u64 - 4, 4);
        out.flush();
        for symbol in &ORDER[..self.of_codes()] {
            out.add(self.codes[*symbol].1 as u64, 3);
            out.flush();
        }
        for (symbol, more) in &self.lengths {
            let (code, length) = self.codes[*symbol as usize];
            out.add(code as u64, length as u32);
            out.add(*more as u64, more_bits(*symbol));
            out.flush();
        }
    }
}

fn more_bits(symbol: u8) -> u32 {
    match symbol {
        16 => 2,
        17 => 3,
        18 => 7,
        _ => 0,
    }
}

// ---- The checksum ----

/// The CRC-32 of some bytes. ARM64 has an instruction for it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Checksum {
    pub value: u32,
    pub size: u64,
}

const POLYNOMIAL: u32 = 0xedb8_8320;

impl Checksum {
    pub fn of(bytes: &[u8]) -> Checksum {
        let mut checksum = Checksum::default();
        checksum.add(bytes);
        checksum
    }

    /// The same for more bytes after these.
    pub fn add(&mut self, bytes: &[u8]) {
        // Every ARM64 CPU that we run on has it.
        self.value = unsafe { add_to(self.value, bytes) };
        self.size += bytes.len() as u64;
    }

    /// The one of these bytes with others after them.
    pub fn then(self, other: Checksum) -> Checksum {
        // Each byte after it multiplies a checksum with x^8. These are polynomials whose coefficients are bits.
        let mut value = self.value;
        let (mut left, mut power) = (other.size, multiply(1 << 30, 1 << 30));
        // x^2 so far, and x^8 is that to the fourth.
        power = multiply(power, power);
        power = multiply(power, power);
        while left > 0 {
            if left & 1 == 1 {
                value = multiply(value, power);
            }
            power = multiply(power, power);
            left >>= 1;
        }
        Checksum { value: value ^ other.value, size: self.size + other.size }
    }
}

/// Of two polynomials, without the multiples of the one of the checksum. The highest bit is the coefficient of 1.
fn multiply(a: u32, mut b: u32) -> u32 {
    let mut product = 0;
    for bit in (0..32).rev() {
        if a >> bit & 1 == 1 {
            product ^= b;
        }
        b = b >> 1 ^ if b & 1 == 1 { POLYNOMIAL } else { 0 };
    }
    product
}

#[target_feature(enable = "crc")]
fn add_to(before: u32, bytes: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32b, __crc32d};
    let (words, rest) = bytes.as_chunks::<8>();
    let value = words.iter().fold(!before, |value, word| __crc32d(value, u64::from_le_bytes(*word)));
    !rest.iter().fold(value, |value, byte| __crc32b(value, *byte))
}

/// A whole file with gzip.
pub fn file(bytes: &[u8]) -> Vec<u8> {
    let mut all = START.to_vec();
    compress(bytes, &mut all);
    let Checksum { value, size } = Checksum::of(bytes);
    all.extend(end(value, size));
    all
}
