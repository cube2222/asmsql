//! What values look like as text, in results and after casting them to text. As in DuckDB, but decimals always have a digit before
//! the point. Generated code does the same, in `generate/concat.rs`.

use crate::{IntervalKind, Type, calendar::{DAY, civil}, zones::printed_offset};
use std::fmt::{self, Write};

/// Writes a value, given the number that stands for it. Not for text.
pub fn write_value(f: &mut dyn Write, number: i64, ty: Type) -> fmt::Result {
    match ty {
        _ if ty.is_infinite(number) => f.write_str(if number > 0 { "infinity" } else { "-infinity" }),
        Type::Boolean => write!(f, "{}", number == 1),
        Type::Int32 | Type::Int64 | Type::Decimal { scale: 0, .. } => write!(f, "{number}"),
        Type::UInt64 => write!(f, "{}", unsigned(number)),
        Type::Date => write_date(f, number),
        Type::Timestamp => write_timestamp(f, number, 6),
        Type::TimestampNs => write_timestamp(f, number, 9),
        Type::TimestampTz(_) | Type::TimestampTzNs(_) => write_moment(f, number, ty),
        Type::Small(small) => write_value(f, number, small.stored()),
        Type::Interval(kind) if kind.has_parts() => panic!("it has two numbers, like text"),
        Type::Interval(kind) => write_interval(f, parts_of_interval(number, kind)),
        Type::Time => write_time(f, number, 6),
        Type::TimeNs => write_time(f, number, 9),
        Type::Decimal { scale, .. } => {
            let (sign, one, width) = (if number < 0 { "-" } else { "" }, 10u128.pow(scale as u32), scale as usize);
            let number = number.unsigned_abs() as u128;
            write!(f, "{sign}{}.{:0width$}", number / one, number % one)
        }
        Type::Float32 => {
            let float = f32::from_bits(number as u32);
            match () {
                () if !float.is_finite() => write_unusual(f, float as f64),
                () => write_float(f, &|digits| format!("{float:.digits$e}"), format!("{float:e}"), &|text| text.parse() == Ok(float.abs())),
            }
        }
        Type::Float64 => {
            let float = f64::from_bits(number as u64);
            match () {
                () if !float.is_finite() => write_unusual(f, float),
                () => write_float(f, &|digits| format!("{float:.digits$e}"), format!("{float:e}"), &|text| text.parse() == Ok(float.abs())),
            }
        }
        Type::Text | Type::Blob | Type::Json | Type::List(_) | Type::LargeDecimal { .. } | Type::Struct(_) | Type::Map(_) => panic!("these have several numbers"),
    }
}

/// What the number that's stored for a [`Type::UInt64`] stands for.
pub fn unsigned(stored: i64) -> u64 {
    (stored ^ i64::MIN) as u64
}

/// A number for people, such as 1,500,000.
pub fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let is_start = |at: usize| at > 0 && (digits.len() - at) % 3 == 0;
    digits.char_indices().flat_map(|(at, digit)| is_start(at).then_some(',').into_iter().chain([digit])).collect()
}

/// The same as a string.
pub fn printed(number: i64, ty: Type) -> String {
    let mut text = String::new();
    write_value(&mut text, number, ty).expect("there's always room");
    text
}

/// The most bytes that generated code writes for a value of this type. Not for text.
///
/// The bounds of a value may come from a broken file, so it can be any number with 64 bits. Its digits can be wrong then, but there has to be room
/// for all of them.
pub fn longest(ty: Type) -> usize {
    match ty {
        Type::Boolean => 5,
        // A sign and 16 digits, although real ones have at most 10.
        Type::Int32 => 17,
        Type::Int64 | Type::UInt64 => 20,
        Type::Small(small) => longest(small.stored()),
        // A sign, a digit before the point, and the point.
        Type::Decimal { scale, .. } => 20.max(scale as usize + 2) + 1,
        // Up to 8 digits for the year, of which real ones have 7, and `(BC)` after it.
        Type::Date => 19,
        Type::Timestamp => 34,
        Type::TimestampNs => 37,
        Type::Time => 15,
        Type::TimeNs => 18,
        // With an offset such as `+01:24:00`.
        Type::TimestampTz(_) => 43,
        Type::TimestampTzNs(_) => 46,
        // Up to 16 digits for the days, of which real ones have 9, a sign before the days and the time, and `days` in between.
        Type::Interval(kind) if kind.has_parts() => panic!("it has several parts"),
        Type::Interval(_) => 39,
        // Up to 17 digits, or an exponent.
        Type::Float32 | Type::Float64 => 25,
        Type::Text | Type::Blob | Type::Json | Type::List(_) | Type::LargeDecimal { .. } | Type::Struct(_) | Type::Map(_) => panic!("text can have any length"),
    }
}

/// Infinity or NaN, which can also have a sign.
fn write_unusual(f: &mut dyn Write, float: f64) -> fmt::Result {
    write!(f, "{}{}", if float.is_sign_negative() { "-" } else { "" }, if float.is_nan() { "nan" } else { "inf" })
}

/// Writes a float that isn't infinite or NaN, given how Rust prints it with an exponent and with that many digits after the point, and
/// whether something else is read as the same float.
fn write_float(f: &mut dyn Write, exact: &dyn Fn(usize) -> String, shortest: String, is_same: &dyn Fn(&str) -> bool) -> fmt::Result {
    let (digits, exponent) = shortest.split_once('e').expect("it has an exponent");
    let (sign, digits) = digits.strip_prefix('-').map_or(("", digits), |digits| ("-", digits));
    let mut digits = digits.replace('.', "");
    // If two numbers are equally close, Rust takes the larger one, and DuckDB the one whose last digit is even.
    let longer = exact(digits.len() + 30).split_once('e').expect("it has an exponent").0.replace(['.', '-'], "");
    let last = digits.pop().expect("there's at least one");
    let even = format!("{digits}{}", (last as u8 - (last as u8 & 1)) as char);
    let is_middle = longer[even.len()..].strip_prefix('5').is_some_and(|rest| rest.bytes().all(|digit| digit == b'0'));
    let digits = if is_middle && is_same(&format!("{even}e{}", exponent.parse::<i32>().expect("it's a number") - even.len() as i32 + 1)) { even } else { format!("{digits}{last}") };

    let exponent: i32 = exponent.parse().expect("it's a number");
    let or_zero = |digits: &str| if digits.is_empty() { "0".to_string() } else { digits.to_string() };
    match exponent {
        0..16 => {
            let whole = exponent as usize + 1;
            let digits = format!("{digits:0<whole$}");
            write!(f, "{sign}{}.{}", &digits[..whole], or_zero(&digits[whole..]))
        }
        -4..0 => write!(f, "{sign}0.{}{digits}", "0".repeat(-exponent as usize - 1)),
        // At least two digits, and always a sign.
        _ => write!(f, "{sign}{}{}{}e{exponent:+03}", &digits[..1], if digits.len() > 1 { "." } else { "" }, &digits[1..]),
    }
}

/// A number of units since 1970, each of which is a second divided by a power of ten.
fn write_timestamp(f: &mut dyn Write, number: i64, digits: usize) -> fmt::Result {
    let units = 10i64.pow(digits as u32);
    let (seconds, rest) = (number.div_euclid(units), number.rem_euclid(units));
    write_date(f, seconds.div_euclid(86_400))?;
    f.write_char(' ')?;
    write_time(f, seconds.rem_euclid(86_400) * units + rest, digits)
}

/// The local time in the zone of the type, and how far that is from UTC, as `2024-07-01 12:00:00+02`.
fn write_moment(f: &mut dyn Write, number: i64, ty: Type) -> fmt::Result {
    let (zone, units, digits) = (ty.zone().expect("it has one"), if ty.has_nanos() { 1000 } else { 1 }, if ty.has_nanos() { 9 } else { 6 });
    let offset = zone.offset(number.div_euclid(units), false);
    // Only for moments that are hundreds of thousands of years away, or centuries for nanoseconds, the local time doesn't fit.
    write_timestamp(f, number.saturating_add(offset * units), digits)?;
    f.write_str(&printed_offset(offset))
}

/// The months, days and microseconds of an interval that's a single number.
pub fn parts_of_interval(number: i64, kind: IntervalKind) -> [i64; 3] {
    if kind == IntervalKind::Time { [0, 0, number] } else { [0, number / DAY, number % DAY] }
}

/// The months, days and microseconds of an interval, as `1 year 2 months 3 days 04:05:06.7`. What's 0 is left out, unless all of it is. Each part has its own sign.
pub fn write_interval(f: &mut dyn Write, [months, days, micros]: [i64; 3]) -> fmt::Result {
    let mut separator = "";
    for (count, unit) in [(months / 12, "year"), (months % 12, "month"), (days, "day")] {
        if count != 0 {
            write!(f, "{separator}{count} {unit}{}", if count.abs() == 1 { "" } else { "s" })?;
            separator = " ";
        }
    }
    if micros == 0 && !separator.is_empty() {
        return Ok(());
    }
    let (sign, size) = (if micros < 0 { "-" } else { "" }, micros.unsigned_abs());
    let (seconds, rest) = (size / 1_000_000, size % 1_000_000);
    write!(f, "{separator}{sign}{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)?;
    if rest > 0 { write!(f, ".{}", format!("{rest:06}").trim_end_matches('0')) } else { Ok(()) }
}

/// The time of a day, as `02:03:04.5`. Each unit is a second divided by a power of ten.
fn write_time(f: &mut dyn Write, number: i64, digits: usize) -> fmt::Result {
    let units = 10i64.pow(digits as u32);
    let (seconds, rest) = (number.div_euclid(units), number.rem_euclid(units));
    write!(f, "{:02}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)?;
    if rest > 0 { write!(f, ".{}", format!("{rest:0digits$}").trim_end_matches('0')) } else { Ok(()) }
}

/// Another way to write a whole number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NumberForm {
    /// With zeros in front until it has this many digits. A negative one doesn't get any, as in DuckDB's `strftime`. It's always one of dates and times, so it has far less than
    /// 16 digits.
    Padded(u8),
    /// All 64 bits, with a digit for each 1 or 4 of them, but without zeros in front.
    Bits(u8),
    /// The character in Unicode that has this number. There has to be one.
    Character,
}

impl NumberForm {
    /// A simple version, for tests and constants.
    pub fn text(self, number: i64) -> String {
        match self {
            NumberForm::Padded(_) if number < 0 => number.to_string(),
            NumberForm::Padded(digits) => format!("{number:0width$}", width = digits as usize),
            NumberForm::Bits(4) => format!("{number:x}"),
            NumberForm::Bits(_) => format!("{number:b}"),
            NumberForm::Character => u32::try_from(number).ok().and_then(char::from_u32).unwrap_or(char::REPLACEMENT_CHARACTER).into(),
        }
    }
}

fn write_date(f: &mut dyn Write, days: i64) -> fmt::Result {
    let (year, month, day) = civil(days);
    // The year before 1 is 1 BC.
    let (year, era) = if year > 0 { (year, "") } else { (1 - year, " (BC)") };
    write!(f, "{year:04}-{month:02}-{day:02}{era}")
}
