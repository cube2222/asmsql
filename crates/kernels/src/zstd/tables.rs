//! Builds the tables for decoding from their descriptions, which are different in nearly every block.

use super::BROKEN;
use crate::generate::zstd::{Entry, PAIR_BITS, pair};
use extension::{broken, require};
use std::{array::from_fn, ops::Range};

/// The most bits that select an entry, for all of the codes.
pub const MOST_CODE_BITS: usize = 11;
const MOST_STATE_BITS: usize = 9;
const MOST_ENTRIES: usize = 1 << MOST_STATE_BITS;

/// The tables of a block, in the order in which they are stored. The largest ones have this many entries.
pub const KINDS: usize = 3;
pub const SIZES: [usize; KINDS] = [512, 256, 512];

/// What the numbers of a sequence start from, and how many bits are added, by their symbol.
static SYMBOLS: [&[Entry]; KINDS] = [&LITERALS, &OFFSETS, &LENGTHS];

static LITERALS: [Entry; 36] = {
    let mut symbols = [Entry(0); 36];
    let extra = [1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let (mut base, mut i) = (0, 0);
    while i < 36 {
        let bits = if i < 16 { 0 } else { extra[i - 16] };
        symbols[i] = Entry::new(base, bits);
        base += 1 << bits;
        i += 1;
    }
    symbols
};

static LENGTHS: [Entry; 53] = {
    let mut symbols = [Entry(0); 53];
    let extra = [1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let (mut base, mut i) = (3, 0);
    while i < 53 {
        let bits = if i < 32 { 0 } else { extra[i - 32] };
        symbols[i] = Entry::new(base, bits);
        base += 1 << bits;
        i += 1;
    }
    symbols
};

/// Larger distances would only fit into pages with more than 512 MB.
static OFFSETS: [Entry; 29] = {
    let mut symbols = [Entry(0); 29];
    let mut i = 0;
    while i < 29 {
        symbols[i] = Entry::new(1 << i, i as u32);
        i += 1;
    }
    symbols
};

/// How often each symbol occurs, of `1 << bits`. -1 is for less than once.
pub struct Counts {
    counts: [i16; 256],
    symbols: usize,
    bits: usize,
}

/// How many bits select an entry in the tables that blocks can use without describing them.
pub const USUAL_BITS: [usize; KINDS] = [6, 5, 6];

/// How often each symbol occurs in them.
pub fn usual_counts(kind: usize) -> Counts {
    let counts: &[i16] = match kind {
        0 => &[4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1, -1, -1, -1, -1],
        1 => &[1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1],
        _ => &[
            1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1,
            -1, -1, -1, -1, -1,
        ],
    };
    let mut all = Counts { counts: [0; 256], symbols: counts.len(), bits: USUAL_BITS[kind] };
    all.counts[..counts.len()].copy_from_slice(counts);
    all
}

/// Reads bits, from the lowest one of the first byte. There are 8 readable bytes after the data.
struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    /// At least the next 57 bits.
    fn peek(&self) -> usize {
        require(self.at < self.data.len() * 8 + 8, BROKEN);
        unsafe { (self.data.as_ptr().add(self.at / 8).cast::<u64>().read_unaligned() >> (self.at % 8)) as usize }
    }
}

/// Reads a description. Also returns how many bytes it has.
///
/// # Safety
/// 9 bytes after the data must be readable.
pub unsafe fn read_counts(data: &[u8]) -> (Counts, usize) {
    let mut bits = Bits { data, at: 4 };
    let mut all = Counts { counts: [0; 256], symbols: 0, bits: (data[0] & 15) as usize + 5 };
    require(all.bits <= MOST_STATE_BITS, BROKEN);
    let mut left = 1 << all.bits;
    while left > 0 {
        // A number from 0 to `left + 1`. If that isn't a power of two minus 1, the smallest numbers take one bit less.
        let width = usize::BITS as usize - (left + 1_usize).leading_zeros() as usize;
        let short = (1 << width) - 2 - left;
        let next = bits.peek();
        let low = next & ((1 << (width - 1)) - 1);
        let value = if low < short {
            bits.at += width - 1;
            low
        } else {
            bits.at += width;
            let value = next & ((1 << width) - 1);
            if value >> (width - 1) == 1 { value - short } else { value }
        };
        let count = value as i16 - 1;
        all.counts[all.symbols] = count;
        all.symbols += 1;
        left = left.checked_sub(count.unsigned_abs() as usize).unwrap_or_else(|| broken(BROKEN));
        // How many more symbols never occur, in steps of up to 3.
        while count == 0 {
            let more = bits.peek() & 3;
            bits.at += 2;
            all.symbols += more;
            if more < 3 {
                break;
            }
        }
        require(all.symbols < 256, BROKEN);
    }
    (all, bits.at.div_ceil(8))
}

impl Counts {
    /// Calls `set` with every entry of the table: its number, its symbol, how many bits follow for the next entry, and which one is the
    /// first of those.
    #[inline(always)]
    fn entries(&self, mut set: impl FnMut(usize, u8, u32, usize)) {
        let size = 1 << self.bits;
        // Symbols are spread over the table in steps of this size.
        let step = (size >> 1) + (size >> 3) + 3;
        let counts = &self.counts[..self.symbols];
        let mut symbols = [0; MOST_ENTRIES + 16];
        let mut end = size;
        for (symbol, _) in counts.iter().enumerate().filter(|(_, count)| **count < 0) {
            end -= 1;
            symbols[end] = symbol as u8;
        }
        let factor = if end == size {
            // Without rare symbols, each step has its entry. Then it's faster to go from entries to steps. Most symbols have few of them.
            let mut at = 0;
            for (symbol, count) in counts.iter().enumerate() {
                symbols[at..at + 16].fill(symbol as u8);
                if *count > 16 {
                    symbols[at + 16..at + *count as usize].fill(symbol as u8);
                }
                at += *count as usize;
            }
            // As the size is a power of two, there's a number that turns the factor `step` into 1. Each round doubles its correct bits.
            (0..3).fold(step, |inverse, _| inverse.wrapping_mul(2_usize.wrapping_sub(step.wrapping_mul(inverse))))
        } else {
            // Rare symbols are at the end, where the others have to skip them.
            let mut at = 0;
            for (symbol, count) in counts.iter().enumerate() {
                for _ in 0..*count {
                    symbols[at % size] = symbol as u8;
                    at = (at + step) % size;
                    while at >= end {
                        at = (at + step) % size;
                    }
                }
            }
            1
        };
        let mut next: [u16; 256] = self.counts.map(|count| count.unsigned_abs());
        // This runs for every entry of every table, and everything is small, so it doesn't need checks for overflow.
        let most_bits = (self.bits as u32).wrapping_sub(31);
        for entry in 0..size {
            let symbol = symbols[entry.wrapping_mul(factor) % size % MOST_ENTRIES];
            let next = &mut next[symbol as usize];
            // Those with a lower number need more bits.
            let bits = most_bits.wrapping_add((*next as u32 | 1).leading_zeros());
            set(entry, symbol, bits, (*next as usize).wrapping_shl(bits).wrapping_sub(size));
            *next = next.wrapping_add(1);
        }
    }

    /// Writes the table for one kind of number to `states[first..]`. Returns how many bits select an entry.
    pub fn build(&self, kind: usize, states: &mut [Entry], first: usize) -> usize {
        require(self.symbols <= SYMBOLS[kind].len() && 1 << self.bits <= SIZES[kind], BROKEN);
        // With this many, no symbol has to be checked.
        let mut symbols = [Entry::default(); 256];
        symbols[..SYMBOLS[kind].len()].copy_from_slice(SYMBOLS[kind]);
        let table = &mut states[first..first + (1 << self.bits)];
        self.entries(|entry, symbol, bits, next| table[entry] = symbols[symbol as usize].with_next(first.wrapping_add(next), bits));
        self.bits
    }
}

/// The entry of a table with a single symbol.
pub fn only(kind: usize, symbol: u8, first: usize) -> Entry {
    SYMBOLS[kind].get(symbol as usize).unwrap_or_else(|| broken(BROKEN)).with_next(first, 0)
}

/// Huffman codes, and tables for decoding them.
pub struct Codes {
    /// How many bits the longest code has.
    pub bits: usize,
    /// All symbols, starting with those with the longest codes, and how many there are of each length.
    symbols: [u8; 256],
    lengths: [usize; MOST_CODE_BITS + 1],
    /// For each number that the next `bits` bits can be, how many of them belong to the first code, and in the byte above that, its symbol.
    pub singles: [u16; 1 << MOST_CODE_BITS],
    /// The same for as many bits as a code can have at most, and up to two symbols. See [`pair`].
    pub pairs: [u32; 1 << PAIR_BITS],
    pub has_pairs: bool,
}

/// Calls a function with groups of a size that's known while compiling, if it's one of the common ones. That's a lot faster.
macro_rules! for_each_group {
    ($table:expr, $size:expr, $symbols:expr, |$group:ident, $symbol:ident| $run:expr) => {
        match $size {
            1 => $table.as_chunks_mut::<1>().0.iter_mut().zip($symbols).for_each(|($group, $symbol)| $run),
            2 => $table.as_chunks_mut::<2>().0.iter_mut().zip($symbols).for_each(|($group, $symbol)| $run),
            4 => $table.as_chunks_mut::<4>().0.iter_mut().zip($symbols).for_each(|($group, $symbol)| $run),
            8 => $table.as_chunks_mut::<8>().0.iter_mut().zip($symbols).for_each(|($group, $symbol)| $run),
            16 => $table.as_chunks_mut::<16>().0.iter_mut().zip($symbols).for_each(|($group, $symbol)| $run),
            32 => $table.as_chunks_mut::<32>().0.iter_mut().zip($symbols).for_each(|($group, $symbol)| $run),
            size => $table.chunks_exact_mut(size).zip($symbols).for_each(|($group, $symbol)| $run),
        }
    };
}

impl Codes {
    pub fn new() -> Self {
        Codes {
            bits: 0,
            symbols: [0; 256],
            lengths: [0; MOST_CODE_BITS + 1],
            singles: [0; 1 << MOST_CODE_BITS],
            pairs: [0; 1 << PAIR_BITS],
            has_pairs: false,
        }
    }

    /// Reads a description, and builds the table for single symbols. Returns how many bytes it has.
    ///
    /// # Safety
    /// 9 bytes after the data must be readable, and 8 before it.
    pub unsafe fn read(&mut self, data: &[u8]) -> usize {
        // Each weight stands for codes that are one bit shorter than those of the weight below. Symbols with 0 don't occur.
        let mut weights = [0_u8; 256];
        let header = data[0] as usize;
        let (mut count, size) = if header >= 128 {
            let count = header - 127;
            for (i, weight) in weights[..count].iter_mut().enumerate() {
                let both = data[1 + i / 2];
                *weight = if i % 2 == 0 { both >> 4 } else { both & 15 };
            }
            (count, 1 + count.div_ceil(2))
        } else {
            (unsafe { read_weights(&data[1..1 + header], &mut weights) }, 1 + header)
        };

        // How many entries the symbols of each weight need. The last symbol gets the rest.
        // In halves, bytes are enough for the sums, and a vector has 16 of them.
        let occurs = |weight: usize, half: &[u8; 128]| half.iter().map(|other| (*other == weight as u8) as u8).sum::<u8>() as usize;
        let mut symbols: [usize; 16] = from_fn(|weight| weights.as_chunks().0.iter().map(|half| occurs(weight, half)).sum());
        symbols[0] -= 256 - count;
        let needed = |symbols: &[usize; 16]| (1..16).map(|weight| symbols[weight] << (weight - 1)).sum::<usize>();
        let bits = needed(&symbols).ilog2() as usize + 1;
        require(bits <= MOST_CODE_BITS, BROKEN);
        let last = ((1 << bits) - needed(&symbols)).ilog2() as usize + 1;
        weights[count] = last as u8;
        symbols[last] += 1;
        count += 1;
        require(needed(&symbols) == 1 << bits, BROKEN);

        let mut ends = [0; 16];
        for weight in 1..15 {
            ends[weight + 1] = ends[weight] + symbols[weight];
        }
        // Those that don't occur go to the end, where nobody looks at them.
        ends[0] = count - symbols[0];
        for (symbol, weight) in weights[..count].iter().enumerate() {
            let end = &mut ends[*weight as usize];
            self.symbols[*end] = symbol as u8;
            *end += 1;
        }
        self.bits = bits;
        self.lengths = from_fn(|length| if (1..=bits).contains(&length) { symbols[bits + 1 - length] } else { 0 });
        self.has_pairs = false;

        let (mut table, mut symbols) = (&mut self.singles[..1 << bits], &self.symbols[..]);
        for length in (1..=bits).rev() {
            let size = 1 << (bits - length);
            let group = table.split_off_mut(..self.lengths[length] * size).expect("there are enough entries");
            let symbols = symbols.split_off(..self.lengths[length]).expect("there are enough symbols");
            for_each_group!(group, size, symbols, |entries, symbol| entries.fill((*symbol as u16) << 8 | length as u16));
        }
        size
    }

    /// Builds the table for pairs, if at least this part of the entries would have two symbols.
    pub fn add_pairs(&mut self, least: f32) {
        // What the entries of a symbol are without the symbol itself only depends on the length of its code.
        let (mut seconds, unused) = ([0_u32; 1 << PAIR_BITS], PAIR_BITS - self.bits);
        let mut count = 0;
        for length in 1..=self.bits {
            if self.lengths[length] == 0 {
                continue;
            }
            let entries = &mut seconds[Self::entries(length)];
            let mut twice = 0;
            for (i, entry) in entries.iter_mut().enumerate() {
                // The same as for `Counts::entries`.
                let second = self.singles[i.wrapping_shl(length as u32) >> unused];
                let both = (length as u32).wrapping_add((second & 0xff) as u32);
                let fits = both <= PAIR_BITS as u32;
                *entry = if fits { pair([0, (second >> 8) as u8], 2, both) } else { pair([0; 2], 1, length as u32) };
                twice = usize::wrapping_add(twice, fits as usize);
            }
            count += twice * self.lengths[length];
        }
        // All numbers are about as likely, so this is also how often there will be two.
        self.has_pairs = count as f32 >= least * self.pairs.len() as f32;
        if !self.has_pairs {
            return;
        }
        let (mut table, mut symbols) = (&mut self.pairs[..], &self.symbols[..]);
        for length in (1..=self.bits).rev() {
            let seconds = &seconds[Self::entries(length)];
            let group = table.split_off_mut(..self.lengths[length] * seconds.len()).expect("there are enough entries");
            let symbols = symbols.split_off(..self.lengths[length]).expect("there are enough symbols");
            for_each_group!(group, seconds.len(), symbols, |entries, symbol| {
                entries.iter_mut().zip(seconds).for_each(|(entry, second)| *entry = second | (*symbol as u32) << 16)
            });
        }
    }

    /// A place for as many numbers as start with the same code of this length.
    fn entries(length: usize) -> Range<usize> {
        let size = 1 << (PAIR_BITS - length);
        size..2 * size
    }
}

/// Decodes the weights of all symbols but the last one. Two states take turns. Returns how many there are.
///
/// # Safety
/// The same as for [`Codes::read`].
unsafe fn read_weights(data: &[u8], weights: &mut [u8; 256]) -> usize {
    let (counts, size) = unsafe { read_counts(data) };
    require(counts.bits <= 6, BROKEN);
    // The first of the next entries, how many bits follow to select one of them, and the weight.
    let mut table = [[0_u8; 4]; 64];
    counts.entries(|entry, weight, bits, next| table[entry] = [next as u8, bits as u8, weight, 0]);

    let stream = &data[size..];
    let last = *stream.last().unwrap_or_else(|| broken(BROKEN));
    require(last != 0, BROKEN);
    let mut left = stream.len() as isize * 8 - last.leading_zeros() as isize - 1;
    // At least the next 56 bits, starting at the second highest one. What comes after the start of the stream isn't used.
    let load = |left: isize| unsafe { stream.as_ptr().offset((left >> 3) - 7).cast::<u64>().read_unaligned() << (7 - (left & 7)) & !(1 << 63) };
    let take = |word: &mut u64, count: u32| {
        let value = *word >> (63 - count);
        *word = *word << count & !(1 << 63);
        value as usize
    };
    let mut word = load(left);
    let mut states = [take(&mut word, counts.bits as u32), take(&mut word, counts.bits as u32)];
    left -= 2 * counts.bits as isize;
    let mut count = 0;
    loop {
        // Each of them takes up to 6 bits.
        let mut word = load(left);
        for _ in 0..4 {
            for i in 0..2 {
                let [next, bits, weight, _] = table[states[i] % 64];
                weights[count] = weight;
                left -= bits as isize;
                if left < 0 {
                    // There's nothing left for this one, but the other one has a last weight.
                    weights[count + 1] = table[states[1 - i] % 64][2];
                    return count + 2;
                }
                states[i] = next as usize + take(&mut word, bits as u32);
                count += 1;
            }
        }
        require(count < 255, BROKEN);
    }
}
