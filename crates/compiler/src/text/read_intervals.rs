//! Casts from text to [intervals](super::intervals).
//!
//! The kernel reads whatever has only whole numbers with up to 7 digits, units with up to 8 letters, and times with seconds. All others are left to plain Rust:
//!
//! ```text
//! 1 day          3 hours -5 min          1h30m          2 months 10:20:30.5
//! ```
//!
//! Everything is read in steps of 8 bytes. The names of units are looked up in a hash table without any collisions, which also has how long each of them is.

use super::{
    Bytes, TextWork, WorkSize,
    intervals::{MONTH, length_of, pack, simple_pack},
    new::NEW_TEXT_SLACK,
    parse::{AROUND, InTexts, MOST_SHOWN, error, no_result},
};
use crate::{
    Error, IntervalKind, Type,
    calendar::{DAY, HOUR, SECOND},
    front_end::dates::{Interval, unit_names},
    lines::{OfValues, Source, numbers::{self, POWERS}},
    random_bits,
};
use backend::{BitRange, Builder, Cond, Function, P, Val, X};
use std::{mem::offset_of, ops::Range, sync::LazyLock};

const TY: Type = Type::Interval(IntervalKind::Parts);

/// The same byte 8 times.
const fn all(byte: u8) -> u64 {
    u64::from_le_bytes([byte; 8])
}

/// Which bits of the product are the place in the table.
const PLACE_BITS: usize = 8;

/// A unit that no text has, because a letter always has one of the higher bits.
const NO_UNIT: i64 = 1;

struct Units {
    /// The names are multiplied with this.
    factor: u64,
    /// The name, and the months, days and microseconds of one.
    table: [[i64; 4]; 1 << PLACE_BITS],
}

static UNITS: LazyLock<Units> = LazyLock::new(|| {
    let units: Vec<[i64; 4]> = unit_names().into_iter().filter(|name| name.len() <= 8).map(|name| {
        let Interval { months, days, micros } = Interval::unit(&name).expect("it's the name of one");
        let mut letters = [0; 8];
        letters[..name.len()].copy_from_slice(name.as_bytes());
        [i64::from_le_bytes(letters), months, days, micros]
    }).collect();
    let with = |factor: u64| {
        let mut table = [[NO_UNIT, 0, 0, 0]; 1 << PLACE_BITS];
        for unit in &units {
            let place = &mut table[((unit[0] as u64).wrapping_mul(factor) >> (64 - PLACE_BITS)) as usize];
            if place[0] != NO_UNIT {
                return None;
            }
            *place = *unit;
        }
        Some(Units { factor, table })
    };
    (0..).find_map(|number| with(random_bits(number, 0) as u64)).expect("there are always more numbers to try")
});

pub fn memory() -> Vec<Range<usize>> {
    let table = UNITS.table.as_ptr_range();
    [numbers::memory(), vec![table.start as usize..table.end as usize]].concat()
}

/// The stored interval that a text stands for. If there's none, it's an [error](super::parse::error) that's always longer, or an empty text without `explains`. If its length
/// doesn't fit in 64 bits, it's either an error as well, so that the planner takes [large ones](IntervalKind::Large), or it's [cut](super::intervals::is_cut).
pub fn simple(text: &[u8], explains: bool, can_be_cut: bool) -> Vec<u8> {
    let interval = || {
        let interval = Interval::new(str::from_utf8(text).ok()?, None).filter(|interval| interval.is_possible())?;
        let length = interval.compared().or(can_be_cut.then(|| length_of([interval.months, interval.days, interval.micros]) as i64));
        Some(length.map_or_else(|| no_result(&Error::OutOfRange.to_string()), |length| simple_pack([length, interval.days, interval.months])))
    };
    interval().unwrap_or_else(|| if explains { error(text, TY) } else { vec![] })
}

/// What the kernel leaves out.
pub fn read_unusual(texts: &[Bytes], explains: bool, can_be_cut: bool, results: *mut Bytes, work: &mut TextWork) {
    for (number, text) in texts.iter().enumerate() {
        unsafe {
            let result = simple(text.bytes(), explains, can_be_cut);
            work.strings.copy_from_nonoverlapping(result.as_ptr(), result.len());
            results.add(number).write_unaligned(Bytes::new(std::slice::from_raw_parts(work.strings, result.len())));
            work.strings = work.strings.add(result.len());
        }
    }
}

pub fn work_size(lens: impl Iterator<Item = usize>) -> WorkSize {
    // One that says that something is out of range is longer than the usual errors.
    let longest = |len: usize| 3 * len.min(MOST_SHOWN) + 2 * AROUND;
    WorkSize { strings: lens.map(longest).sum::<usize>() + NEW_TEXT_SLACK, ..WorkSize::default() }
}

/// Reads up to 8 digits at `at`: how many there are, and what they stand for.
fn digits(f: &mut Builder, at: Val<P>, left: Val<X>) -> [Val<X>; 2] {
    let (zeros, more, high) = (f.constant::<X>(all(b'0')), f.constant::<X>(all(6)), f.constant::<X>(all(0xf0)));
    let bytes = f.ldur_x(at, 0);
    let digits = f.eor_x(bytes, zeros);
    // Everything above 9 has one of the higher bits in at least one of both. A carry can only change what comes after such a byte.
    let sum = f.add_x(digits, more);
    let both = f.orr_x(digits, sum);
    let others = f.and_x(both, high);
    let count = first_byte(f, others, left);
    // The first digit comes last, with zeros before it.
    let (word, bits) = (f.constant::<X>(64), f.lsl_x(count, 3));
    let missing = f.sub_x(word, bits);
    let mut number = f.lsl_x_by(digits, missing);
    // Neighbors are put together until there's only one number.
    for (factor, by, mask) in [(10 << 8 | 1, 8, 0x00ff_00ff_00ff_00ff), (100 << 16 | 1, 16, 0x0000_ffff_0000_ffff), (10_000 << 32 | 1, 32, u32::MAX as u64)] {
        let (factor, mask) = (f.constant::<X>(factor), f.constant::<X>(mask));
        let product = f.mul_x(number, factor);
        let sums = f.lsr_x(product, by);
        number = f.and_x(sums, mask);
    }
    [count, number]
}

/// How many bytes come before the first one with a bit, but at most this many.
fn first_byte(f: &mut Builder, bits: Val<X>, most: Val<X>) -> Val<X> {
    let zeros = f.trailing_zeros_x(bits);
    let count = f.lsr_x(zeros, 3);
    f.select_x(count, Cond::Below, most, count, most)
}

/// See [`TextFn`](super::TextFn). Stops at the first text that isn't written in the usual way, or that has no result.
pub fn kernel(explains: bool) -> Function {
    static EMPTY: LazyLock<Vec<u8>> = LazyLock::new(|| simple(b"", true, false));
    let (mut texts, at) = InTexts::new();
    let empty = if explains { Bytes::new(&EMPTY) } else { Bytes::default() };
    texts.empty = [empty.first, empty.rest];
    let (end, out, work, unusual) = (texts.end(), texts.out(), texts.work(), texts.unusual());
    let f = texts.f();
    let at = f.variable(at);
    // Then nothing below can get too large before it's checked.
    let len = f.distance(end, at.fixed());
    f.branch_x_imm(len, Cond::Above, 128, unusual);
    let [months, days, micros] = [(); 3].map(|()| {
        let zero = f.constant::<X>(0);
        f.variable(zero)
    });
    let [clock, without_fraction, after_clock, part, done] = [(); 5].map(|()| f.label());

    f.place(part);
    let first = f.ldrb(at, 0);
    let [minus, plus] = [b'-', b'+'].map(|sign| f.compare_x_imm(first, Cond::Eq, sign as usize));
    let has_sign = f.add_x(minus, plus);
    let start = f.add_p(at, has_sign);
    let left = f.distance(end, start);
    let [count, number] = digits(f, start, left);
    let before_last = f.sub_x_imm(count, 1);
    f.branch_x_imm(before_last, Cond::AboveEq, 7, unusual);
    let number = f.negate_if_x(number, minus);
    let number = f.variable(number);
    let negative = f.variable(minus);
    let after = f.add_p(start, count);
    f.set(at, after);
    // It has no unit.
    f.branch_p(at, Cond::Eq, end, unusual);
    let next = f.ldrb(at, 0);
    f.branch_x_imm(next, Cond::Eq, b':' as usize, clock);

    let has_space = f.compare_x_imm(next, Cond::Eq, b' ' as usize);
    let unit = f.add_p(at, has_space);
    let left = f.distance(end, unit);
    let bytes = f.ldur_x(unit, 0);
    // Only letters and some other characters that no unit has are above the digits.
    let above = f.constant::<X>(all(0x40));
    let others = f.bic_x(above, bytes);
    let len = first_byte(f, others, left);
    f.branch_zero(len, unusual);
    let small = f.constant::<X>(all(0x20));
    let letters = f.orr_x(bytes, small);
    let (word, bits) = (f.constant::<X>(64), f.lsl_x(len, 3));
    let missing = f.sub_x(word, bits);
    let letters = f.lsl_x_by(letters, missing);
    let name = f.lsr_x_by(letters, missing);
    let (table, factor) = (f.constant::<P>(UNITS.table.as_ptr() as u64), f.constant::<X>(UNITS.factor));
    let product = f.mul_x(name, factor);
    let place = f.lsr_x(product, 64 - PLACE_BITS);
    let offset = f.lsl_x(place, size_of::<[i64; 4]>().ilog2() as usize);
    let place = f.add_p(table, offset);
    let (known, of_months) = f.ldp_x(place, 0);
    let (of_days, of_micros) = f.ldp_x(place, 16);
    f.branch_x(name, Cond::Ne, known, unusual);
    for (sum, of_unit) in [(months, of_months), (days, of_days), (micros, of_micros)] {
        let more = f.madd_x(number, of_unit, sum);
        f.set(sum, more);
    }
    let after = f.add_p(unit, len);
    f.set(at, after);
    f.branch_p(at, Cond::Eq, end, done);
    let next = f.ldrb(at, 0);
    let has_space = f.compare_x_imm(next, Cond::Eq, b' ' as usize);
    let after = f.add_p(at, has_space);
    f.set(at, after);
    f.branch_p(at, Cond::Ne, end, part);
    f.jump(unusual);

    // Such as `:20:30.5`, where the number was one of hours.
    f.place(clock);
    let left = f.distance(end, at.fixed());
    f.branch_x_imm(left, Cond::Below, b":20:30".len(), unusual);
    let bytes = f.ldur_x(at, 1);
    let (zeros, all_bytes) = (f.constant::<X>(u64::from_le_bytes(*b"00:00\0\0\0")), f.constant::<X>((1 << 40) - 1));
    let digits_of_both = f.eor_x(bytes, zeros);
    let both = f.and_x(digits_of_both, all_bytes);
    // Both numbers are below 60, and nothing is left of what's between them.
    let (more, high) = (f.constant::<X>(0x06_0a_00_06_0a), f.constant::<X>(0xf0_f0_ff_f0_f0));
    let sum = f.add_x(both, more);
    let wrong = f.orr_x(both, sum);
    let wrong = f.and_x(wrong, high);
    f.branch_not_zero(wrong, unusual);
    let digit = |f: &mut Builder, place: usize| f.ubfx_x(both, BitRange { start: 8 * place as u32, len: 4 });
    let [minutes, seconds] = [0, 3].map(|place| {
        let (tens, ones, ten) = (digit(f, place), digit(f, place + 1), f.constant::<X>(10));
        f.madd_x(tens, ten, ones)
    });
    let sixty = f.constant::<X>(60);
    let seconds = f.madd_x(minutes, sixty, seconds);
    let second = f.constant::<X>(SECOND as u64);
    let rest = f.mul_x(seconds, second);
    let rest = f.variable(rest);
    let after = f.add_p_imm(at, b":20:30".len());
    f.set(at, after);
    f.branch_p(at, Cond::Eq, end, without_fraction);
    let next = f.ldrb(at, 0);
    f.branch_x_imm(next, Cond::Ne, b'.' as usize, without_fraction);
    let start = f.add_p_imm(at, 1);
    let left = f.distance(end, start);
    let [count, fraction] = digits(f, start, left);
    let before_last = f.sub_x_imm(count, 1);
    f.branch_x_imm(before_last, Cond::AboveEq, 6, unusual);
    let (powers, six) = (f.constant::<P>(POWERS.as_ptr() as u64), f.constant::<X>(6));
    let missing = f.sub_x(six, count);
    let factor = f.ldr_x_at(powers, missing);
    let with_fraction = f.madd_x(fraction, factor, rest);
    f.set(rest, with_fraction);
    let after = f.add_p(start, count);
    f.set(at, after);

    f.place(without_fraction);
    // The hours have the sign already.
    let rest = f.negate_if_x(rest, negative);
    let hour = f.constant::<X>(HOUR as u64);
    let with_hours = f.madd_x(number, hour, rest);
    let sum = f.add_x(micros, with_hours);
    f.set(micros, sum);
    f.branch_p(at, Cond::Ne, end, after_clock);

    f.place(done);
    // Everything below these limits fits together.
    for (sum, limit) in [(months, 1 << 21), (days, 1 << 25)] {
        let (half, all) = (f.constant::<X>(limit), f.constant::<X>(2 * limit));
        let distance = f.add_x(sum, half);
        f.branch_x(distance, Cond::AboveEq, all, unusual);
    }
    let (month, day) = (f.constant::<X>(MONTH as u64), f.constant::<X>(DAY as u64));
    let length = f.madd_x(days, day, micros);
    let length = f.madd_x(months, month, length);
    let length = f.variable(length);
    let strings = f.ldr_p(work, offset_of!(TextWork, strings));
    let strings = f.variable(strings);
    let [first, second] = pack(f, [length, days, months], strings);
    f.str_p(strings, work, offset_of!(TextWork, strings));
    f.stp_x(first, second, out, 0);
    texts.advance();

    // Something else has to start with a space here.
    let f = texts.f();
    f.place(after_clock);
    let next = f.ldrb(at, 0);
    f.branch_x_imm(next, Cond::Ne, b' ' as usize, unusual);
    let after = f.add_p_imm(at, 1);
    f.set(at, after);
    f.branch_p(at, Cond::Ne, end, part);
    f.jump(unusual);
    texts.into_function()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units() {
        for name in unit_names().into_iter().filter(|name| name.len() <= 8) {
            let mut letters = [0; 8];
            letters[..name.len()].copy_from_slice(name.as_bytes());
            let place = u64::from_le_bytes(letters).wrapping_mul(UNITS.factor) >> (64 - PLACE_BITS);
            let [known, months, days, micros] = UNITS.table[place as usize];
            assert_eq!((known.to_le_bytes(), Some(Interval { months, days, micros })), (letters, Interval::unit(&name)), "{name}");
        }
    }
}
