//! Gives texts numbers with the same order, so that whatever works with sorted numbers also works with texts. They are made for some texts, such as the times in a stored table:
//!
//! ```text
//! 2024-06-30 → 0       2024-07-01 → 2       2024-07-02 → 4
//! ```
//!
//! Any other text gets the odd number between its neighbors. So `2024-07-01 12:00` is 3.
//!
//! - **If they all have a similar form, as dates do,** the number is calculated. Only a few different bytes come up at each position, such as the 10 digits, or nothing but a dash. So a
//!   text is a number whose digits say which of these bytes it has. All times of some years fit into 64 bits, also with nanoseconds, because a month can only start with 0 or 1, for
//!   example.
//! - **Otherwise,** all different ones are sorted, and a binary search finds the place.

use super::{Bytes, SIGN, TEXT_SLACK, TextVars, compare_texts, length, prefix};
use crate::Bounds;
use backend::{B16, BitRange, Builder, Cond, H8, Mask, P, S4, Val, Var, X};
use std::{
    array::from_fn,
    fmt,
    hash::{Hash, Hasher},
    ops::Range,
};

/// Numbers aren't calculated for texts with more bytes than this. However short a text is, all of these can be read.
const LONGEST: usize = TEXT_SLACK - 8;

/// The largest number that's calculated. Each text gets twice its own, so that there are others between them.
const LARGEST: u64 = 1 << 61;

/// What can be at a position: a byte plus 1, or 0 after the end of a text.
const SYMBOLS: usize = 257;

/// Which bytes some texts have at each position: the smallest and the largest one. Only few texts have others in between, but not all of them.
#[derive(Clone, Debug)]
pub struct TextForms {
    smallest: [u8; LONGEST],
    largest: [u8; LONGEST],
    /// How many bytes the shortest one has, or `usize::MAX` if there's no text yet. Then the longest one, which can have more than [`LONGEST`].
    shortest: usize,
    longest: usize,
}

impl Default for TextForms {
    fn default() -> Self {
        TextForms { smallest: [u8::MAX; LONGEST], largest: [0; LONGEST], shortest: usize::MAX, longest: 0 }
    }
}

impl TextForms {
    pub fn add(&mut self, text: &[u8]) {
        (self.shortest, self.longest) = (self.shortest.min(text.len()), self.longest.max(text.len()));
        if text.len() <= LONGEST {
            self.smallest.iter_mut().zip(text).for_each(|(smallest, byte)| *smallest = (*smallest).min(*byte));
            self.largest.iter_mut().zip(text).for_each(|(largest, byte)| *largest = (*largest).max(*byte));
        }
    }

    /// Those of both.
    pub fn and(mut self, other: TextForms) -> TextForms {
        self.smallest.iter_mut().zip(other.smallest).for_each(|(smallest, byte)| *smallest = (*smallest).min(byte));
        self.largest.iter_mut().zip(other.largest).for_each(|(largest, byte)| *largest = (*largest).max(byte));
        TextForms { shortest: self.shortest.min(other.shortest), longest: self.longest.max(other.longest), ..self }
    }

    /// `None` if the numbers would be too large.
    pub fn numbers(&self) -> Option<TextNumbers> {
        if self.longest > LONGEST {
            return None;
        }
        let has = |position: usize, symbol: usize| match symbol.checked_sub(1) {
            Some(byte) => (self.smallest[position] as usize..=self.largest[position] as usize).contains(&byte),
            None => self.shortest <= position,
        };
        // How much a step at the next position makes, starting with the last one.
        let mut unit = 1u64;
        let mut places: Vec<[i64; SYMBOLS]> = vec![];
        for position in (0..self.longest).rev() {
            let all = unit.checked_mul((0..SYMBOLS).filter(|symbol| has(position, *symbol)).count() as u64).filter(|all| *all <= LARGEST)?;
            let mut before = 0;
            places.push(from_fn(|symbol| {
                let is_there = has(position, symbol);
                before += is_there as u64;
                // Without the symbol, it comes right before the next one.
                let number = if is_there { 2 * (before - 1) * unit } else { (2 * before * unit).wrapping_sub(1) };
                number as i64
            }));
            unit = all;
        }
        places.reverse();
        let blocks = if self.shortest == self.longest { self.blocks() } else { None };
        Some(TextNumbers::Calculated { places: places.into(), blocks, largest: 2 * unit as i64 })
    }

    /// If all of them have the same length. `None` if a step on the way would be too large.
    fn blocks(&self) -> Option<Vec<ByteBlock>> {
        let len = self.longest;
        let most = |position: usize| self.largest[position] - self.smallest[position];
        let radix = |position: usize| most(position) as u64 + 1;
        // The last one can have some of the positions of the one before.
        let starts = (0..len.div_ceil(16)).map(|number| (number * 16).min(len.saturating_sub(16)));
        let blocks = starts.enumerate().map(|(number, start)| {
            let is_new = |lane: usize| (number * 16..len).contains(&(start + lane));
            let own: [u64; 16] = from_fn(|lane| if is_new(lane) { radix(start + lane) } else { 1 });
            let after = |from: usize, count: usize| own[from..from + count].iter().product::<u64>();
            Some(ByteBlock {
                start,
                smallest: from_fn(|lane| if start + lane < len { self.smallest[start + lane] } else { 0 }),
                most: from_fn(|lane| if start + lane < len { most(start + lane) } else { u8::MAX }),
                new: from_fn(|lane| if is_new(lane) { u8::MAX } else { 0 }),
                pairs: from_fn(|lane| own[2 * lane + 1] as u16),
                fours: from_fn(|lane| after(4 * lane + 2, 2) as u32),
                eights: [after(4, 4).try_into().ok()?, after(12, 4).try_into().ok()?, 0, 0],
                half: after(8, 8),
                rest: ((start + 16).min(len)..len).map(radix).product(),
            })
        });
        blocks.collect()
    }
}

/// How to add up 16 bytes at once. First two next to each other become one number, then two of these, and so on.
#[derive(Clone, PartialEq)]
pub struct ByteBlock {
    start: usize,
    /// The smallest byte, how much larger it can be, and whether it wasn't in the block before.
    smallest: [u8; 16],
    most: [u8; 16],
    new: [u8; 16],
    /// What the first one of two is multiplied by, for each step.
    pairs: [u16; 8],
    fours: [u32; 4],
    eights: [u32; 4],
    half: u64,
    /// The same for the whole block.
    rest: u64,
}

/// The numbers of texts, given some of them. See the top of this file.
pub enum TextNumbers {
    /// For each position, what each symbol there adds to the number. It's odd if none of the texts has it there, and then everything after it makes no difference. If all texts have the
    /// same length, there's also a faster way for those.
    Calculated { places: Box<[[i64; SYMBOLS]]>, blocks: Option<Vec<ByteBlock>>, largest: i64 },
    /// All different ones in order: their first 8 bytes as numbers with the same order, the texts, and all bytes of these, with room to read after them. If the first 8 bytes of two
    /// texts are different, nothing else has to be loaded.
    Sorted { starts: Vec<u64>, texts: Vec<Bytes>, _bytes: Vec<u8> },
}

// The addresses are those of its own bytes, which never change.
unsafe impl Send for TextNumbers {}
unsafe impl Sync for TextNumbers {}

impl TextNumbers {
    /// For any texts, which have to be in order and all different.
    pub fn sorted(texts: &[&[u8]]) -> TextNumbers {
        let mut bytes = Vec::with_capacity(texts.iter().map(|text| text.len()).sum::<usize>() + TEXT_SLACK);
        let mut own = |text: &&[u8]| {
            let start = bytes.len();
            bytes.extend_from_slice(text);
            Bytes::new(&bytes[start..])
        };
        let (starts, texts) = (texts.iter().map(|text| start_of(text)).collect(), texts.iter().map(&mut own).collect());
        bytes.resize(bytes.len() + TEXT_SLACK, 0);
        TextNumbers::Sorted { starts, texts, _bytes: bytes }
    }

    /// How many bytes [`Self::sorted`] needs.
    pub fn size_of_sorted(texts: &[&[u8]]) -> usize {
        texts.iter().map(|text| text.len() + size_of::<(u64, Bytes)>()).sum::<usize>() + TEXT_SLACK
    }

    pub fn bounds(&self) -> Bounds {
        let largest = match self {
            TextNumbers::Calculated { largest, .. } => *largest,
            TextNumbers::Sorted { texts, .. } => 2 * texts.len() as i64,
        };
        Bounds::new(-1, largest + 1)
    }

    /// A simple version.
    pub fn of(&self, text: &[u8]) -> i64 {
        match self {
            TextNumbers::Calculated { places, .. } => {
                let mut number = 0;
                for (position, place) in places.iter().enumerate() {
                    let added = place[text.get(position).map_or(0, |byte| *byte as usize + 1)];
                    number += added;
                    if added % 2 != 0 {
                        return number;
                    }
                }
                number + (text.len() > places.len()) as i64
            }
            TextNumbers::Sorted { texts, .. } => match texts.binary_search_by(|other| unsafe { other.bytes() }.cmp(text)) {
                Ok(at) => 2 * at as i64,
                Err(at) => 2 * at as i64 - 1,
            },
        }
    }

    /// The memory that its code reads.
    pub(super) fn memory(&self) -> Vec<Range<usize>> {
        fn range<T>(all: &[T]) -> Range<usize> {
            let range = all.as_ptr_range();
            range.start as usize..range.end as usize
        }
        match self {
            TextNumbers::Calculated { places, .. } => vec![range(places)],
            TextNumbers::Sorted { starts, texts, _bytes } => vec![range(starts), range(texts), range(_bytes)],
        }
    }

    /// Emits the calculation. This starts new blocks.
    pub(super) fn emit(&self, f: &mut Builder, text: TextVars) -> Val<X> {
        match self {
            TextNumbers::Calculated { places, blocks, .. } => calculate(f, text, places, blocks.as_deref()),
            TextNumbers::Sorted { starts, texts, .. } => search(f, text, starts, texts),
        }
    }
}

fn calculate(f: &mut Builder, text: TextVars, places: &[[i64; SYMBOLS]], blocks: Option<&[ByteBlock]>) -> Val<X> {
    let (start, len) = (text.start(f), length(f, text.first));
    let (start, len) = (f.variable(start), f.variable(len));
    let zero = f.mov_x_imm(0);
    if places.is_empty() {
        // All of them are empty, and any other text comes after that.
        return f.compare_x(len, Cond::Above, zero);
    }
    let number = f.variable(zero);
    let (one_by_one, done) = (f.label(), f.label());
    // Usually, all of them have the same length, and the bytes that are expected.
    if let Some(blocks) = blocks {
        f.branch_x_imm(len, Cond::Ne, places.len(), one_by_one);
        let parts: Vec<(Val<X>, Val<B16>)> = blocks.iter().map(|block| block.emit(f, start)).collect();
        let (all, unexpected) = parts.into_iter().reduce(|(all, unexpected), (own, others)| (f.add_x(all, own), f.orr(unexpected, others))).expect("there's at least one");
        let unexpected = f.umaxv_4s(unexpected.cast());
        let unexpected = f.fmov_x_d(unexpected);
        f.branch_not_zero(unexpected, one_by_one);
        let twice = f.add_x(all, all);
        f.set(number, twice);
        f.jump(done);
    }

    // Up to the first byte that isn't.
    f.place(one_by_one);
    let zero = f.mov_x_imm(0);
    let position = f.variable(zero);
    let next = f.place_here();
    let byte = f.ldrb_at(start, position);
    let (symbol, zero) = (f.add_x_imm(byte, 1), f.mov_x_imm(0));
    let symbol = f.select_x(position, Cond::Below, len, symbol, zero);
    let width = f.constant::<X>(SYMBOLS as u64);
    let symbol = f.madd_x(position, width, symbol);
    let place = f.constant::<P>(places.as_ptr() as u64);
    let at = f.add_p_scaled(place, symbol, 3);
    let added = f.ldr_x(at, 0);
    let sum = f.add_x(number, added);
    f.set(number, sum);
    let is_odd = f.and_x_imm(added, Mask(BitRange { start: 0, len: 1 }));
    f.branch_not_zero(is_odd, done);
    let after = f.add_x_imm(position, 1);
    f.set(position, after);
    f.branch_x_imm(position, Cond::Below, places.len(), next);
    // Texts that go on come after the one that's the same up to here.
    let last = f.constant::<X>(places.len() as u64);
    let is_longer = f.compare_x(len, Cond::Above, last);
    let sum = f.add_x(number, is_longer);
    f.set(number, sum);
    f.place(done);
    f.get(number)
}

impl ByteBlock {
    /// The part of the number that's from these bytes, and which of them aren't as expected.
    fn emit(&self, f: &mut Builder, start: Var<P>) -> (Val<X>, Val<B16>) {
        let bytes = f.ldur_q(start, self.start);
        let (smallest, most) = (f.constant::<B16>(self.smallest), f.constant::<B16>(self.most));
        let mut digits: Val<B16> = f.sub_16b(bytes.cast(), smallest);
        let unexpected = f.cmhi_16b(digits, most);
        if self.new != [u8::MAX; 16] {
            let new = f.constant::<B16>(self.new);
            digits = f.and(digits, new);
        }
        // The first one of two is in the lower half of both.
        let low_bytes = f.constant::<S4>([0x00ff_00ff; 4]);
        let digits: Val<S4> = digits.cast();
        let first: Val<S4> = f.and(digits, low_bytes);
        let second = f.ushr_4s(digits, 8);
        let second: Val<S4> = f.and(second, low_bytes);
        let by = f.constant::<H8>(self.pairs);
        let first = f.mul_8h(first.cast::<H8>(), by);
        // They fit into 16 bits, so nothing gets into the next one.
        let pairs = f.add_4s(first.cast(), second);
        let low = f.constant::<S4>([0xffff; 4]);
        let first: Val<S4> = f.and(pairs, low);
        let (second, by) = (f.ushr_4s(pairs, 16), f.constant::<S4>(self.fours));
        let first = f.mul_4s(first, by);
        let fours = f.add_4s(first, second);
        let firsts = f.uzp1_4s(fours, fours);
        let by = f.constant::<S4>(self.eights);
        let firsts = f.umull_2d(firsts, by);
        let only_second = f.constant::<S4>([0, u32::MAX, 0, u32::MAX]);
        let seconds: Val<S4> = f.and(fours, only_second);
        let seconds = f.uaddlp_2d(seconds);
        let eights = f.add_2d(firsts, seconds);
        let (first, second) = (f.fmov_x_d(eights.cast()), f.umov_x_high(eights));
        let half = f.constant::<X>(self.half);
        let all = f.madd_x(first, half, second);
        if self.rest == 1 {
            return (all, unexpected);
        }
        let rest = f.constant::<X>(self.rest);
        (f.mul_x(all, rest), unexpected)
    }
}

/// The first 8 bytes of a text, with zeros after its end, as a number with the same order.
pub fn start_of(text: &[u8]) -> u64 {
    u64::from_be_bytes(from_fn(|at| text.get(at).copied().unwrap_or(0)))
}

fn search(f: &mut Builder, text: TextVars, starts: &[u64], texts: &[Bytes]) -> Val<X> {
    let own = prefix(f, text.first, text.rest, 64);
    // That one has the order of numbers with a sign.
    let sign = f.constant::<X>(SIGN);
    let own = f.eor_x(own, sign);
    let own = f.variable(own);
    let (zero, count) = (f.mov_x_imm(0), f.constant::<X>(texts.len() as u64));
    let (from, to) = (f.variable(zero), f.variable(count));
    let (next, found, end, done) = (f.label(), f.label(), f.label(), f.label());
    let at = f.variable(zero);
    let number = f.variable(zero);
    f.place(next);
    f.branch_x(from, Cond::AboveEq, to, end);
    let both = f.add_x(from, to);
    let middle = f.lsr_x(both, 1);
    f.set(at, middle);
    let (is_before, is_after) = (f.label(), f.label());
    let start = f.constant::<P>(starts.as_ptr() as u64);
    let other = f.ldr_x_at(start, at);
    let other = f.variable(other);
    f.branch_x(other, Cond::Below, own, is_before);
    f.branch_x(other, Cond::Above, own, is_after);
    let start = f.constant::<P>(texts.as_ptr() as u64);
    let place = f.add_p_scaled(start, at, 4);
    let (first, rest) = f.ldp_x(place, 0);
    let other = [f.variable(first), f.variable(rest)];
    let order = compare_texts(f, other, [text.first, text.rest]);
    let order = f.variable(order);
    f.branch_x_imm(order, Cond::Eq, 0, found);
    f.branch_x_imm(order, Cond::Lt, 0, is_before);
    f.place(is_after);
    let middle = f.get(at);
    f.set(to, middle);
    f.jump(next);
    f.place(is_before);
    let after = f.add_x_imm(at, 1);
    f.set(from, after);
    f.jump(next);
    f.place(found);
    let twice = f.add_x(at, at);
    f.set(number, twice);
    f.jump(done);
    f.place(end);
    let twice = f.add_x(from, from);
    let before = f.sub_x_imm(twice, 1);
    f.set(number, before);
    f.place(done);
    f.get(number)
}

impl PartialEq for TextNumbers {
    /// Those for the same texts have the same numbers.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (TextNumbers::Calculated { places, .. }, TextNumbers::Calculated { places: others, .. }) => places == others,
            (TextNumbers::Sorted { texts, .. }, TextNumbers::Sorted { texts: others, .. }) => texts.as_ptr() == others.as_ptr(),
            _ => false,
        }
    }
}

impl Eq for TextNumbers {}

impl Hash for TextNumbers {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.bounds().max.hash(state);
    }
}

impl fmt::Debug for TextNumbers {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            TextNumbers::Calculated { places, largest, .. } => write!(f, "up to {largest} from {} bytes", places.len()),
            TextNumbers::Sorted { texts, .. } => write!(f, "in a list of {}", texts.len()),
        }
    }
}
