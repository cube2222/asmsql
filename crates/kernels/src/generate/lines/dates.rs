//! Dates such as `1994-01-31`, and timestamps such as `1994-01-31 10:20:30.5`, in microseconds or nanoseconds.

use super::{InLines, OfValues, Source, nibbles};
use crate::generate::zones::offsets_of;
use backend::{B16, BitRange, Builder, Cond, D2, Function, H8, Mask, P, S4, Val, X};
use extension::{Type, Zone, calendar::{DAY, MINUTE}};
use std::{array::from_fn, ops::Range};

/// For each month from 0 to 127, and that again for years with 366 days: how many days there are in it, and from bit 8 on, in
/// all months before. Months that don't exist have none.
static MONTHS: [u32; 256] = {
    let mut table = [0; 256];
    let mut leap = 0;
    while leap < 2 {
        let days = [31, 28 + leap, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let (mut month, mut before) = (0, 0);
        while month < 12 {
            table[leap as usize * 128 + month + 1] = before << 8 | days[month];
            before += days[month];
            month += 1;
        }
        leap += 1;
    }
    table
};

/// The number of days from the end of year 0 to 1970-01-01, plus one because days start at 1.
const START: u64 = 719_163;

pub fn memory() -> Range<usize> {
    let range = MONTHS.as_ptr_range();
    range.start as usize..range.end as usize
}

const fn bits(start: u32, len: u32) -> BitRange {
    BitRange { start, len }
}

pub fn dates() -> Function {
    let (mut source, at) = InLines::new();
    date(&mut source, at, Type::Date);
    source.into_function()
}

/// The next value if it's a date without a time. `ty` can also be a timestamp.
pub fn date(source: &mut impl Source, at: Val<P>, ty: Type) {
    let f = source.f();
    let form = b"0000-00-00";
    let bytes = f.ldr_q(at, 0);
    let (digits, has_form) = digits(f, bytes.cast(), form);
    let (days, exists) = days(f, digits);
    let mut exists = f.and_x(exists, has_form);
    if ty.has_nanos() {
        // Those that are too far away are left to others. A time zone can move them by a day.
        const FURTHEST: u64 = (i64::MAX / (DAY * 1000)) as u64 - 1;
        let (furthest, all) = (f.constant::<X>(FURTHEST), f.constant::<X>(2 * FURTHEST));
        let distance = f.add_x(days, furthest);
        let is_near = f.compare_x(distance, Cond::BelowEq, all);
        exists = f.and_x(exists, is_near);
    }
    let value = match ty {
        Type::Date => days,
        _ => {
            let day = f.constant::<X>(DAY as u64);
            let mut time = f.mul_x(days, day);
            if let Some(zone) = ty.zone() {
                time = utc(f, time, zone);
            }
            if ty.has_nanos() {
                let thousand = f.constant::<X>(1000);
                time = f.mul_x(time, thousand);
            }
            time
        }
    };
    let end = f.add_p_imm(at, form.len());
    let ends = source.ends_at(end);
    let is_usual = source.f().and_x(ends, exists);
    source.finish(value, is_usual, ty);
}

pub fn timestamps(ty: Type) -> Function {
    let (mut source, at) = InLines::new();
    timestamp(&mut source, at, ty, ty.zone().is_some());
    source.into_function()
}

/// The next value if it's a date and a time, as a timestamp of this type, or only the date.
///
/// There's a space or a `T` before the time. After the seconds, there can be a point with up to 9 digits, and then a `Z`, if that `can_be_utc`.
/// Without nanoseconds, only the first 6 digits count. If the type has a zone, one without a `Z` is a local time.
pub fn timestamp(source: &mut impl Source, at: Val<P>, ty: Type, can_be_utc: bool) {
    let f = source.f();
    let (start, rest) = f.ldp_q(at, 0);
    let (start, has_start) = digits(f, start.cast(), b"0000-00-00?00:00");
    let (rest, has_seconds) = digits(f, rest.cast(), b":00");
    let between = f.ldrb(at, 10);
    let is_space = f.compare_x_imm(between, Cond::Eq, b' ' as usize);
    let is_letter = f.compare_x_imm(between, Cond::Eq, b'T' as usize);
    let is_between = f.orr_x(is_space, is_letter);

    let (days, is_date) = days(f, start);
    let start = pairs(f, start, [11, 12, 14, 15]);
    let Clock { micros: time, both, size, exists: is_time } = clock(source, at, start, rest, 16);
    let f = source.f();
    let zero = f.constant::<X>(0);
    let one_day = f.constant::<X>(DAY as u64);
    let mut timestamp = f.madd_x(days, one_day, time);
    let end = f.add_p(at, size);
    let mut end = f.add_p_imm(end, 19);
    if can_be_utc {
        let mark = f.ldrb(end, 0);
        let is_utc = f.compare_x_imm(mark, Cond::Eq, b'Z' as usize);
        end = f.add_p(end, is_utc);
        if let Some(zone) = ty.zone().filter(|zone| zone.only_offset() != Some(0)) {
            let moment = utc(f, timestamp, zone);
            timestamp = f.select_x(is_utc, Cond::Ne, zero, timestamp, moment);
        }
    }

    let checks = [has_start, has_seconds, is_between, is_date, is_time];
    let mut exists = checks.into_iter().reduce(|all, check| f.and_x(all, check)).unwrap();
    if ty.has_nanos() {
        // Those at the very end of what's possible are left to others as well.
        const FURTHEST: i64 = i64::MAX / 1000 - 1;
        let furthest = f.constant::<X>(FURTHEST as u64);
        let distance = f.add_x(timestamp, furthest);
        let all = f.constant::<X>(2 * FURTHEST as u64);
        let is_near = f.compare_x(distance, Cond::BelowEq, all);
        exists = f.and_x(exists, is_near);
        let nanos = f.umov_x_high(both);
        let thousand = f.constant::<X>(1000);
        timestamp = f.madd_x(timestamp, thousand, nanos);
    }
    let ends = source.ends_at(end);
    let is_usual = source.f().and_x(ends, exists);
    source.finish(if ty == Type::Date { days } else { timestamp }, is_usual, ty);
}

/// The time of a day in a text.
struct Clock {
    /// Since midnight. The nanoseconds after that are in the second lane of `both`.
    micros: Val<X>,
    both: Val<D2>,
    /// How many bytes the point after the seconds takes, together with its digits.
    size: Val<X>,
    /// Whether there is such a time.
    exists: Val<X>,
}

/// The rest of a time, given the hour and the minute in two lanes. The colon before the seconds comes `seconds_at` bytes after `at`, and `rest` are the digits from there on.
fn clock(source: &mut impl Source, at: Val<P>, start: Val<H8>, rest: Val<B16>, seconds_at: usize) -> Clock {
    let f = source.f();
    let time = f.fmov_x_d(start.cast());
    let (hour, minute) = (f.ubfx_x(time, bits(0, 16)), f.ubfx_x(time, bits(16, 16)));
    let is_hour = f.compare_x_imm(hour, Cond::Below, 24);
    let is_minute = f.compare_x_imm(minute, Cond::Below, 60);

    // How many bytes the point and the digits after it take. Without a point, that's none.
    let others = source.others(rest, at, seconds_at);
    let f = source.f();
    let others = f.lsr_x(others, 4 * 4);
    let count = f.trailing_zeros_x(others);
    let count = f.lsr_x(count, 2);
    let with_point = f.add_x_imm(count, 1);
    let point = f.ldrb(at, seconds_at + 3);
    let zero = f.constant::<X>(0);
    let has_point = f.compare_x_imm(point, Cond::Eq, b'.' as usize);
    let size = f.select_x(has_point, Cond::Ne, zero, with_point, zero);
    let has_digits = f.compare_x_imm(size, Cond::Ne, 1);
    let is_short = f.compare_x_imm(size, Cond::BelowEq, 10);

    // The seconds and 6 digits after them are a single number, and the last 3 digits are another one. Digits that aren't there are
    // zeros.
    let places = f.constant::<B16>(places([1, 2, 4, 5, 6, 7, 8, 9, 0xff, 10, 11, 12]));
    let digits = f.tbl_16b(rest, places);
    let first_missing = f.add_x_imm(size, 1);
    let first_missing = f.dup_16b(first_missing);
    let numbers = f.constant::<B16>(from_fn(|i| match i {
        0..2 => 0,
        2..8 => i as u8,
        _ => i as u8 - 1,
    }));
    let is_there = f.cmhi_16b(first_missing, numbers);
    let digits = f.and::<B16>(digits, is_there);
    let pairs = neighbors(f, digits);
    let hundreds = f.constant::<H8>(from_fn(|i| if i % 2 == 0 { 100 } else { 1 }));
    let scaled = f.mul_8h(pairs, hundreds);
    let fours = f.uaddlp_4s(scaled);
    let ten_thousands = f.constant::<S4>([10_000, 1, 1, 0]);
    let scaled = f.mul_4s(fours, ten_thousands);
    let both: Val<D2> = f.uaddlp_2d(scaled);
    let micros = f.fmov_x_d(both.cast());
    let one_minute = f.constant::<X>(MINUTE as u64);
    let is_second = f.compare_x(micros, Cond::Below, one_minute);

    let sixty = f.constant::<X>(60);
    let minutes = f.madd_x(hour, sixty, minute);
    let time = f.madd_x(minutes, one_minute, micros);
    let exists = [is_hour, is_minute, is_second, has_digits, is_short].into_iter().reduce(|all, check| f.and_x(all, check)).unwrap();
    Clock { micros: time, both, size, exists }
}

pub fn times(ty: Type) -> Function {
    let (mut source, at) = InLines::new();
    time(&mut source, at, ty);
    source.into_function()
}

/// The next value if it's the time of a day, such as `10:20:30.5`, with up to 9 digits after the point.
pub fn time(source: &mut impl Source, at: Val<P>, ty: Type) {
    let f = source.f();
    let (start, rest) = (f.ldur_q(at, 0), f.ldur_q(at, 5));
    let (start, has_start) = digits(f, start.cast(), b"00:00");
    let (rest, has_seconds) = digits(f, rest.cast(), b":00");
    let start = pairs(f, start, [0, 1, 3, 4]);
    let Clock { micros, both, size, exists } = clock(source, at, start, rest, 5);
    let f = source.f();
    let time = if ty.has_nanos() {
        let (nanos, thousand) = (f.umov_x_high(both), f.constant::<X>(1000));
        f.madd_x(micros, thousand, nanos)
    } else {
        micros
    };
    let end = f.add_p(at, size);
    let end = f.add_p_imm(end, 8);
    let has_form = f.and_x(has_start, has_seconds);
    let exists = f.and_x(exists, has_form);
    let ends = source.ends_at(end);
    let is_usual = source.f().and_x(ends, exists);
    source.finish(time, is_usual, ty);
}

/// The moment of a local time, in microseconds.
pub fn utc(f: &mut Builder, local: Val<X>, zone: Zone) -> Val<X> {
    let offset = offset(f, local, zone, true);
    f.sub_x(local, offset)
}

/// How far local time is ahead of UTC, at a moment in UTC or at a local time. All in microseconds.
pub fn offset(f: &mut Builder, time: Val<X>, zone: Zone, is_local: bool) -> Val<X> {
    match zone.only_offset() {
        Some(offset) => f.constant::<X>(offset as u64),
        None => offsets_of(zone, is_local).found(f, time),
    }
}

/// Subtracts what a character has to be at least, and says whether all of them are right. In the form, `0` stands for any digit, and
/// `?` for anything, as does everything after it.
fn digits(f: &mut Builder, bytes: Val<B16>, form: &[u8]) -> (Val<B16>, Val<X>) {
    let form: [u8; 16] = from_fn(|i| form.get(i).copied().unwrap_or(b'?'));
    let from = f.constant::<B16>(form.map(|char| if char == b'?' { b'0' } else { char }));
    let most = f.constant::<B16>(form.map(|char| match char {
        b'0' => 9,
        b'?' => 0xff,
        _ => 0,
    }));
    let digits = f.sub_16b(bytes, from);
    let wrong = f.cmhi_16b(digits, most);
    let wrong = nibbles(f, wrong);
    (digits, f.compare_x_imm(wrong, Cond::Eq, 0))
}

/// For a table lookup that picks these lanes, and fills all others with zeros.
fn places<const N: usize>(lanes: [u8; N]) -> [u8; 16] {
    from_fn(|i| lanes.get(i).copied().unwrap_or(0xff))
}

/// Makes a number of every two digits.
fn neighbors(f: &mut Builder, digits: Val<B16>) -> Val<H8> {
    let tens = f.constant::<B16>(from_fn(|i| if i % 2 == 0 { 10 } else { 1 }));
    let scaled = f.mul_16b(digits, tens);
    f.uaddlp_8h(scaled)
}

/// The same for the digits in these lanes.
pub fn pairs<const N: usize>(f: &mut Builder, digits: Val<B16>, lanes: [u8; N]) -> Val<H8> {
    let lanes = f.constant::<B16>(places(lanes));
    let digits = f.tbl_16b(digits, lanes);
    neighbors(f, digits)
}

/// The days from 1970-01-01 to a date in the first ten lanes, and whether there is such a date.
fn days(f: &mut Builder, digits: Val<B16>) -> (Val<X>, Val<X>) {
    let pairs = pairs(f, digits, [0, 1, 2, 3, 5, 6, 8, 9]);
    let pairs = f.fmov_x_d(pairs.cast());
    let parts = [0, 16, 32, 48].map(|start| f.ubfx_x(pairs, bits(start, 16)));
    days_of(f, parts)
}

/// The same for a date that's given by its century, the year in it, the month and the day.
pub fn days_of(f: &mut Builder, [century, year, month, day]: [Val<X>; 4]) -> (Val<X>, Val<X>) {
    // Only every fourth century has a year with 366 days at its start.
    let zero = f.constant::<X>(0);
    let decides = f.select_x(year, Cond::Eq, zero, century, year);
    let rest = f.and_x_imm(decides, Mask(bits(0, 2)));
    let is_leap = f.compare_x_imm(rest, Cond::Eq, 0);
    let month = f.and_x_imm(month, Mask(bits(0, 7)));
    let row = f.add_x_lsl(month, is_leap, 7);
    let months = f.constant::<P>(MONTHS.as_ptr() as u64);
    let month = f.ldr_w_at(months, row);
    let longest = f.and_x_imm(month, Mask(bits(0, 8)));
    let before = f.lsr_x(month, 8);

    // The years before this one.
    let hundred = f.constant::<X>(100);
    let year = f.madd_x(century, hundred, year);
    let years = f.sub_x_imm(year, 1);
    let inverse = f.constant::<X>(5243);
    let centuries = f.mul_x(years, inverse);
    let centuries = f.lsr_x(centuries, 19);
    let days_in_year = f.constant::<X>(365);
    let days = f.mul_x(years, days_in_year);
    let fourths = f.lsr_x(years, 2);
    let days = f.add_x(days, fourths);
    let days = f.sub_x(days, centuries);
    let fourths = f.lsr_x(centuries, 2);
    let days = f.add_x(days, fourths);
    let days = f.add_x(days, before);
    let days = f.add_x(days, day);
    let start = f.constant::<X>(START);
    let days = f.sub_x(days, start);

    let day_before = f.sub_x_imm(day, 1);
    let has_day = f.compare_x(day_before, Cond::Below, longest);
    let has_year = f.compare_x_imm(year, Cond::Ne, 0);
    (days, f.and_x(has_day, has_year))
}
