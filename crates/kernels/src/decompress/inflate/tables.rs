//! The codes of a block, and the tables for looking them up.
//!
//! ```text
//! next bits    ...0110 1 011        codes a = 011, b = 1
//! entry        a and b, 4 bits      what comes after both
//! ```
//!
//! Each entry of a first table stands for one way in which the next bits can go on. If there's room for more than one code, it has up to three literals and what comes after them. Codes
//! that are longer have a second table.

use crate::generate::deflate::{DISTANCE_BITS, Distance, MOST_BITS, SYMBOL_BITS, Symbol};
use std::sync::OnceLock;

/// The most entries that all codes can need, with the second tables and any size of the first one.
const MOST_SYMBOLS: usize = 4652;
const MOST_DISTANCES: usize = 768;

/// Up to how many bits a block isn't worth larger tables.
pub const SMALL_BLOCK: u64 = 8 * 2000;

#[derive(Clone, Copy, Debug)]
pub enum Broken {
    /// There's something that can't be there.
    Data,
    /// It goes on after the last byte.
    TooShort,
}

type Result<T> = std::result::Result<T, Broken>;

fn require(is_fine: bool) -> Result<()> {
    if is_fine { Ok(()) } else { Err(Broken::Data) }
}

/// The symbols for literals and lengths, without their codes.
const SYMBOLS: [Symbol; 288] = {
    let mut symbols = [Symbol::BROKEN; 288];
    let mut number = 0;
    while number < 256 {
        symbols[number] = Symbol::literal(number as u8);
        number += 1;
    }
    symbols[256] = Symbol::end();
    let mut smallest = 3;
    while number < 284 {
        let code = number as u32 - 256;
        let more = if code < 8 { 0 } else { code / 4 - 1 };
        symbols[number + 1] = Symbol::length(smallest, more);
        smallest += 1 << more;
        number += 1;
    }
    symbols[285] = Symbol::length(258, 0);
    symbols
};

const DISTANCES: [Distance; 32] = {
    let mut distances = [Distance::BROKEN; 32];
    let (mut code, mut smallest) = (0, 1);
    while code < 30 {
        let more = if code < 4 { 0 } else { code as u32 / 2 - 1 };
        distances[code] = Distance::new(smallest, more);
        smallest += 1 << more;
        code += 1;
    }
    distances
};

pub struct Tables {
    pub symbols: Box<[Symbol; MOST_SYMBOLS]>,
    pub distances: Box<[Distance; MOST_DISTANCES]>,
    /// How many bits select an entry in the first ones.
    pub symbol_bits: u32,
    pub distance_bits: u32,
}

impl Default for Tables {
    fn default() -> Self {
        Tables { symbols: Box::new([Symbol::BROKEN; MOST_SYMBOLS]), distances: Box::new([Distance::BROKEN; MOST_DISTANCES]), symbol_bits: 0, distance_bits: 0 }
    }
}

/// How long the codes of a block are, 0 for those that it doesn't have. First come those for literals and lengths, and then those for distances.
pub struct Lengths {
    /// One can go on after the last code, by up to 138.
    all: [u8; 288 + 32 + 138],
    symbols: usize,
    distances: usize,
}

/// The next bits of the input, which starts at the given bit.
#[derive(Clone, Copy)]
pub struct Bits<'a> {
    pub input: &'a [u8],
    pub at: u64,
}

impl Bits<'_> {
    /// At least 57 of them. The input has at least 8 more bytes, whatever `at` is after reading what's there.
    #[inline(always)]
    pub fn peek(self) -> u64 {
        let at = (self.at / 8) as usize;
        let bytes = self.input.get(at..at + 8).map_or([0; 8], |bytes| bytes.try_into().expect("these are 8 bytes"));
        u64::from_le_bytes(bytes) >> (self.at % 8)
    }

    #[inline(always)]
    pub fn take(&mut self, count: u32) -> usize {
        let taken = self.peek() & ((1 << count) - 1);
        self.at += count as u64;
        taken as usize
    }
}

/// The order in which the lengths of codes for lengths are stored.
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
const LENGTH_BITS: u32 = 7;

impl Lengths {
    /// Those of a block with codes of its own, whose description starts here.
    pub fn read(bits: &mut Bits) -> Result<Lengths> {
        let [symbols, distances, codes] = [(5, 257), (5, 1), (4, 4)].map(|(count, more)| bits.take(count) + more);
        // The others don't stand for anything.
        require(symbols <= 286 && distances <= 30)?;
        let mut of_lengths = [0u8; 19];
        let mut next = bits.peek();
        for symbol in &ORDER[..codes] {
            of_lengths[*symbol] = (next & 7) as u8;
            next >>= 3;
        }
        bits.at += 3 * codes as u64;
        // Each number with its code, and then how many bits that has.
        let mut table = [0u8; 1 << LENGTH_BITS];
        let mut code = 0;
        for length in 1..=LENGTH_BITS {
            for symbol in (0..19).filter(|symbol| of_lengths[*symbol] as u32 == length) {
                require(code < 1 << length)?;
                let first = (code as u32).reverse_bits() >> (32 - length);
                table[first as usize..].iter_mut().step_by(1 << length).for_each(|to| *to = (symbol as u8) << 3 | length as u8);
                code += 1;
            }
            code <<= 1;
        }
        require(code == 2 << LENGTH_BITS)?;
        let mut lengths = Lengths { all: [0; 288 + 32 + 138], symbols, distances };
        let (mut count, all) = (0, symbols + distances);
        // How much of all codes is used so far, in parts of the longest one. For something that only looks like a block, that's soon too much.
        let mut used = 0u32;
        while count < all {
            let next = bits.peek();
            let entry = table[(next & ((1 << LENGTH_BITS) - 1)) as usize];
            let (length, more) = ((entry & 7) as u32, (next >> (entry & 7)) as usize);
            let (value, times, additional) = match entry >> 3 {
                16 => (if count > 0 { lengths.all[count - 1] } else { return Err(Broken::Data) }, 3 + (more & 3), 2),
                17 => (0, 3 + (more & 7), 3),
                18 => (0, 11 + (more & 127), 7),
                length => (length, 1, 0),
            };
            bits.at += (length + additional) as u64;
            lengths.all[count..count + times].fill(value);
            if value > 0 && count < symbols {
                used += (times as u32) << (MOST_BITS - value as usize);
                // Some of them can be for distances.
                require(used <= (1 << MOST_BITS) + (6 << (MOST_BITS - 1)))?;
            }
            count += times;
        }
        require(count == all && lengths.all[256] > 0)?;
        Ok(lengths)
    }

    fn of_fixed() -> Lengths {
        let mut all = [0; 288 + 32 + 138];
        all[..144].fill(8);
        all[144..256].fill(9);
        all[256..280].fill(7);
        all[280..288].fill(8);
        all[288..320].fill(5);
        Lengths { all, symbols: 288, distances: 32 }
    }

    /// How many bits should select an entry. With more of them, more literals fit into one. That's worth it if there are many, such as in random letters.
    fn symbol_bits(&self) -> u32 {
        // How likely it is that a symbol is a literal with a code of this length.
        let mut likely = [0.0f32; MOST_BITS + 1];
        self.all[..256].iter().filter(|length| **length > 0).for_each(|length| likely[*length as usize] += 1.0 / (1 << length) as f32);
        // How often a second or third literal fits.
        let fit = |bits: usize| {
            let two = |bits: usize| (1..bits).map(|first| likely[first] * likely[1..=(bits - first).min(MOST_BITS)].iter().sum::<f32>()).sum::<f32>();
            two(bits) + (1..bits).map(|first| likely[first] * two(bits - first)).sum::<f32>()
        };
        let most = *SYMBOL_BITS.end();
        if fit(most as usize) > fit(most as usize - 1) + 0.15 { most } else { most - 1 }
    }

    /// Whether the codes are complete, so that all bits stand for something. If not, it's no block.
    pub fn are_complete(&self) -> bool {
        let used = |lengths: &[u8]| lengths.iter().filter(|length| **length > 0).map(|length| 1u32 << (MOST_BITS - *length as usize)).sum::<u32>();
        let distances = &self.all[self.symbols..][..self.distances];
        // With a single distance, one bit is enough, and half of the codes aren't used. There can also be none.
        let is_single = || distances.iter().filter(|length| **length > 0).count() == 1;
        used(&self.all[..self.symbols]) == 1 << MOST_BITS && match used(distances) {
            0 => true,
            all if all == 1 << MOST_BITS => true,
            all => all == 1 << (MOST_BITS - 1) && is_single(),
        }
    }
}

impl Tables {
    pub fn fill(&mut self, lengths: &Lengths, is_small: bool) -> Result<()> {
        let Lengths { all, symbols, distances } = lengths;
        (self.symbol_bits, self.distance_bits) = if is_small { (*SYMBOL_BITS.start(), *DISTANCE_BITS.start()) } else { (lengths.symbol_bits(), *DISTANCE_BITS.end()) };
        build(&all[..*symbols], &SYMBOLS, self.symbol_bits, &mut self.symbols[..])?;
        if !is_small {
            self.combine();
        }
        let of_distances = &all[*symbols..][..*distances];
        let mut there = (0..*distances).filter(|code| of_distances[*code] > 0);
        match (there.next(), there.next()) {
            // Whatever is there means the same, also what can't be there. The checksum notices that.
            (only, None) => self.distances[..1 << self.distance_bits].fill(DISTANCES[only.unwrap_or(0)].with_code(1)),
            _ => build(of_distances, &DISTANCES, self.distance_bits, &mut self.distances[..])?,
        }
        Ok(())
    }

    /// The codes that all blocks without own ones have.
    pub fn fixed() -> &'static Tables {
        static TABLES: OnceLock<Tables> = OnceLock::new();
        TABLES.get_or_init(|| {
            let mut tables = Tables::default();
            tables.fill(&Lengths::of_fixed(), false).expect("these are complete");
            tables
        })
    }

    /// Puts literals together with what comes after them.
    fn combine(&mut self) {
        let (bits, table) = (self.symbol_bits, &mut self.symbols[..1 << self.symbol_bits]);
        // What comes after a literal always has a smaller index, so it's still a single one.
        for place in (0..table.len()).rev() {
            let mut symbol = table[place];
            if !symbol.is_literal() {
                continue;
            }
            for _ in 0..2 {
                let used = symbol.code_bits();
                let next = table[place >> used];
                if next.is_missing() || used + next.code_bits() > bits {
                    break;
                }
                symbol = symbol.then(next);
                if !next.is_literal() {
                    break;
                }
            }
            table[place] = symbol;
        }
    }
}

/// An entry of a table.
trait Entry: Copy {
    const BROKEN: Self;
    fn with_code(self, bits: u32) -> Self;
    fn second(start: usize, bits: u32) -> Self;
}

impl Entry for Symbol {
    const BROKEN: Symbol = Symbol::BROKEN;
    fn with_code(self, bits: u32) -> Symbol {
        self.with_code(bits)
    }
    fn second(start: usize, bits: u32) -> Symbol {
        Symbol::second(start, bits)
    }
}

impl Entry for Distance {
    const BROKEN: Distance = Distance::BROKEN;
    fn with_code(self, bits: u32) -> Distance {
        self.with_code(bits)
    }
    fn second(start: usize, bits: u32) -> Distance {
        Distance::second(start, bits)
    }
}

/// Fills the tables for codes with these lengths. `entries` has what they stand for. The codes have to be complete.
fn build<E: Entry>(lengths: &[u8], entries: &[E], first_bits: u32, table: &mut [E]) -> Result<()> {
    let mut counts = [0u32; MOST_BITS + 1];
    lengths.iter().for_each(|length| counts[*length as usize] += 1);
    counts[0] = 0;
    require((1..=MOST_BITS).map(|length| counts[length] << (MOST_BITS - length)).sum::<u32>() == 1 << MOST_BITS)?;
    // The symbols in the order of their codes.
    let mut starts = [0; MOST_BITS + 2];
    (1..=MOST_BITS).for_each(|length| starts[length + 1] = starts[length] + counts[length] as usize);
    // Those without a code come after that, which is faster than leaving them out.
    let mut in_order = [0u16; 2 * 288];
    let mut next = starts;
    next[0] = 288;
    for (symbol, length) in lengths.iter().enumerate() {
        in_order[next[*length as usize]] = symbol as u16;
        next[*length as usize] += 1;
    }
    // The first bit of a code is the lowest one of the input.
    let place = |code: u32, length: u32| (code.reverse_bits() >> (32 - length)) as usize;
    let mut code = 0;
    for length in 1..=first_bits {
        for symbol in &in_order[starts[length as usize]..starts[length as usize + 1]] {
            table[place(code, length)] = entries[*symbol as usize].with_code(length);
            code += 1;
        }
        // One more bit doesn't change what's there.
        if length < first_bits {
            table.copy_within(..1 << length, 1 << length);
        }
        code <<= 1;
    }
    let (mut free, mut last) = (1 << first_bits, (usize::MAX, 0, 0));
    for length in first_bits + 1..=MOST_BITS as u32 {
        for number in starts[length as usize]..starts[length as usize + 1] {
            let all = place(code, length);
            let (prefix, rest) = (all & ((1 << first_bits) - 1), all >> first_bits);
            if last.0 != prefix {
                // As large as needed for all codes with the same start. They come right after this one, and fill it.
                let (mut bits, mut room) = (length - first_bits, 1i64 << (length - first_bits));
                let mut others = number;
                loop {
                    room -= starts[(first_bits + bits) as usize + 1].saturating_sub(others) as i64;
                    if room <= 0 || first_bits + bits == MOST_BITS as u32 {
                        break;
                    }
                    others = others.max(starts[(first_bits + bits) as usize + 1]);
                    bits += 1;
                    room <<= 1;
                }
                require(free + (1 << bits) <= table.len())?;
                table[prefix] = E::second(free, bits);
                table[free..free + (1 << bits)].fill(E::BROKEN);
                last = (prefix, bits, free);
                free += 1 << bits;
            }
            let entry = entries[in_order[number] as usize].with_code(length);
            table[last.2 + rest..last.2 + (1 << last.1)].iter_mut().step_by(1 << (length - first_bits)).for_each(|to| *to = entry);
            code += 1;
        }
        code <<= 1;
    }
    Ok(())
}
