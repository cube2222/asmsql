//! Compresses with zstd.
//!
//! First, it looks for bytes that were there before. What's left are literals, and sequences: how many literals come next, how long the copy after them is, and how far back
//! it is from. Both are then written with as few bits as possible.
//!
//! See the [format](https://www.rfc-editor.org/rfc/rfc8878). How it looks for copies is like zstd's own level 3. A single table would be hardly faster.

use super::{bits::BitWriter, fse::{Distribution, Encoder}, literals};

const MAGIC: u32 = 0xfd2f_b528;

/// The largest block.
const BLOCK: usize = 128 << 10;

/// How far back copies can be.
const WINDOW_BITS: u32 = 21;

/// Some literals and a copy after them.
#[derive(Clone, Copy, Debug)]
struct Sequence {
    literals: u32,
    len: u32,
    /// 1 to 3 for one of the last three offsets, and otherwise the offset plus 3.
    offset: u32,
}

/// Adds a frame with the compressed bytes to `out`.
pub fn compress(input: &[u8], out: &mut Vec<u8>) {
    out.extend_from_slice(&MAGIC.to_le_bytes());
    // Whoever reads it needs all of it in memory at the same time, or only the window.
    let is_single = input.len() <= 1 << WINDOW_BITS;
    let size: &[u8] = match input.len() {
        ..256 if is_single => &[1 << 5, input.len() as u8],
        256..65792 => &[&[1 << 6 | (is_single as u8) << 5][..], if is_single { &[] } else { &[((WINDOW_BITS - 10) << 3) as u8] }, &(input.len() as u16).wrapping_sub(256).to_le_bytes()].concat(),
        _ => &[&[3 << 6 | (is_single as u8) << 5][..], if is_single { &[] } else { &[((WINDOW_BITS - 10) << 3) as u8] }, &(input.len() as u64).to_le_bytes()].concat(),
    };
    out.extend_from_slice(size);
    let mut finder = Finder::new(input);
    let mut start = 0;
    loop {
        let end = (start + BLOCK).min(input.len());
        let is_last = end == input.len();
        let header = |kind: usize, size: usize| (is_last as usize | kind << 1 | size << 3).to_le_bytes();
        let place = out.len();
        out.extend([0; 3]);
        let before = finder.recent;
        let is_smaller = end - start > 16 && {
            let (all, sequences) = finder.block(start, end);
            literals::write(&all, out);
            write_sequences(&sequences, out);
            out.len() - place - 3 < end - start
        };
        if is_smaller {
            let size = out.len() - place - 3;
            out[place..place + 3].copy_from_slice(&header(2, size)[..3]);
        } else {
            // Copies in it don't count for the next one, because nobody reads them.
            finder.recent = before;
            out.truncate(place);
            out.extend_from_slice(&header(0, end - start)[..3]);
            out.extend_from_slice(&input[start..end]);
        }
        start = end;
        if is_last {
            return;
        }
    }
}

// ---- Finding copies ----

/// Where the same bytes were last, by their hashes.
struct Finder<'a> {
    input: &'a [u8],
    /// By 5 bytes, and by 8.
    short: Vec<u32>,
    long: Vec<u32>,
    bits: u32,
    /// The last three offsets.
    recent: [u32; 3],
}

impl<'a> Finder<'a> {
    fn new(input: &'a [u8]) -> Self {
        // Clearing large tables takes longer than compressing a few bytes.
        let bits = (usize::BITS - input.len().leading_zeros()).clamp(8, 16);
        Finder { input, short: vec![0; 1 << bits], long: vec![0; 1 << bits], bits, recent: [1, 4, 8] }
    }

    #[inline(always)]
    fn word(&self, at: usize) -> u64 {
        unsafe { self.input.as_ptr().add(at).cast::<u64>().read_unaligned() }
    }

    #[inline(always)]
    fn half(&self, at: usize) -> u32 {
        unsafe { self.input.as_ptr().add(at).cast::<u32>().read_unaligned() }
    }

    #[inline(always)]
    fn short_slot(&self, word: u64) -> usize {
        ((word << 24).wrapping_mul(0x9fb2_1c65_1e98_df25) >> (64 - self.bits)) as usize
    }

    #[inline(always)]
    fn long_slot(&self, word: u64) -> usize {
        (word.wrapping_mul(0xcf1b_bcdc_b7a5_6463) >> (64 - self.bits)) as usize
    }

    /// How many bytes are the same from two places on, up to `end`.
    #[inline(always)]
    fn same(&self, mut from: usize, mut at: usize, end: usize) -> usize {
        let start = at;
        while at + 8 <= end {
            let different = self.word(at) ^ self.word(from);
            if different != 0 {
                return at - start + different.trailing_zeros() as usize / 8;
            }
            (from, at) = (from + 8, at + 8);
        }
        while at < end && self.input[at] == self.input[from] {
            (from, at) = (from + 1, at + 1);
        }
        at - start
    }

    /// The literals of a block and its sequences.
    fn block(&mut self, start: usize, end: usize) -> (Vec<u8>, Vec<Sequence>) {
        let (mut literals, mut sequences) = (Vec::with_capacity(end - start), vec![]);
        // Everything before `done` belongs to a sequence.
        let (mut done, mut at) = (start, start.max(1));
        let last = end.saturating_sub(12);
        while at < last {
            let word = self.word(at);
            let slot = self.short_slot(word);
            let short = std::mem::replace(&mut self.short[slot], at as u32) as usize;
            let slot = self.long_slot(word);
            let long = std::mem::replace(&mut self.long[slot], at as u32) as usize;
            let is_near = |from: usize| at - from <= 1 << WINDOW_BITS;
            // The last offset costs the least, so it's tried first, one byte later.
            let recent = self.recent[0] as usize;
            let (mut from, mut len);
            if at + 1 >= recent && self.half(at + 1) == self.half(at + 1 - recent) {
                at += 1;
                from = at - recent;
                len = 4 + self.same(from + 4, at + 4, end);
            } else {
                if is_near(long) && self.word(long) == word {
                    (from, len) = (long, 8 + self.same(long + 8, at + 8, end));
                } else if is_near(short) && self.half(short) == word as u32 {
                    // There may be a longer one from the next byte on.
                    let next = self.word(at + 1);
                    let slot = self.long_slot(next);
                    let longer = self.long[slot] as usize;
                    if at + 1 - longer <= 1 << WINDOW_BITS && self.word(longer) == next {
                        self.long[slot] = at as u32 + 1;
                        at += 1;
                        (from, len) = (longer, 8 + self.same(longer + 8, at + 8, end));
                    } else {
                        (from, len) = (short, 4 + self.same(short + 4, at + 4, end));
                    }
                } else {
                    at += 1 + ((at - done) >> 7);
                    continue;
                }
                while at > done && from > 0 && self.input[at - 1] == self.input[from - 1] {
                    (at, from, len) = (at - 1, from - 1, len + 1);
                }
            }
            loop {
                literals.extend_from_slice(&self.input[done..at]);
                let offset = self.offset((at - from) as u32, at == done);
                sequences.push(Sequence { literals: (at - done) as u32, len: len as u32, offset });
                // Some places within the copy, so that what comes next is found again.
                if at + 2 < last {
                    self.remember(at + 2);
                }
                at += len;
                done = at;
                if at >= last {
                    break;
                }
                self.remember(at - 2);
                // Right after it, the offset before the last one often fits.
                let other = self.recent[1] as usize;
                if at < other || self.half(at) != self.half(at - other) {
                    break;
                }
                self.remember(at);
                from = at - other;
                len = 4 + self.same(from + 4, at + 4, end);
            }
        }
        literals.extend_from_slice(&self.input[done..end]);
        (literals, sequences)
    }

    #[inline(always)]
    fn remember(&mut self, at: usize) {
        let word = self.word(at);
        let slot = self.short_slot(word);
        self.short[slot] = at as u32;
        let slot = self.long_slot(word);
        self.long[slot] = at as u32;
    }

    /// How an offset is written, given the last three. Without literals before it, it can't be the last one, so they mean something else then.
    #[inline(always)]
    fn offset(&mut self, offset: u32, is_right_after: bool) -> u32 {
        let [first, second, third] = self.recent;
        let choices = if is_right_after { [second, third, first.wrapping_sub(1)] } else { [first, second, third] };
        let number = choices.iter().position(|other| *other == offset);
        self.recent = match (number, is_right_after) {
            (Some(0), false) => return 1,
            (Some(0), true) | (Some(1), false) => [offset, first, third],
            _ => [offset, first, second],
        };
        number.map_or(offset + 3, |number| number as u32 + 1)
    }
}

// ---- Sequences ----

/// For each code of a number: the smallest one, and how many more bits it has.
const LITERALS: [(u32, u32); 36] = {
    let mut codes = [(0, 0); 36];
    let bits = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    let (mut code, mut base) = (0, 0);
    while code < 36 {
        codes[code] = (base, bits[code]);
        base += 1 << bits[code];
        code += 1;
    }
    codes
};
const LENGTHS: [(u32, u32); 53] = {
    let mut codes = [(0, 0); 53];
    let (mut code, mut base) = (0, 3);
    while code < 53 {
        let bits = match code {
            ..32 => 0,
            32..36 => 1,
            36 | 37 => 2,
            38 | 39 => 3,
            40 | 41 => 4,
            42 => 5,
            _ => code as u32 - 36,
        };
        codes[code] = (base, bits);
        base += 1 << bits;
        code += 1;
    }
    codes
};

/// The codes for all small numbers.
const fn small_codes<const N: usize>(codes: &[(u32, u32)]) -> [u8; N] {
    let mut all = [0; N];
    let mut code = 0;
    let mut number = 0;
    while number < N {
        while code + 1 < codes.len() && codes[code + 1].0 as usize <= number {
            code += 1;
        }
        all[number] = code as u8;
        number += 1;
    }
    all
}
static SMALL_LITERALS: [u8; 128] = small_codes(&LITERALS);
static SMALL_LENGTHS: [u8; 131] = small_codes(&LENGTHS);

#[inline(always)]
fn code_of_literals(count: u32) -> u8 {
    SMALL_LITERALS.get(count as usize).copied().unwrap_or_else(|| (count.ilog2() + 19) as u8)
}

#[inline(always)]
fn code_of_length(len: u32) -> u8 {
    SMALL_LENGTHS.get(len as usize).copied().unwrap_or_else(|| ((len - 3).ilog2() + 36) as u8)
}

/// What decoders take if nothing else is said.
const USUAL_LITERALS: (u32, &[i16]) = (6, &[4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1, -1, -1, -1, -1]);
const USUAL_LENGTHS: (u32, &[i16]) =
    (6, &[1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1]);
const USUAL_OFFSETS: (u32, &[i16]) = (5, &[1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1]);

/// The kinds of a table.
const USUAL: u8 = 0;
const ONE: u8 = 1;
const OWN: u8 = 2;

/// The best way to write some codes: its kind, and what a decoder has to know.
fn choose(codes: impl Iterator<Item = u8>, usual: (u32, &[i16]), most: u32) -> (u8, Vec<u8>, Encoder) {
    let mut counts = [0u32; 64];
    codes.for_each(|code| counts[code as usize] += 1);
    let total: u32 = counts.iter().sum();
    let usual = Distribution { log: usual.0, states: usual.1.into() };
    if let Some(code) = counts.iter().position(|count| *count == total) && total > 2 {
        return (ONE, vec![code as u8], Encoder::of_one());
    }
    let by_usual = usual.cost(&counts);
    if counts.iter().filter(|count| **count > 0).count() > 1 {
        let own = Distribution::of(&counts, most);
        let description = own.description();
        let by_own = own.cost(&counts).expect("it's made for them") + 8.0 * description.len() as f64;
        if by_usual.is_none_or(|usual| by_own < usual) {
            return (OWN, description, Encoder::new(&own));
        }
    }
    (USUAL, vec![], Encoder::new(&usual))
}

fn write_sequences(sequences: &[Sequence], out: &mut Vec<u8>) {
    match sequences.len() {
        count @ ..128 => out.push(count as u8),
        count @ ..0x7f00 => out.extend([(count >> 8) as u8 + 128, count as u8]),
        count => out.extend([&[255][..], &((count - 0x7f00) as u16).to_le_bytes()].concat()),
    }
    let Some((last, others)) = sequences.split_last() else { return };
    let codes = |sequence: &Sequence| [code_of_literals(sequence.literals), sequence.offset.ilog2() as u8, code_of_length(sequence.len)];
    let kinds = [(USUAL_LITERALS, 9), (USUAL_OFFSETS, 8), (USUAL_LENGTHS, 9)];
    let [literals, offsets, lengths] = [0, 1, 2].map(|kind| choose(sequences.iter().map(|sequence| codes(sequence)[kind]), kinds[kind].0, kinds[kind].1));
    out.push(literals.0 << 6 | offsets.0 << 4 | lengths.0 << 2);
    [&literals, &offsets, &lengths].into_iter().for_each(|(_, description, _)| out.extend_from_slice(description));
    let [literals, offsets, lengths] = [literals.2, offsets.2, lengths.2];

    // From the last one to the first one, because decoders start at the end.
    let mut bits = BitWriter::after(std::mem::take(out));
    let rest = |sequence: &Sequence, [literals, offset, len]: [u8; 3], bits: &mut BitWriter| {
        let ((base, count), (base_of_len, count_of_len)) = (LITERALS[literals as usize], LENGTHS[len as usize]);
        bits.add((sequence.literals - base) as u64, count);
        bits.add((sequence.len - base_of_len) as u64, count_of_len);
        bits.flush();
        bits.add((sequence.offset - (1 << offset)) as u64, offset as u32);
        bits.flush();
    };
    let of_last = codes(last);
    let (mut of_literals, mut of_offsets, mut of_lengths) = (literals.start(of_last[0]), offsets.start(of_last[1]), lengths.start(of_last[2]));
    rest(last, of_last, &mut bits);
    for sequence in others.iter().rev() {
        let [literals_code, offset, len] = codes(sequence);
        offsets.add(&mut of_offsets, offset, &mut bits);
        lengths.add(&mut of_lengths, len, &mut bits);
        literals.add(&mut of_literals, literals_code, &mut bits);
        bits.flush();
        rest(sequence, [literals_code, offset, len], &mut bits);
    }
    lengths.finish(of_lengths, &mut bits);
    offsets.finish(of_offsets, &mut bits);
    literals.finish(of_literals, &mut bits);
    *out = bits.finish_backwards();
}
