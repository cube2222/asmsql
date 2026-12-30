//! Intervals whose months, days and time are stored on their own, such as `1 month 26:00:00`. Those that are only a number of microseconds don't need this, see
//! [`IntervalKind`](crate::IntervalKind).
//!
//! They are stored like a text, so whatever moves texts around can move them as well:
//!
//! ```text
//! 8 bytes: the length in microseconds, with the most significant byte first and the sign flipped
//! 2 bytes: days,  2 bytes: months       if both fit. That's a text without an address
//! 4 bytes: days,  4 bytes: months       otherwise
//! ```
//!
//! So the order of the bytes is the one of the lengths, and [`TextFunction::Prefix`](super::TextFunction::Prefix) is the length itself. For that, a month has 30 days, and a day
//! 24 hours. The time is what the months and days leave of the length.
//!
//! That's enough for 292,000 years. Months and days can be more than that, because each of them has 32 bits, as in the other engines. Queries with such intervals use
//! [large ones](crate::IntervalKind::Large):
//!
//! ```text
//! 12 bytes: the length, in the same way
//!  4 bytes: days,  4 bytes: months
//! ```
//!
//! What they are compared by are the first 12 bytes, which is a text without an address.

use super::{SHORT_TEXT, TextVars, WorkSize, length, new::NEW_TEXT_SLACK, prefix};
use crate::{calendar::DAY, generate::TextWriter, write_interval};
use backend::{BitRange, Builder, Cond, P, Val, Var, X};

/// How many microseconds a month counts for in comparisons.
pub const MONTH: i64 = 30 * DAY;

const SIGN: u64 = 1 << 63;

/// The size of one that needs an address, and that of a large one.
pub const LONG: usize = 16;
pub const LARGE: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntervalPart {
    Months,
    Days,
    /// The time that's left. It's also right if the length has only kept its lowest 64 bits.
    Micros,
}

/// The bytes for a length, days and months. Everything has to fit.
pub fn simple_pack([length, days, months]: [i64; 3]) -> Vec<u8> {
    let start = (length as u64 ^ SIGN).to_be_bytes();
    match (i16::try_from(days), i16::try_from(months)) {
        (Ok(days), Ok(months)) => [&start[..], &days.to_le_bytes(), &months.to_le_bytes()].concat(),
        _ => [&start[..], &(days as i32).to_le_bytes(), &(months as i32).to_le_bytes()].concat(),
    }
}

/// The bytes of a large one, for its months, days and microseconds.
pub fn simple_pack_large([months, days, micros]: [i64; 3]) -> Vec<u8> {
    let length = length_of([months, days, micros]);
    [&(length ^ 1 << 95).to_be_bytes()[4..], &(days as i32).to_le_bytes(), &(months as i32).to_le_bytes()].concat()
}

/// In microseconds.
pub fn length_of([months, days, micros]: [i64; 3]) -> i128 {
    months as i128 * MONTH as i128 + days as i128 * DAY as i128 + micros as i128
}

/// Whether one that isn't large doesn't have its whole length.
pub fn is_cut(bytes: &[u8]) -> bool {
    i64::try_from(length_of(unpacked(bytes))).is_err()
}

/// The months, the days and the microseconds of a stored one.
pub fn unpacked(bytes: &[u8]) -> [i64; 3] {
    if let Some((length, rest)) = bytes.split_first_chunk::<12>() && let Some((days, months)) = rest.split_first_chunk::<4>() && let Ok(months) = months.try_into() {
        let low = u64::from_be_bytes(length[4..].try_into().expect("there are 8")) as i64;
        let [days, months] = [*days, months].map(|bytes| i32::from_le_bytes(bytes) as i64);
        return [months, days, time_left(low, [months, days])];
    }
    // Nulls can be empty.
    let Some((start, rest)) = bytes.split_first_chunk::<8>() else { return [0; 3] };
    let length = (u64::from_be_bytes(*start) ^ SIGN) as i64;
    let [days, months] = match *rest {
        [a, b, c, d] => [i16::from_le_bytes([a, b]) as i64, i16::from_le_bytes([c, d]) as i64],
        [a, b, c, d, e, f, g, h] => [i32::from_le_bytes([a, b, c, d]) as i64, i32::from_le_bytes([e, f, g, h]) as i64],
        // It's an [error](super::TextFunction::ReadInterval) in place of an interval. Its value doesn't matter.
        _ => return [0; 3],
    };
    // Together they fit, but one of them alone may not.
    [months, days, time_left(length, [months, days])]
}

fn time_left(length: i64, [months, days]: [i64; 2]) -> i64 {
    length.wrapping_sub(days.wrapping_mul(DAY)).wrapping_sub(months.wrapping_mul(MONTH))
}

pub fn simple_part(part: IntervalPart, bytes: &[u8]) -> i64 {
    let [months, days, micros] = unpacked(bytes);
    match part {
        IntervalPart::Months => months,
        IntervalPart::Days => days,
        IntervalPart::Micros => micros,
    }
}

/// What large ones are compared by.
pub fn simple_length(bytes: &[u8]) -> Vec<u8> {
    bytes[..bytes.len().min(SHORT_TEXT)].to_vec()
}

/// The same as [`simple_pack`], as a text. The long ones go to `strings`, which moves on.
pub fn pack(f: &mut Builder, [length, days, months]: [Var<X>; 3], strings: Var<P>) -> [Val<X>; 2] {
    let sign = f.constant::<X>(SIGN);
    let start = f.eor_x(length, sign);
    let start = f.rev_x(start);
    let [are_short_days, are_short_months] = [days, months].map(|number| {
        let (half, all) = (f.constant::<X>(1 << 15), f.constant::<X>(1 << 16));
        let distance = f.add_x(number, half);
        f.compare_x(distance, Cond::Below, all)
    });
    let is_short = f.and_x(are_short_days, are_short_months);
    // They are always written, but the memory is only used up by a long one.
    f.str_x(start, strings, 0);
    f.str_w(days, strings, 8);
    f.str_w(months, strings, 12);
    let nowhere = f.constant::<P>(0);
    let address = f.distance(strings, nowhere);
    let half = |f: &mut Builder, number: Var<X>| f.ubfx_x(number, BitRange { start: 0, len: 16 });
    let (low, high) = (half(f, days), half(f, months));
    let both = f.add_x_lsl(low, high, 16);
    let middle = f.lsr_x(start, 32);
    let rest = f.add_x_lsl(middle, both, 32);
    let zero = f.constant::<X>(0);
    let rest = f.select_x(is_short, Cond::Ne, zero, rest, address);
    let (short, long) = (f.constant::<X>(SHORT_TEXT as u64), f.constant::<X>(LONG as u64));
    let len = f.select_x(is_short, Cond::Ne, zero, short, long);
    let first = f.add_x_lsl(len, start, 32);
    let used = f.select_x(is_short, Cond::Ne, zero, zero, long);
    let after = f.add_p(strings, used);
    f.set(strings, after);
    [first, rest]
}

/// The same for a large one, and [`simple_pack_large`].
pub fn pack_large(f: &mut Builder, [months, days, micros]: [Var<X>; 3], strings: Var<P>) -> [Val<X>; 2] {
    let (month, day) = (f.constant::<X>((MONTH / DAY) as u64), f.constant::<X>(DAY as u64));
    let all_days = f.madd_x(months, month, days);
    let (high, low) = (f.smulh_x(all_days, day), f.mul_x(all_days, day));
    let (low, carry) = f.add_x_carry(low, micros);
    let sign = f.asr_x(micros, 63);
    let high = f.add_x(high, sign);
    let high = f.add_x(high, carry);
    let flipped = f.constant::<X>(1 << 31);
    let high = f.eor_x(high, flipped);
    // Its lowest 32 bits, with the most significant byte first.
    let high = f.rev_x(high);
    let start = f.lsr_x(high, 32);
    let low = f.rev_x(low);
    f.str_w(start, strings, 0);
    let second = f.add_p_imm(strings, 4);
    f.str_x(low, second, 0);
    f.str_w(days, strings, 12);
    f.str_w(months, strings, 16);
    let nowhere = f.constant::<P>(0);
    let address = f.distance(strings, nowhere);
    let len = f.constant::<X>(LARGE as u64);
    let first = f.add_x_lsl(len, start, 32);
    let after = f.add_p(strings, len);
    f.set(strings, after);
    [first, address]
}

/// The same as [`simple_length`]. Nulls can be empty.
pub fn length_of_large(f: &mut Builder, text: TextVars) -> [Val<X>; 2] {
    let at = text.start(f);
    let rest = f.ldur_x(at, 4);
    let high = f.lsr_x(text.first, 32);
    let short = f.constant::<X>(SHORT_TEXT as u64);
    [f.add_x_lsl(short, high, 32), rest]
}

/// How many bytes one has in a Parquet file.
pub const IN_FILE: usize = 12;

/// Reads one from a Parquet file, and [packs](pack) it. As in DuckDB, months and days have a sign, although the format has none. If it's longer than about 292,000 years, its
/// length is [cut](is_cut).
pub fn from_file(f: &mut Builder, from: Var<P>, strings: Var<P>) -> [Val<X>; 2] {
    let [months, days] = [0, 4].map(|at| f.ldrsw(from, at)).map(|part| f.variable(part));
    // In milliseconds, all of them fit.
    let [month, day, thousand] = [MONTH / 1000, DAY / 1000, 1000].map(|size| f.constant::<X>(size as u64));
    let time = f.ldr_w(from, 8);
    let with_days = f.madd_x(days, day, time);
    let millis = f.madd_x(months, month, with_days);
    let length = f.mul_x(millis, thousand);
    let length = f.variable(length);
    pack(f, [length, days, months], strings)
}

/// The most bytes that one can have as text: `-178956970 years -11 months -2147483648 days -2562047788:00:54.775807`, and some more.
const LONGEST: usize = 80;

pub fn text_size(count: usize) -> WorkSize {
    WorkSize { strings: count * LONGEST + NEW_TEXT_SLACK, ..WorkSize::default() }
}

/// See [`write_interval`].
pub fn simple_text(bytes: &[u8]) -> Vec<u8> {
    let mut text = String::new();
    write_interval(&mut text, unpacked(bytes)).expect("strings can have any length");
    text.into_bytes()
}

/// The same as [`simple_text`]. This starts new blocks. New strings go to `strings`, which moves on.
pub fn print(f: &mut Builder, is_large: bool, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let parts = all_parts(f, is_large, text);
    let mut writer = TextWriter::new(f, strings);
    writer.interval_parts(parts);
    writer.finish(None)
}

/// Months, days, and the time that these leave of the length.
fn all_parts(f: &mut Builder, is_large: bool, text: TextVars) -> [Val<X>; 3] {
    let length = if is_large {
        let at = text.start(f);
        let low = f.ldur_x(at, 4);
        f.rev_x(low)
    } else {
        prefix(f, text.first, text.rest, 64)
    };
    let [months, days] = [IntervalPart::Months, IntervalPart::Days].map(|part| self::part(f, part, is_large, text));
    let (month, day) = (f.constant::<X>(MONTH as u64), f.constant::<X>(DAY as u64));
    let rest = f.msub_x(months, month, length);
    [months, days, f.msub_x(days, day, rest)]
}

/// The same as [`simple_part`].
pub fn part(f: &mut Builder, part: IntervalPart, is_large: bool, text: TextVars) -> Val<X> {
    if part == IntervalPart::Micros {
        let [_, _, micros] = all_parts(f, is_large, text);
        return micros;
    }
    if is_large {
        let at = text.start(f);
        return f.ldrsw(at, if part == IntervalPart::Days { 12 } else { 16 });
    }
    let (at, len) = (text.start(f), length(f, text.first));
    // The highest one of some bits is the sign.
    let signed = |f: &mut Builder, bits: Val<X>, above: usize, len: usize| {
        let top = f.lsl_x(bits, above);
        f.asr_x(top, 64 - len)
    };
    let both = f.ldr_w(at, 8);
    let (short, long) = match part {
        IntervalPart::Days => (signed(f, both, 48, 16), signed(f, both, 32, 32)),
        IntervalPart::Months => {
            let own = f.ldr_w(at, 12);
            (signed(f, both, 32, 16), signed(f, own, 32, 32))
        }
        IntervalPart::Micros => unreachable!("it's what the others leave"),
    };
    let most = f.constant::<X>(SHORT_TEXT as u64);
    f.select_x(len, Cond::BelowEq, most, short, long)
}
