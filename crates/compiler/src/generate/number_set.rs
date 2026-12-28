//! Finds out whether a number is one of many constants, as in `x IN (3, 17, ...)`. For a few of them, comparing with each one is faster, see
//! [`NumberSet::is_faster`].
//!
//! - If they are close together, there's a bit for each number from the smallest to the largest one. If these fit into a register, no memory is needed.
//! - Otherwise, they are in a hash table where each number can only be in two places. Both are compared, so there are no branches that the CPU could get wrong.

use super::{
    lanes::{Calculator, Lanes},
    rows::Scalar,
};
use crate::{Bounds, hash::{LAST_MULTIPLIER, MULTIPLIER}};
use backend::{BitRange, Builder, Cond, D2, Mask, P, S4, Val, X};
use std::{fmt, ops::Range, sync::Arc};

pub struct NumberSet {
    /// Sorted, and all of them are different.
    numbers: Arc<[i64]>,
    /// What's looked up is the distance from this one. It's the smallest one, unless they are too far apart for 32 bits. Then it's 0.
    first: i64,
    form: Form,
}

enum Form {
    /// A bit for each distance. There's at least one more than needed, and it's 0. All larger distances use that one.
    Bits(Vec<u64>),
    /// All distances have less than 32 bits. The largest number with 32 bits isn't one of them.
    Narrow(Slots<u32>),
    Wide(Slots<i64>),
}

/// A hash table. Slots that aren't needed have a copy of one of the numbers.
struct Slots<T> {
    slots: Vec<T>,
    hash: SlotHash,
    /// Those for which there was no place, which is rare.
    others: Option<Box<NumberSet>>,
}

#[derive(Clone, Copy)]
struct SlotHash {
    multipliers: [u32; 3],
    /// How far the hash is shifted, which has 32 bits.
    shift: u32,
}

impl SlotHash {
    /// Both places for a distance with 32 bits.
    fn narrow(&self, distance: u32) -> [usize; 2] {
        [0, 1].map(|i| (distance.wrapping_mul(self.multipliers[i]) >> self.shift) as usize)
    }

    fn wide(&self, number: i64) -> [usize; 2] {
        let [low, high] = [number as u32, (number as u64 >> 32) as u32];
        let hash = low.wrapping_mul(self.multipliers[0]).wrapping_add(high.wrapping_mul(self.multipliers[1]));
        [hash, hash.wrapping_mul(self.multipliers[2])].map(|hash| (hash >> self.shift) as usize)
    }
}

/// Bits up to this size are always worth it, because they fit into the fastest cache. In 64-bit integers.
const SMALL: usize = 16 * 1024 / 8;

impl NumberSet {
    /// They have to be sorted, and different.
    pub fn new(numbers: Arc<[i64]>) -> NumberSet {
        let [first, .., last] = numbers[..] else { return NumberSet { first: numbers[0], form: Form::Bits(vec![1]), numbers } };
        let range = last.wrapping_sub(first) as u64;
        // One more bit than needed.
        let words = range / 64 + if range % 64 == 63 { 2 } else { 1 };
        // A hash table takes at least as much.
        if words <= SMALL.max(numbers.len() * 2) as u64 {
            let mut bits = vec![0; words as usize];
            for number in &*numbers {
                let distance = number.wrapping_sub(first) as u64;
                bits[(distance / 64) as usize] |= 1 << (distance % 64);
            }
            return NumberSet { numbers, first, form: Form::Bits(bits) };
        }
        if range < u32::MAX as u64 {
            let distances = numbers.iter().map(|number| number.wrapping_sub(first) as u32).collect();
            let form = Form::Narrow(Slots::new(distances, SlotHash::narrow, |distance| first.wrapping_add(distance as i64)));
            return NumberSet { numbers, first, form };
        }
        let form = Form::Wide(Slots::new(numbers.to_vec(), SlotHash::wide, |number| number));
        NumberSet { numbers, first: 0, form }
    }

    /// Whether looking up a number takes less time than comparing it with each of these runs of numbers. Measured on Graviton5, with 20 million rows.
    pub fn is_faster(&self, runs: &[&[i64]], bounds: Bounds) -> bool {
        let comparisons: usize = runs.iter().map(|run| run.len().min(2)).sum();
        // Comparing numbers with 64 bits takes twice as long.
        let most = match (&self.form, bounds.is_narrow()) {
            (Form::Bits(bits), _) if bits.len() <= 2 => 4,
            (Form::Bits(_), is_narrow) => if is_narrow { 9 } else { 6 },
            (Form::Narrow(_), true) => 14,
            (Form::Narrow(_) | Form::Wide(_), _) => 10,
        };
        comparisons > most
    }

    pub fn contains(&self, number: i64) -> bool {
        self.numbers.binary_search(&number).is_ok()
    }

    /// The memory that its code reads.
    pub fn memory(&self) -> Vec<Range<usize>> {
        fn range<T>(slice: &[T]) -> Range<usize> {
            let range = slice.as_ptr_range();
            range.start as usize..range.end as usize
        }
        let (own, others) = match &self.form {
            Form::Bits(bits) => (range(bits), &None),
            Form::Narrow(Slots { slots, others, .. }) => (range(slots), others),
            Form::Wide(Slots { slots, others, .. }) => (range(slots), others),
        };
        [own].into_iter().chain(others.iter().flat_map(|others| others.memory())).collect()
    }

    /// Emits the lookup of four numbers, whose bounds are only about speed.
    pub fn lanes(&self, c: &mut Calculator, value: Lanes, bounds: Bounds) -> Val<S4> {
        if let Form::Wide(slots) = &self.form {
            let found = slots.wide_lanes(c, value);
            return slots.others.as_ref().map_or(found, |others| {
                let other = others.lanes(c, value, bounds);
                c.f.orr(found, other)
            });
        }
        let distances = self.distances(c, value, bounds);
        match &self.form {
            Form::Bits(bits) => {
                // Whether nothing can be further away than this, so that shifts and lookups that only use the last bits of a lane are right.
                let is_within = |most: i64| bounds.min >= self.first && bounds.max as i128 - self.first as i128 <= most as i128;
                bits_of_lanes(c.f, bits, distances, is_within)
            }
            Form::Narrow(slots) => {
                let found = slots.narrow_lanes(c.f, distances);
                slots.others.as_ref().map_or(found, |others| {
                    let other = others.lanes(c, value, bounds);
                    c.f.orr(found, other)
                })
            }
            Form::Wide(_) => unreachable!("handled above"),
        }
    }

    /// The distances of four numbers from the first one, without a sign. If one doesn't fit in 32 bits, it's the largest one that does.
    fn distances(&self, c: &mut Calculator, value: Lanes, bounds: Bounds) -> Val<S4> {
        if bounds.is_narrow() {
            let numbers = c.narrow(value);
            // Numbers below the first one wrap around, and are then further away than all others.
            let first = c.f.constant::<S4>([self.first as u32; 4]);
            return if self.first == 0 { numbers } else { c.f.sub_4s(numbers, first) };
        }
        let numbers = c.wide(value);
        let first = c.f.constant::<D2>([self.first as u64; 2]);
        let [a, b] = if self.first == 0 { numbers } else { numbers.map(|numbers| c.f.sub_2d(numbers, first)) };
        let (low, high) = (c.f.uzp1_4s(a.cast(), b.cast()), c.f.uzp2_4s(a.cast(), b.cast()));
        let too_far = c.f.cmtst_4s(high, high);
        c.f.orr(low, too_far)
    }

    /// The same as [`Self::lanes`] for a single number. The result is 1 or 0.
    pub fn scalar(&self, f: &mut Builder, value: Scalar, bounds: Bounds) -> Scalar {
        Scalar { number: self.found(f, value.number, bounds), ..value }
    }

    fn found(&self, f: &mut Builder, number: Val<X>, bounds: Bounds) -> Val<X> {
        let first = f.constant::<X>(self.first as u64);
        let distance = if self.first == 0 { number } else { f.sub_x(number, first) };
        let (found, others) = match &self.form {
            Form::Bits(bits) => {
                let last = f.constant::<X>(bits.len() as u64 * 64 - 1);
                let distance = f.select_x(distance, Cond::BelowEq, last, distance, last);
                let word = if let [only] = bits[..] {
                    f.constant::<X>(only)
                } else {
                    let (bits, word) = (f.constant::<P>(bits.as_ptr() as u64), f.lsr_x(distance, 6));
                    f.ldr_x_at(bits, word)
                };
                // This only looks at the last 6 bits of the distance.
                let bit = f.lsr_x_by(word, distance);
                return f.and_x_imm(bit, Mask(BitRange { start: 0, len: 1 }));
            }
            Form::Narrow(slots) => {
                let distance = if bounds.is_narrow() {
                    f.and_x_imm(distance, LOW_HALF)
                } else {
                    let most = f.constant::<X>(u32::MAX as u64);
                    f.select_x(distance, Cond::BelowEq, most, distance, most)
                };
                let places = [0, 1].map(|i| {
                    let multiplier = f.constant::<X>(slots.hash.multipliers[i] as u64);
                    let hash = f.mul_x(distance, multiplier);
                    slots.place(f, hash)
                });
                let start = f.constant::<P>(slots.slots.as_ptr() as u64);
                (places.map(|place| {
                    let there = f.ldr_w_at(start, place);
                    f.compare_x(there, Cond::Eq, distance)
                }), &slots.others)
            }
            Form::Wide(slots) => {
                let [low, high, last] = slots.hash.multipliers.map(|multiplier| f.constant::<X>(multiplier as u64));
                let (low, half) = (f.mul_x(number, low), f.lsr_x(number, 32));
                let hash = f.madd_x(half, high, low);
                let again = f.mul_x(hash, last);
                let places = [hash, again].map(|hash| slots.place(f, hash));
                let start = f.constant::<P>(slots.slots.as_ptr() as u64);
                (places.map(|place| {
                    let there = f.ldr_x_at(start, place);
                    f.compare_x(there, Cond::Eq, number)
                }), &slots.others)
            }
        };
        let found = f.orr_x(found[0], found[1]);
        others.as_ref().map_or(found, |others| {
            let other = others.found(f, number, bounds);
            f.orr_x(found, other)
        })
    }
}

const LOW_HALF: Mask = Mask(BitRange { start: 0, len: 32 });

/// Whether these bits are set. `is_within` says whether none of the distances is larger than some number.
fn bits_of_lanes(f: &mut Builder, bits: &[u64], distances: Val<S4>, is_within: impl Fn(i64) -> bool) -> Val<S4> {
    let limited = |f: &mut Builder| {
        let last = f.constant::<S4>([bits.len() as u32 * 64 - 1; 4]);
        f.umin_4s(distances, last)
    };
    let one = f.constant::<S4>([1; 4]);
    let in_byte = |f: &mut Builder, distances: Val<S4>, mask: u32| {
        let mask = f.constant::<S4>([mask; 4]);
        let last = f.and(distances, mask);
        f.ushl_4s(one, last)
    };
    match *bits {
        // Shifting by more than 31 leaves nothing, also if the last 8 bits stand for a negative number.
        [only] if only >> 32 == 0 => {
            let distances = if is_within(255) { distances } else { limited(f) };
            let bits = f.constant::<S4>([only as u32; 4]);
            let bit = f.ushl_4s(one, distances);
            f.cmtst_4s(bits, bit)
        }
        [_] | [_, _] => {
            // Bytes after the end are 0.
            let distances = if is_within(8 * 255) { distances } else { limited(f) };
            let bytes = f.constant::<D2>([bits[0], bits.get(1).copied().unwrap_or(0)]);
            let byte = f.ushr_4s(distances, 3);
            let byte = f.tbl_16b(bytes.cast(), byte.cast());
            let bit = in_byte(f, distances, 7);
            f.cmtst_4s(byte.cast(), bit)
        }
        _ => {
            // Whatever a file says about its bounds, it must not decide which memory we read.
            let distances = limited(f);
            let words = f.ushr_4s(distances, 5);
            let start = f.constant::<P>(bits.as_ptr() as u64);
            let words = loaded(f, start, words);
            let bit = in_byte(f, distances, 31);
            f.cmtst_4s(words, bit)
        }
    }
}

/// Each lane on its own, in a general purpose register.
fn lanes(f: &mut Builder, vector: Val<S4>) -> [Val<X>; 4] {
    let halves = [f.fmov_x_d(vector.cast()), f.umov_x_high(vector.cast())];
    let [low, high] = halves.map(|half| [f.and_x_imm(half, LOW_HALF), f.lsr_x(half, 32)]);
    [low[0], low[1], high[0], high[1]]
}

/// Four numbers with 32 bits from an array.
fn loaded(f: &mut Builder, start: Val<P>, places: Val<S4>) -> Val<S4> {
    let [a, b, c, d] = lanes(f, places).map(|place| f.ldr_s_at(start, place));
    let (low, high) = (f.trn1_4s(a, b), f.trn1_4s(c, d));
    f.uzp1_2d(low.cast(), high.cast()).cast()
}

impl<T: Copy + PartialEq> Slots<T> {
    fn new(numbers: Vec<T>, places: fn(&SlotHash, T) -> [usize; 2], number: impl Fn(T) -> i64) -> Slots<T> {
        // From 20% to 40% of them are taken. Up to 50%, there usually is a place for all.
        let bits = (numbers.len() * 5 / 2).next_power_of_two().ilog2().max(1);
        const ATTEMPTS: u32 = 4;
        let attempts = (0..ATTEMPTS).map(|attempt| {
            // Any odd numbers do.
            let multipliers = [MULTIPLIER, LAST_MULTIPLIER, 0xc2b2_ae35].map(|multiplier| multiplier.wrapping_add(attempt.wrapping_mul(0x3c6e_f372)));
            let hash = SlotHash { multipliers, shift: 32 - bits };
            let (slots, others) = fill(&numbers, 1 << bits, |number| places(&hash, number));
            (slots, hash, others)
        });
        let mut best: Option<(Vec<T>, SlotHash, Vec<T>)> = None;
        for attempt in attempts {
            let is_done = attempt.2.is_empty();
            if best.as_ref().is_none_or(|best| attempt.2.len() < best.2.len()) {
                best = Some(attempt);
            }
            if is_done {
                break;
            }
        }
        let (slots, hash, others) = best.expect("there's at least one attempt");
        let mut others: Vec<i64> = others.into_iter().map(number).collect();
        others.sort();
        Slots { slots, hash, others: (!others.is_empty()).then(|| Box::new(NumberSet::new(others.into()))) }
    }

    /// The slot for a hash, of which only the low 32 bits count.
    fn place(&self, f: &mut Builder, hash: Val<X>) -> Val<X> {
        f.ubfx_x(hash, BitRange { start: self.hash.shift, len: 32 - self.hash.shift })
    }
}

impl Slots<u32> {
    fn narrow_lanes(&self, f: &mut Builder, distances: Val<S4>) -> Val<S4> {
        let start = f.constant::<P>(self.slots.as_ptr() as u64);
        let found = [0, 1].map(|i| {
            let multiplier = f.constant::<S4>([self.hash.multipliers[i]; 4]);
            let hash = f.mul_4s(distances, multiplier);
            let places = f.ushr_4s(hash, self.hash.shift as usize);
            let there = loaded(f, start, places);
            f.cmeq_4s(there, distances)
        });
        f.orr(found[0], found[1])
    }
}

impl Slots<i64> {
    fn wide_lanes(&self, c: &mut Calculator, value: Lanes) -> Val<S4> {
        let [a, b] = c.wide(value);
        let f = &mut *c.f;
        let start = f.constant::<P>(self.slots.as_ptr() as u64);
        let [low, high, last] = self.hash.multipliers.map(|multiplier| f.constant::<S4>([multiplier; 4]));
        let halves = [f.uzp1_4s(a.cast(), b.cast()), f.uzp2_4s(a.cast(), b.cast())];
        let (low, high) = (f.mul_4s(halves[0], low), f.mul_4s(halves[1], high));
        let hash = f.add_4s(low, high);
        let again = f.mul_4s(hash, last);
        let found = [hash, again].map(|hash| {
            let places = f.ushr_4s(hash, self.hash.shift as usize);
            let [first, second, third, fourth] = lanes(f, places).map(|place| f.ldr_d_at(start, place).cast::<D2>());
            let (low, high) = (f.uzp1_2d(first, second), f.uzp1_2d(third, fourth));
            [f.cmeq_2d(low, a), f.cmeq_2d(high, b)]
        });
        let [low, high]: [Val<D2>; 2] = [0, 1].map(|half| f.orr(found[0][half], found[1][half]));
        f.uzp1_4s(low.cast(), high.cast())
    }
}

/// Puts each number into one of its two places. If both are taken, the one that's there has to move to its other place, and so on. Returns the
/// slots, and all numbers for which this takes too long.
fn fill<T: Copy + PartialEq>(numbers: &[T], count: usize, places: impl Fn(T) -> [usize; 2]) -> (Vec<T>, Vec<T>) {
    const MOST_MOVES: usize = 100;
    let mut slots: Vec<Option<T>> = vec![None; count];
    let mut others = vec![];
    'numbers: for number in numbers {
        let (mut number, mut at) = (*number, places(*number)[0]);
        for _ in 0..MOST_MOVES {
            let Some(before) = slots[at].replace(number) else { continue 'numbers };
            let [first, second] = places(before);
            (number, at) = (before, if at == first { second } else { first });
        }
        others.push(number);
    }
    (slots.into_iter().map(|slot| slot.unwrap_or(numbers[0])).collect(), others)
}

impl PartialEq for NumberSet {
    fn eq(&self, other: &Self) -> bool {
        self.numbers == other.numbers
    }
}

impl fmt::Debug for NumberSet {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(&*self.numbers).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate::lanes::Known;
    use backend::Pool;

    /// Looks up four numbers at once, and then each of them on its own.
    fn found(set: &NumberSet, bounds: Bounds) -> impl Fn([i64; 4]) -> [bool; 8] {
        let mut f = Builder::new();
        let (input, output) = (f.parameter::<P>(), f.parameter::<P>());
        let halves = [f.ldr_q(input, 0), f.ldr_q(input, 16)].map(|half| half.cast::<D2>());
        let lanes = if bounds.is_narrow() { Lanes::Narrow(f.uzp1_4s(halves[0].cast(), halves[1].cast())) } else { Lanes::Wide(halves) };
        let mask = set.lanes(&mut Calculator { f: &mut f, known: &mut Known::default(), zeros: None }, lanes, bounds);
        f.str_q(mask, output, 0);
        for lane in 0..4 {
            let number = f.ldr_x(input, lane * 8);
            let found = set.scalar(&mut f, Scalar { number, present: None }, bounds);
            f.str_w(found.number, output, 16 + lane * 4);
        }
        let ok = f.mov_x_imm(0);
        f.ret(ok);
        let (function, memory) = (f.finish().allocate(Pool::ALL), set.memory());
        move |numbers| {
            let mut output = [7u32; 8];
            let range = |start: *const u8| start as usize..start as usize + 32;
            // This only allows the memory of the set.
            unsafe { function.interpret(&[numbers.as_ptr() as u64, output.as_mut_ptr() as u64], &[&memory[..], &[range(numbers.as_ptr().cast()), range(output.as_ptr().cast())]].concat()) };
            output.map(|found| match found {
                0 => false,
                1 | u32::MAX => true,
                _ => panic!("{found} is neither true nor false"),
            })
        }
    }

    fn set_of(mut numbers: Vec<i64>) -> NumberSet {
        numbers.sort();
        numbers.dedup();
        NumberSet::new(numbers.into())
    }

    /// Of all kinds and sizes, with numbers next to those in the list, or far away.
    #[test]
    fn lookups() {
        const NARROW: (i64, i64) = (i32::MIN as i64, i32::MAX as i64);
        const WIDE: (i64, i64) = (i64::MIN, i64::MAX);
        let mixed = |i: i64| (i + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15u64 as i64);
        let mut lists: Vec<Vec<i64>> = vec![vec![5], vec![NARROW.0, NARROW.1], vec![WIDE.0, WIDE.1], vec![WIDE.0, 0, 7], vec![0, u32::MAX as i64 - 1], vec![0, u32::MAX as i64], vec![-3, u32::MAX as i64 - 3]];
        // Of the bits, the last one can be at the end of a register, or of a word in memory.
        lists.extend([2, 3, 30, 31, 32, 62, 63, 64, 65, 126, 127, 128, 1000, 1023, 1024].iter().flat_map(|last| [0, -40, 1 << 20, 1 << 40].map(|first| vec![first, first + last / 2, first + last])));
        for shift in [0, 20, 33, 44, 52, 62] {
            lists.extend([4, 60, 3000].map(|count| (0..count).map(|i| mixed(i) >> shift).collect()));
        }
        for list in lists {
            let set = set_of(list);
            let is_narrow = |number: &i64| (NARROW.0..=NARROW.1).contains(number);
            for (min, max) in [NARROW, WIDE, (set.numbers[0], *set.numbers.last().unwrap()), (set.numbers[0], set.numbers[0].saturating_add(255)), (set.numbers[0], set.numbers[0].saturating_add(2040))] {
                let bounds = Bounds::new(min, max);
                if bounds.is_narrow() && !set.numbers.iter().all(is_narrow) {
                    continue;
                }
                let near = set.numbers.iter().step_by(set.numbers.len().div_ceil(50)).flat_map(|number| [0, 1, -1, 32, 64, -64, 256, 1 << 11, 1 << 32, -1 << 32].map(|more| number.wrapping_add(more)));
                let mut numbers: Vec<i64> = near.chain([min, max, 0, -1]).chain((0..200).map(|i| mixed(i) >> (i % 64))).filter(|number| (min..=max).contains(number)).collect();
                numbers.resize(numbers.len().next_multiple_of(4), min);
                let found = found(&set, bounds);
                for numbers in numbers.chunks(4) {
                    let expected = numbers.iter().map(|number| set.contains(*number)).collect::<Vec<_>>().repeat(2);
                    assert_eq!(found(numbers.try_into().unwrap())[..], expected, "{numbers:?} within {bounds:?} in {} from {}", set.numbers.len(), set.numbers[0]);
                }
            }
        }
    }

    /// Whatever the numbers look like, nearly all of them have a place in the first table.
    #[test]
    fn places() {
        let lists: [fn(i64) -> i64; 8] = [
            |i| i * 1000,
            |i| i << 10,
            |i| i << 33,
            |i| i * 1_000_000,
            |i| i * i * i,
            |i| i.wrapping_mul(0x9e37_79b9_7f4a_7c15u64 as i64),
            |i| i << 32 | i,
            |i| ((i as f64) / 8.0).to_bits() as i64,
        ];
        for (kind, number) in lists.iter().enumerate() {
            for count in [10, 100, 3000, 100_000] {
                let set = set_of((0..count).map(number).collect());
                let others = match &set.form {
                    Form::Bits(_) => &None,
                    Form::Narrow(slots) => &slots.others,
                    Form::Wide(slots) => &slots.others,
                };
                assert!(others.as_ref().map_or(0, |others| others.numbers.len()) < 10, "{others:?} of list {kind} with {count} numbers have no place");
            }
        }
    }

    /// Those without a place are found as well.
    #[test]
    fn others() {
        // All of them have the same two places.
        let places: fn(&SlotHash, i64) -> [usize; 2] = |hash, _| [0, (1 << (32 - hash.shift)) - 1];
        let slots = Slots::new(vec![10, 20, 30, 40, 50], places, |number| number);
        assert_eq!(slots.others.unwrap().numbers.len(), 3);
        let narrow = |numbers: Vec<i64>| Some(Box::new(set_of(numbers)));
        for first in [1 << 20, 1 << 50] {
            let mut set = set_of(vec![-first, 5, first]);
            match &mut set.form {
                Form::Narrow(slots) => slots.others = narrow(vec![77, 200]),
                Form::Wide(slots) => slots.others = narrow(vec![77, 200]),
                Form::Bits(_) => unreachable!("they are far apart"),
            }
            let found = found(&set, Bounds::ANY);
            assert_eq!(found([77, 200, 5, 6]), [true, true, true, false].repeat(2)[..]);
        }
    }
}
