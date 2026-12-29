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

use super::{SHORT_TEXT, TextVars, WorkSize, length, new::NEW_TEXT_SLACK, prefix};
use crate::{calendar::DAY, generate::TextWriter, write_interval};
use backend::{BitRange, Builder, Cond, P, Val, Var, X};

/// How many microseconds a month counts for in comparisons.
pub const MONTH: i64 = 30 * DAY;

const SIGN: u64 = 1 << 63;

/// The size of one that needs an address.
pub const LONG: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IntervalPart {
    Months,
    Days,
}

/// The bytes for a length, days and months. Everything has to fit.
pub fn simple_pack([length, days, months]: [i64; 3]) -> Vec<u8> {
    let start = (length as u64 ^ SIGN).to_be_bytes();
    match (i16::try_from(days), i16::try_from(months)) {
        (Ok(days), Ok(months)) => [&start[..], &days.to_le_bytes(), &months.to_le_bytes()].concat(),
        _ => [&start[..], &(days as i32).to_le_bytes(), &(months as i32).to_le_bytes()].concat(),
    }
}

/// The months, the days and the microseconds of a stored one.
pub fn unpacked(bytes: &[u8]) -> [i64; 3] {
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
    [months, days, length.wrapping_sub(days * DAY).wrapping_sub(months.wrapping_mul(MONTH))]
}

pub fn simple_part(part: IntervalPart, bytes: &[u8]) -> i64 {
    let [months, days, _] = unpacked(bytes);
    if part == IntervalPart::Months { months } else { days }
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

/// How many bytes one has in a Parquet file.
pub const IN_FILE: usize = 12;

/// Reads one from a Parquet file, and [packs](pack) it. As in DuckDB, months and days have a sign, although the format has none. If it's longer than about 292,000 years, its
/// length doesn't fit, and it's an empty text.
pub fn from_file(f: &mut Builder, from: Var<P>, strings: Var<P>) -> [Val<X>; 2] {
    let [months, days] = [0, 4].map(|at| f.ldrsw(from, at)).map(|part| f.variable(part));
    // In milliseconds, all of them fit.
    let [month, day, thousand] = [MONTH / 1000, DAY / 1000, 1000].map(|size| f.constant::<X>(size as u64));
    let time = f.ldr_w(from, 8);
    let with_days = f.madd_x(days, day, time);
    let millis = f.madd_x(months, month, with_days);
    let length = f.mul_x(millis, thousand);
    let length = f.variable(length);
    let [first, rest] = pack(f, [length, days, months], strings);
    let (most, all) = (f.constant::<X>((i64::MAX / 1000) as u64), f.constant::<X>((i64::MAX / 1000 * 2) as u64));
    let distance = f.add_x(millis, most);
    let zero = f.constant::<X>(0);
    [first, rest].map(|half| f.select_x(distance, Cond::BelowEq, all, half, zero))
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
pub fn print(f: &mut Builder, text: TextVars, strings: Var<P>) -> [Val<X>; 2] {
    let length = prefix(f, text.first, text.rest, 64);
    let [months, days] = [IntervalPart::Months, IntervalPart::Days].map(|part| self::part(f, part, text));
    let (month, day) = (f.constant::<X>(MONTH as u64), f.constant::<X>(DAY as u64));
    let rest = f.msub_x(months, month, length);
    let micros = f.msub_x(days, day, rest);
    let mut writer = TextWriter::new(f, strings);
    writer.interval_parts([months, days, micros]);
    writer.finish(None)
}

/// The same as [`simple_part`].
pub fn part(f: &mut Builder, part: IntervalPart, text: TextVars) -> Val<X> {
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
    };
    let most = f.constant::<X>(SHORT_TEXT as u64);
    f.select_x(len, Cond::BelowEq, most, short, long)
}
