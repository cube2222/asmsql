//! Decoding blocks before anybody knows the output in front of them.
//!
//! ```text
//! in any thread       literals and sequences  →  literals and small copies
//! one thread          small copies  →  output, in the order of the file
//! ```
//!
//! Copying is all that has to be in order, so it should have as little to do as possible. It can't be split further: nearly every copy needs something from before its block, most of them
//! through other copies. So everything else happens before: which distance it is, whether a copy is longer than a vector or overlaps with itself, and whether all of them stay within the output.
//!
//! What a block needs from those before it, apart from the output:
//!
//! - **Its tables** can be [earlier](Earlier) ones. Finding out which ones takes only a look at each block.
//! - **The last three distances.** Nobody knows them at first, but after three new ones, all of them are from the same blocks. Until then, sequences stay as they are.

use super::{
    BROKEN,
    decoder::{Decoder, START, choose, copy_sequences},
    format::{Block, BlockKind, Blocks, Literals, literals, sequence_count},
    tables::KINDS,
};
use crate::{
    cached,
    generate::zstd::{Copier, CopyState, LEAST_DISTANCE, MOST_IN_COPY, PARTS, Sequence, SmallCopy, SplitState},
};
use extension::{broken, require};
use std::{array::from_fn, mem::MaybeUninit, ops::Range, ptr::{null, null_mut}, sync::Arc};

/// The most output of a block.
const BLOCK: usize = 128 << 10;

/// Some blocks that follow each other, without their output. It can be used again for others.
#[derive(Default)]
pub struct Prepared {
    pub(super) literals: Vec<u8>,
    /// Those that stay as they are.
    sequences: Vec<Sequence>,
    /// There are gaps between those of different steps.
    copies: Vec<MaybeUninit<SmallCopy>>,
    steps: Vec<Step>,
    /// How much output all of them have.
    len: usize,
    /// How far small copies go back at most, from the start of the output.
    reach: usize,
    /// The last three distances so far, if they are known.
    recent: Option<[u32; 3]>,
}

enum Step {
    /// That many literals from there on.
    Literals(Range<usize>),
    Repeat(u8, usize),
    Small { literals: usize, copies: Range<usize>, output: usize },
    /// The last distances can be known.
    Sequences { literals: usize, sequences: Range<usize>, copier: Copier, recent: Option<[u32; 3]> },
}

/// Sequences of a block that follow each other.
struct Part<'a> {
    /// Those that depend on what comes before them.
    first: &'a [Sequence],
    sequences: &'a [Sequence],
    /// Where the literals of all of them start, and their output, and where that ends.
    literals: usize,
    at: usize,
    end: usize,
}

impl Prepared {
    /// For the next blocks, which can be the first ones of a frame.
    pub fn start(&mut self, is_first: bool) {
        self.sequences.clear();
        self.copies.clear();
        self.steps.clear();
        (self.len, self.reach, self.recent) = (0, 0, is_first.then_some(START));
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// How many bytes it takes.
    pub fn memory(&self) -> usize {
        self.literals.capacity() + self.sequences.capacity() * size_of::<Sequence>() + self.copies.capacity() * size_of::<SmallCopy>()
    }

    pub(super) fn repeat(&mut self, byte: u8, len: usize) {
        require(len <= BLOCK, BROKEN);
        self.steps.push(Step::Repeat(byte, len));
        self.len += len;
    }

    /// The next block. After its last sequence, 4 more bytes have to be readable.
    ///
    /// Each sequence depends on the last distances of the one before, so it's faster to go through four parts of them at once. At the start of a part, nobody knows these distances. So the first few
    /// sequences, until three new ones have come, are done once the part before is.
    pub(super) fn add(&mut self, literals: Range<usize>, sequences: &[Sequence]) {
        let size = sequences.len().div_ceil(PARTS);
        let (mut used, mut output) = (literals.start, self.len);
        let parts: [Part; PARTS] = from_fn(|i| {
            let part = &sequences[(i * size).min(sequences.len())..((i + 1) * size).min(sequences.len())];
            let (literals, at, sums) = (used, output, sums(part));
            (used, output) = (used + sums[0], output + sums[0] + sums[1]);
            Part { first: &[], sequences: part, literals, at, end: output }
        });
        // From here on, everything is known to fit.
        require(used <= literals.end && output - self.len + literals.end - used <= BLOCK, BROKEN);
        if !sequences.is_empty() {
            let copier = choose(sequences, self.recent.unwrap_or(START));
            // For sorted numbers, that's faster than small copies.
            if copier == Copier::Near { self.keep(literals.start, sequences, copier) } else { self.split(parts) }
        }
        self.len = output + literals.end - used;
        if used < literals.end {
            self.steps.push(Step::Literals(used..literals.end));
        }
    }

    /// Leaves sequences as they are.
    fn keep(&mut self, literals: usize, sequences: &[Sequence], copier: Copier) {
        let start = self.sequences.len();
        self.sequences.extend_from_slice(sequences);
        self.steps.push(Step::Sequences { literals, sequences: start..self.sequences.len(), copier, recent: self.recent });
        self.recent = last_distances(sequences);
    }

    /// Turns the sequences of a block into small copies.
    fn split(&mut self, mut parts: [Part; PARTS]) {
        let mut state = SplitState { sequences: [null(); PARTS], copies: [null_mut(); PARTS], recent: [[0; PARTS]; 3], at: [0; PARTS], reach: [self.reach as i32; PARTS], distances: [0; PARTS] };
        // Where the copies of each part start, those of its first sequences before all others.
        let (mut starts, mut room) = ([[0; 2]; PARTS], self.copies.len());
        for (i, part) in parts.iter_mut().enumerate() {
            let mut recent = self.recent;
            if i > 0 || recent.is_none() {
                (part.first, part.sequences) = part.sequences.split_at(until_known(part.sequences));
                recent = last_distances(part.first);
            }
            (0..3).for_each(|n| state.recent[n][i] = recent.map_or(0, |recent| recent[n]));
            state.sequences[i] = part.sequences.as_ptr();
            let output = sums(part.first).iter().sum::<usize>();
            state.at[i] = (part.at + output) as i32;
            starts[i] = [room, room + most_copies(part.first.len(), output)];
            room = starts[i][1] + most_copies(part.sequences.len(), part.end - part.at - output);
        }
        self.copies.reserve(room - self.copies.len());
        let copies = self.copies.as_mut_ptr().cast::<SmallCopy>();
        let at = state.at;
        // Most parts are equally long, but the last one can be shorter, and some have more that wait.
        let count = parts.iter().map(|part| part.sequences.len()).min().expect("there are some parts");
        unsafe {
            self.copies.set_len(room);
            state.copies = starts.map(|[_, start]| copies.add(start));
            if count > 0 {
                require(cached::zstd_split()(&mut state, count) == 0, BROKEN);
            }
            for (i, part) in parts.iter().enumerate() {
                let mut recent = state.recent.map(|recent| recent[i]);
                part.sequences[count..].iter().for_each(|sequence| one(*sequence, &mut recent, &mut state.at[i], &mut state.reach[i], &mut state.copies[i]));
                (0..3).for_each(|n| state.recent[n][i] = recent[n]);
            }
        }
        self.reach = state.reach.into_iter().max().expect("there are some parts") as usize;

        for (i, part) in parts.into_iter().enumerate() {
            let [literals, copied] = sums(part.first);
            if let Some(recent) = self.recent.as_mut().filter(|_| !part.first.is_empty()) {
                let (mut at, mut reach, mut next) = (part.at as i32, self.reach as i32, unsafe { copies.add(starts[i][0]) });
                part.first.iter().for_each(|sequence| unsafe { one(*sequence, recent, &mut at, &mut reach, &mut next) });
                self.reach = reach as usize;
                self.steps.push(Step::Small { literals: part.literals, copies: starts[i][0]..unsafe { next.offset_from_unsigned(copies) }, output: literals + copied });
            } else if !part.first.is_empty() {
                self.keep(part.literals, part.first, Copier::Short);
            }
            if !part.sequences.is_empty() {
                let end = unsafe { state.copies[i].offset_from_unsigned(copies) };
                self.steps.push(Step::Small { literals: part.literals + literals, copies: starts[i][1]..end, output: (state.at[i] - at[i]) as usize });
                self.recent = Some(state.recent.map(|recent| recent[i]));
            }
        }
    }

    /// Makes the output, and returns how much that is. `recent` has the last distances before and after it. `is_far` is for files where copies often need something from so far before that it
    /// isn't in the cache anymore.
    ///
    /// # Safety
    /// `output` needs room for [`len`](Self::len) and [`SLACK`](super::SLACK) more bytes. The `before` bytes in front of it are earlier output of the same frame.
    pub unsafe fn copy(&self, output: *mut u8, before: usize, recent: &mut [u32; 3], is_far: bool) -> usize {
        require(self.reach <= before, BROKEN);
        let mut state = CopyState {
            sequence: null(),
            literals: null(),
            output_start: output.wrapping_sub(before),
            output,
            output_end: output.wrapping_add(self.len),
            recent: *recent,
        };
        let literals_at = |at: usize| self.literals[at..].as_ptr();
        for step in &self.steps {
            unsafe {
                match step {
                    Step::Literals(range) => {
                        state.output.copy_from_nonoverlapping(literals_at(range.start), range.len());
                        state.output = state.output.add(range.len());
                    }
                    Step::Repeat(byte, len) => {
                        state.output.write_bytes(*byte, *len);
                        state.output = state.output.add(*len);
                    }
                    Step::Small { literals, copies, output } => {
                        let copies = &self.copies[copies.clone()];
                        cached::zstd_small_copies(is_far)(copies.as_ptr().cast(), copies.len(), literals_at(*literals), state.output);
                        state.output = state.output.add(*output);
                    }
                    Step::Sequences { literals, sequences, copier, recent } => {
                        state.literals = literals_at(*literals);
                        state.recent = recent.unwrap_or(state.recent);
                        copy_sequences(&mut state, &self.sequences[sequences.clone()], *copier);
                    }
                }
            }
        }
        *recent = self.recent.unwrap_or(state.recent);
        self.len
    }
}

/// How many literals these have, and how many bytes they copy.
fn sums(sequences: &[Sequence]) -> [usize; 2] {
    // There are far too few for a sum with 64 bits to overflow. Without a check for that, this becomes vector code.
    let add = |[literals, copied]: [u64; 2], sequence: &Sequence| [literals.wrapping_add(sequence.literals as u64), copied.wrapping_add(sequence.len as u64)];
    sequences.iter().fold([0; 2], add).map(|sum| sum as usize)
}

/// How many small copies that many sequences can become, if this is how much output they have: one for each 32 bytes of it, and for each sequence one more, another one for its literals, and
/// five if it overlaps with itself.
fn most_copies(sequences: usize, output: usize) -> usize {
    output / MOST_IN_COPY + 7 * sequences
}

/// Turns any sequence into small copies.
unsafe fn one(Sequence { mut literals, mut len, offset }: Sequence, recent: &mut [u32; 3], at: &mut i32, reach: &mut i32, next: &mut *mut SmallCopy) {
    const MOST: u32 = MOST_IN_COPY as u32;
    let [first, second, third] = *recent;
    // As in the kernels for sequences.
    let mut distance;
    (distance, *recent) = match offset.wrapping_sub((literals > 0) as u32) {
        _ if offset > 3 => (offset - 3, [offset - 3, first, second]),
        0 => (first, *recent),
        1 => (second, [second, first, third]),
        2 => (third, [third, first, second]),
        _ => (first.wrapping_sub(1), [first.wrapping_sub(1), first, second]),
    };
    // A distance of the last one minus 1 can be 0 if that's broken.
    require(distance > 0 && distance <= i32::MAX as u32, BROKEN);
    *at += literals as i32;
    *reach = (distance as i32 - *at).max(*reach);
    *at += len as i32;
    let mut add = |literals: u32, len: u32, distance: u32| unsafe {
        next.write(SmallCopy::new(literals, len, distance));
        *next = next.add(1);
    };
    while literals > MOST {
        add(MOST, 0, LEAST_DISTANCE as u32);
        literals -= MOST;
    }
    while len > 0 {
        // What's that far away is there already. After that, the same bytes are also twice as far away.
        let now = len.min(distance).min(MOST);
        add(literals, now, distance);
        (literals, len) = (0, len - now);
        if distance < MOST {
            distance *= 2;
        }
    }
}

/// How many sequences it takes until the last three distances don't depend on anything before them.
fn until_known(sequences: &[Sequence]) -> usize {
    let mut known = [false; 3];
    let end = sequences.iter().position(|sequence| {
        known = after(known, sequence, true, |first| first);
        known == [true; 3]
    });
    end.map_or(sequences.len(), |end| end + 1)
}

/// What they are after these, if that doesn't depend on anything before.
fn last_distances(sequences: &[Sequence]) -> Option<[u32; 3]> {
    // Nothing has more distances than the last few. From back to front would be faster, but this isn't called for many.
    let known = sequences.iter().fold([None; 3], |recent, sequence| after(recent, sequence, Some(sequence.offset.wrapping_sub(3)), |first| first.map(|first: u32| first.wrapping_sub(1))));
    let [Some(first), Some(second), Some(third)] = known else { return None };
    Some([first, second, third])
}

/// The last three distances after a sequence. `new` is its own one, if it has one.
fn after<T: Copy>([first, second, third]: [T; 3], sequence: &Sequence, new: T, one_less: impl Fn(T) -> T) -> [T; 3] {
    match sequence.offset.wrapping_sub((sequence.literals > 0) as u32) {
        _ if sequence.offset > 3 => [new, first, second],
        0 => [first, second, third],
        1 => [second, first, third],
        2 => [third, first, second],
        _ => [one_less(first), first, second],
    }
}

/// Zeros on both sides of a description, because reading it can also load what's next to it.
const AROUND: usize = 16;

/// The start of a block, or of its sequences, which describes tables. Nothing after that is needed.
struct Description(Box<[u8]>);

impl Description {
    fn new(data: &[u8]) -> Option<Arc<Description>> {
        // The codes of literals have at most 129 bytes, and the three tables for sequences less than 160.
        let data = &data[..data.len().min(200)];
        Some(Arc::new(Description([&[0; AROUND], data, &[0; AROUND]].concat().into())))
    }

    fn bytes(&self) -> &[u8] {
        &self.0[AROUND..self.0.len() - AROUND]
    }
}

/// The tables that the next blocks can use without describing them again.
#[derive(Clone, Default)]
pub struct Earlier {
    codes: Option<Arc<Description>>,
    numbers: [Option<Arc<Description>>; KINDS],
}

/// Which tables a block has or needs.
struct Tables<'a> {
    /// With what comes from there on, if it has some of its own, and how many literals there are.
    codes: Option<(Option<&'a [u8]>, usize)>,
    /// The start of its sequences, and for each kind whether its table is an earlier one.
    numbers: Option<(&'a [u8], [bool; KINDS])>,
}

impl<'a> Tables<'a> {
    fn of(block: &Block<'a>) -> Self {
        if block.kind != BlockKind::Compressed {
            return Tables { codes: None, numbers: None };
        }
        let (literals, rest) = literals(block.data);
        let codes = if let Literals::Coded { data, len, has_codes, .. } = literals { Some((has_codes.then_some(data), len)) } else { None };
        let (count, rest) = sequence_count(rest);
        let numbers = (count > 0).then(|| {
            let modes = *rest.first().unwrap_or_else(|| broken(BROKEN));
            (rest, from_fn(|kind| modes >> (6 - 2 * kind) & 3 == 3))
        });
        Tables { codes, numbers }
    }
}

impl Earlier {
    /// Goes past some blocks of a frame.
    pub fn go_past(&mut self, blocks: &[u8]) {
        // Only the last ones matter.
        let (mut codes, mut numbers) = (None, [None; KINDS]);
        for block in Blocks::in_frame(blocks) {
            let tables = Tables::of(&block);
            if let Some((Some(own), _)) = tables.codes {
                codes = Some(own);
            }
            if let Some((own, are_earlier)) = tables.numbers {
                numbers.iter_mut().zip(are_earlier).filter(|(_, is_earlier)| !is_earlier).for_each(|(number, _)| *number = Some(own));
            }
        }
        if let Some(codes) = codes {
            self.codes = Description::new(codes);
        }
        for (number, own) in self.numbers.iter_mut().zip(numbers) {
            if let Some(own) = own {
                *number = Description::new(own);
            }
        }
    }

    /// Builds the tables that these blocks need.
    pub(super) fn restore(&self, blocks: &[u8], decoder: &mut Decoder) {
        let (mut has_codes, mut has_numbers) = (false, [false; KINDS]);
        for block in Blocks::in_frame(blocks) {
            let tables = Tables::of(&block);
            if let Some((own, literals)) = tables.codes
                && !has_codes
            {
                has_codes = true;
                if own.is_none() {
                    let earlier = self.codes.as_ref().unwrap_or_else(|| broken(BROKEN));
                    unsafe { decoder.read_codes(earlier.bytes(), literals) };
                }
            }
            if let Some((_, are_earlier)) = tables.numbers {
                for kind in (0..KINDS).filter(|kind| !std::mem::replace(&mut has_numbers[*kind], true) && are_earlier[*kind]) {
                    let earlier = self.numbers[kind].as_ref().unwrap_or_else(|| broken(BROKEN));
                    unsafe { decoder.prepare_tables(earlier.bytes(), from_fn(|other| other == kind)) };
                }
            }
        }
    }
}
