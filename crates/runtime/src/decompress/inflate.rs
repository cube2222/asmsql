//! Decompresses deflate, as [RFC 1951](https://www.rfc-editor.org/rfc/rfc1951) describes it.
//!
//! Each code is looked up with the next bits of the input. A table has an entry for every way in which these can go on, so a code that's shorter than its index has many of them. The few
//! codes that are longer have a second table:
//!
//! ```text
//! next bits    ...0110 1 011        codes a = 011, b = 1
//! entry        a, 3 bits            look up again with what comes after these
//! ```
//!
//! Everything in an entry is made so that few instructions are left for each code. That's from [libdeflate](https://github.com/ebiggers/libdeflate/blob/master/lib/deflate_decompress.c).

use super::{Input, Output, TOO_SHORT};
use crate::broken::{broken, require};

/// How far back copies can be, and how long.
pub const WINDOW: usize = 32 << 10;
pub const LONGEST: usize = 258;

const BROKEN: &str = "the data in gzip is broken";

/// How many bits select an entry of the first tables.
const SYMBOL_BITS: u32 = 11;
const DISTANCE_BITS: u32 = 8;
const LENGTH_BITS: u32 = 7;

/// The longest code.
const MOST_BITS: usize = 15;

/// What's in an entry, starting with the lowest bits:
///
/// - 8 bits: how many bits it takes, together with the additional ones of a length or a distance.
/// - 6 bits: how many of these are its code. For a second table, that's how many bits select one of its entries.
/// - 16 bits, from the 16th on: the literal, the smallest length or distance, or where the second table starts.
#[derive(Clone, Copy, Default, Debug)]
struct Entry(u32);

impl Entry {
    const LITERAL: u32 = 1 << 31;
    /// Either a second table, or the end of a block.
    const OTHER: u32 = 1 << 15;
    const END: u32 = 1 << 14;

    /// Takes the bits of its code into account.
    fn with_code(self, bits: u32) -> Entry {
        Entry(self.0 + bits + (bits << 8))
    }

    fn table(first: usize, bits: u32) -> Entry {
        Entry((first as u32) << 16 | Self::OTHER | bits << 8)
    }

    #[inline(always)]
    fn is(self, flag: u32) -> bool {
        self.0 & flag != 0
    }

    #[inline(always)]
    fn bits(self) -> u32 {
        self.0 & 0xff
    }

    #[inline(always)]
    fn code_bits(self) -> u32 {
        self.0 >> 8 & 0x3f
    }

    #[inline(always)]
    fn value(self) -> usize {
        (self.0 >> 16 & 0x7fff) as usize
    }

    /// The length or the distance, given the bits from its code on.
    #[inline(always)]
    fn with_more(self, bits: u64) -> usize {
        self.value() + ((bits & ((1 << self.bits()) - 1)) >> self.code_bits()) as usize
    }
}

/// The entry of each symbol without its code.
const SYMBOLS: [Entry; 288] = {
    let mut entries = [Entry(0); 288];
    let mut symbol = 0;
    while symbol < 256 {
        entries[symbol] = Entry(Entry::LITERAL | (symbol as u32) << 16);
        symbol += 1;
    }
    entries[256] = Entry(Entry::OTHER | Entry::END);
    let mut base = 3;
    while symbol < 284 {
        let code = symbol as u32 - 256;
        let more = if code < 8 { 0 } else { code / 4 - 1 };
        entries[symbol + 1] = Entry(base << 16 | more);
        base += 1 << more;
        symbol += 1;
    }
    entries[285] = Entry(258 << 16);
    entries
};

const DISTANCES: [Entry; 32] = {
    let mut entries = [Entry(0); 32];
    let (mut code, mut base) = (0, 1);
    while code < 30 {
        let more = if code < 4 { 0 } else { code as u32 / 2 - 1 };
        entries[code] = Entry(base << 16 | more);
        base += 1 << more;
        code += 1;
    }
    entries
};

/// The order in which the lengths of codes for lengths are stored.
const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// The most entries that all codes can need, with the second tables. See `enough.c` in zlib.
const MOST_SYMBOLS: usize = 2342;
const MOST_DISTANCES: usize = 402;

pub struct Inflate {
    place: Place,
    is_last_block: bool,
    /// How many bits of the next byte were used already.
    used_bits: u32,
    symbols: Vec<Entry>,
    distances: Vec<Entry>,
}

#[derive(Clone, Copy, PartialEq)]
enum Place {
    BeforeBlock,
    InBlock,
    /// This many bytes are left, which weren't compressed.
    Stored(usize),
    Done,
}

impl Default for Inflate {
    fn default() -> Self {
        Inflate { place: Place::BeforeBlock, is_last_block: false, used_bits: 0, symbols: vec![Entry(0); MOST_SYMBOLS], distances: vec![Entry(0); MOST_DISTANCES] }
    }
}

/// The next bits of the input. The lowest ones come first.
struct Bits {
    bits: u64,
    count: u32,
    /// The next byte that isn't in there.
    at: *const u8,
}

impl Bits {
    /// Makes sure that there are at least 56 of them. Reads 8 bytes.
    #[inline(always)]
    unsafe fn fill(&mut self) {
        unsafe {
            self.bits |= self.at.cast::<u64>().read_unaligned() << self.count;
            self.at = self.at.add(((63 - self.count) >> 3) as usize);
        }
        self.count |= 56;
    }

    #[inline(always)]
    fn skip(&mut self, count: u32) {
        self.bits >>= count;
        self.count -= count;
    }

    #[inline(always)]
    fn take(&mut self, count: u32) -> usize {
        let taken = self.bits & ((1 << count) - 1);
        self.skip(count);
        taken as usize
    }
}

impl Inflate {
    /// Bytes after the output that are written to as well.
    pub const SLACK: usize = 64;

    /// A description of codes never takes more bytes than that: 14 bits, 19 lengths with 3 bits, and up to 318 lengths with 7 bits, and 7 more.
    const LONGEST_CODES: usize = 600;

    /// While there are this many bytes left, no code goes on after the end of the input. It's also what's read at once.
    const NEAR_END: usize = 32;

    /// The next bytes are from the start of a stream.
    pub fn start(&mut self) {
        (self.place, self.is_last_block, self.used_bits) = (Place::BeforeBlock, false, 0);
    }

    fn bits(&self, input: &Input) -> Bits {
        let mut bits = Bits { bits: 0, count: 0, at: input.bytes[input.at..].as_ptr() };
        // There's always enough after the end.
        unsafe { bits.fill() };
        bits.skip(self.used_bits);
        bits
    }

    /// Goes on from here the next time.
    fn stop(&mut self, bits: &Bits, input: &mut Input) {
        let at = 8 * (bits.at.addr() - input.bytes.as_ptr().addr()) - bits.count as usize;
        require(at <= 8 * input.end, TOO_SHORT);
        (input.at, self.used_bits) = (at / 8, (at % 8) as u32);
    }

    /// Adds output up to about `end`. Returns whether the stream is over, and otherwise, it needs more input or more room. `before` is how much output the stream had.
    pub fn run(&mut self, input: &mut Input, output: &mut Output, end: usize, before: u64) -> bool {
        let start = output.at;
        // Copies can't refer to another stream.
        let first = start - before.min(WINDOW as u64).min(start as u64) as usize;
        while output.at < end {
            let len = input.end - input.at;
            match self.place {
                Place::BeforeBlock if len < Self::LONGEST_CODES && !input.is_last => return false,
                Place::BeforeBlock => self.start_block(input),
                Place::InBlock => {
                    if len < Self::NEAR_END && !input.is_last {
                        return false;
                    }
                    unsafe { self.block(input, output, first, end) };
                }
                Place::Stored(left) => {
                    let count = left.min(input.end - input.at).min(end - output.at);
                    output.bytes[output.at..output.at + count].copy_from_slice(&input.bytes[input.at..input.at + count]);
                    input.at += count;
                    output.at += count;
                    self.place = if count < left { Place::Stored(left - count) } else { self.after_block() };
                    if count < left && input.at == input.end {
                        require(!input.is_last, TOO_SHORT);
                        return false;
                    }
                }
                Place::Done => {
                    // What comes after it starts with a whole byte.
                    input.at += (self.used_bits > 0) as usize;
                    self.used_bits = 0;
                    return true;
                }
            }
        }
        false
    }

    fn after_block(&self) -> Place {
        if self.is_last_block { Place::Done } else { Place::BeforeBlock }
    }

    fn start_block(&mut self, input: &mut Input) {
        let mut bits = self.bits(input);
        self.is_last_block = bits.take(1) == 1;
        match bits.take(2) {
            0 => {
                let more = bits.count % 8;
                bits.skip(more);
                let [len, other] = [(); 2].map(|()| bits.take(16));
                require(len == !other & 0xffff, BROKEN);
                self.place = Place::Stored(len);
                self.stop(&bits, input);
                if len == 0 {
                    self.place = self.after_block();
                }
                return;
            }
            1 => {
                let mut lengths = [8; 288];
                lengths[144..256].fill(9);
                lengths[256..280].fill(7);
                build(&lengths, &SYMBOLS, SYMBOL_BITS, &mut self.symbols);
                build(&[5; 32], &DISTANCES, DISTANCE_BITS, &mut self.distances);
            }
            2 => self.read_codes(&mut bits, input),
            _ => broken(BROKEN),
        }
        self.place = Place::InBlock;
        self.stop(&bits, input);
    }

    fn read_codes(&mut self, bits: &mut Bits, input: &Input) {
        // Broken data can go on after its end, but never by more than there is to read.
        let last = input.bytes.as_ptr_range().end.wrapping_sub(8);
        let fill = |bits: &mut Bits| {
            require(bits.at <= last, TOO_SHORT);
            unsafe { bits.fill() };
        };
        let [symbols, distances, codes] = [(5, 257), (5, 1), (4, 4)].map(|(count, more)| bits.take(count) + more);
        let mut of_lengths = [0; 19];
        for symbol in &ORDER[..codes] {
            fill(bits);
            of_lengths[*symbol] = bits.take(3) as u8;
        }
        let entries: [Entry; 19] = std::array::from_fn(|symbol| Entry((symbol as u32) << 16));
        let mut table = [Entry(0); 1 << LENGTH_BITS];
        build(&of_lengths, &entries, LENGTH_BITS, &mut table);
        let mut lengths = [0u8; 288 + 32 + 138];
        let mut count = 0;
        while count < symbols + distances {
            fill(bits);
            let entry = table[(bits.bits & ((1 << LENGTH_BITS) - 1)) as usize];
            require(entry.bits() > 0, BROKEN);
            bits.skip(entry.bits());
            let (length, times) = match entry.value() {
                16 => (*lengths[..count].last().unwrap_or_else(|| broken(BROKEN)), 3 + bits.take(2)),
                17 => (0, 3 + bits.take(3)),
                18 => (0, 11 + bits.take(7)),
                length => (length as u8, 1),
            };
            lengths[count..count + times].fill(length);
            count += times;
        }
        require(count == symbols + distances && lengths[256] > 0, BROKEN);
        build(&lengths[..symbols.min(288)], &SYMBOLS, SYMBOL_BITS, &mut self.symbols);
        build(&lengths[symbols..count.min(symbols + 32)], &DISTANCES, DISTANCE_BITS, &mut self.distances);
    }

    /// Goes on with the codes of a block, until it's over, or the input or the room are nearly used up.
    ///
    /// # Safety
    /// There has to be room for [`LONGEST`] and [`Self::SLACK`] more bytes after `end`. Everything from `first` on is output that copies can refer to.
    unsafe fn block(&mut self, input: &mut Input, output: &mut Output, first: usize, end: usize) {
        let mut bits = self.bits(input);
        let (symbols, distances) = (self.symbols.as_ptr(), self.distances.as_ptr());
        let of_symbol = |bits: &Bits| unsafe { *symbols.add((bits.bits & ((1 << SYMBOL_BITS) - 1)) as usize) };
        let all = output.bytes.as_mut_ptr();
        let (mut out, first, end) = unsafe { (all.add(output.at), all.add(first), all.add(end)) };
        // With the zeros after it, the last codes can be read like all others. If they go on into these, that's noticed after them.
        let near_end = if input.is_last { input.end + super::PADDING - 16 } else { input.end - 16 };
        let near_end = input.bytes[near_end..].as_ptr();
        while bits.at <= near_end && out < end {
            unsafe {
                bits.fill();
                let mut entry = of_symbol(&bits);
                // Three literals take at most 33 bits.
                if entry.is(Entry::LITERAL) {
                    bits.skip(entry.bits());
                    out.write(entry.value() as u8);
                    out = out.add(1);
                    entry = of_symbol(&bits);
                    if entry.is(Entry::LITERAL) {
                        bits.skip(entry.bits());
                        out.write(entry.value() as u8);
                        out = out.add(1);
                        entry = of_symbol(&bits);
                        if entry.is(Entry::LITERAL) {
                            bits.skip(entry.bits());
                            out.write(entry.value() as u8);
                            out = out.add(1);
                            continue;
                        }
                    }
                }
                if entry.is(Entry::OTHER) {
                    if !entry.is(Entry::END) {
                        bits.skip(SYMBOL_BITS);
                        entry = *symbols.add(entry.value() + (bits.bits & ((1 << entry.code_bits()) - 1)) as usize);
                        if entry.is(Entry::LITERAL) {
                            bits.skip(entry.bits());
                            out.write(entry.value() as u8);
                            out = out.add(1);
                            continue;
                        }
                    }
                    if entry.is(Entry::END) {
                        bits.skip(entry.bits());
                        self.place = self.after_block();
                        break;
                    }
                }
                let len = entry.with_more(bits.bits);
                // Nothing has this code, or it's one that doesn't stand for anything.
                require(len > 0, BROKEN);
                bits.skip(entry.bits());
                bits.fill();
                let mut entry = *distances.add((bits.bits & ((1 << DISTANCE_BITS) - 1)) as usize);
                if entry.is(Entry::OTHER) {
                    bits.skip(DISTANCE_BITS);
                    entry = *distances.add(entry.value() + (bits.bits & ((1 << entry.code_bits()) - 1)) as usize);
                }
                let distance = entry.with_more(bits.bits);
                bits.skip(entry.bits());
                require(distance > 0 && distance <= out.offset_from_unsigned(first), BROKEN);
                copy(out, distance, len);
                out = out.add(len);
            }
        }
        output.at = out.addr() - all.addr();
        self.stop(&bits, input);
    }
}

/// Copies what's this far before the output, which may be a part of the copy itself. Writes some bytes more.
#[inline(always)]
unsafe fn copy(out: *mut u8, distance: usize, len: usize) {
    unsafe {
        let end = out.add(len);
        let (mut from, mut to) = (out.sub(distance), out);
        if distance >= 16 {
            loop {
                to.cast::<u128>().write_unaligned(from.cast::<u128>().read_unaligned());
                (from, to) = (from.add(16), to.add(16));
                if to >= end {
                    return;
                }
            }
        }
        if distance == 1 {
            out.write_bytes(*from, len);
            return;
        }
        // Twice as much is the same again, until it's far enough for 8 bytes at once.
        let mut distance = distance;
        while distance < 8 {
            to.cast::<u64>().write_unaligned(from.cast::<u64>().read_unaligned());
            to = to.add(distance);
            distance *= 2;
        }
        while to < end {
            to.cast::<u64>().write_unaligned(from.cast::<u64>().read_unaligned());
            (from, to) = (from.add(8), to.add(8));
        }
    }
}

/// Makes the tables for some codes, given how long each of them is, or 0 if it isn't used. `entries` has what they stand for.
fn build(lengths: &[u8], entries: &[Entry], table_bits: u32, table: &mut [Entry]) {
    let mut counts = [0usize; MOST_BITS + 1];
    lengths.iter().for_each(|length| counts[*length as usize] += 1);
    counts[0] = 0;
    // The first code of each length, with its first bit as the highest one.
    let mut next = [0usize; MOST_BITS + 2];
    let mut used = 0;
    for length in 1..=MOST_BITS {
        next[length] = used >> (MOST_BITS - length);
        used += counts[length] << (MOST_BITS - length);
    }
    require(used <= 1 << MOST_BITS, BROKEN);
    let size = 1 << table_bits;
    // Bits that no code starts with. Usually, there are none, apart from a single code for distances.
    if used < 1 << MOST_BITS {
        table[..size].fill(Entry(0));
    }
    // Second tables come after the first one. The bits that lead to the last one, how many select an entry in there, and where it starts.
    let (mut free, mut last) = (size, (usize::MAX, 0, 0));
    let mut in_order: [(u8, u16); 320] = [(0, 0); 320];
    let mut starts = [0; MOST_BITS + 2];
    (1..=MOST_BITS).for_each(|length| starts[length + 1] = starts[length] + counts[length]);
    let total = starts[MOST_BITS + 1];
    for (symbol, length) in lengths.iter().enumerate().filter(|(_, length)| **length > 0) {
        in_order[starts[*length as usize]] = (*length, symbol as u16);
        starts[*length as usize] += 1;
    }
    for (place, (length, symbol)) in in_order[..total].iter().enumerate() {
        let (length, entry) = (*length as u32, entries.get(*symbol as usize).copied().unwrap_or_default());
        let code = next[length as usize];
        next[length as usize] += 1;
        // The first bit of a code is the lowest one of the input.
        let code = (code as u32).reverse_bits() as usize >> (32 - length);
        if length <= table_bits {
            let entry = entry.with_code(length);
            table[code..size].iter_mut().step_by(1 << length).for_each(|to| *to = entry);
            continue;
        }
        let (prefix, rest) = (code & (size - 1), code >> table_bits);
        if last.0 != prefix {
            // It's as large as needed for all codes with the same start, which come right after this one.
            let mut bits = length - table_bits;
            let mut room = 1usize << bits;
            for (length, _) in &in_order[place..total] {
                let more = *length as u32 - table_bits;
                if more > bits {
                    room <<= more - bits;
                    bits = more;
                }
                match room.checked_sub(1) {
                    Some(left) if left > 0 => room = left,
                    _ => break,
                }
            }
            require(free + (1 << bits) <= table.len(), BROKEN);
            table[prefix] = Entry::table(free, bits);
            table[free..free + (1 << bits)].fill(Entry(0));
            last = (prefix, bits, free);
            free += 1 << bits;
        }
        let entry = entry.with_code(length - table_bits);
        table[last.2 + rest..last.2 + (1 << last.1)].iter_mut().step_by(1 << (length - table_bits)).for_each(|to| *to = entry);
    }
}
