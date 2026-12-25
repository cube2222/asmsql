//! Simple versions of the kernels in Rust, for values that are written in an unusual way, and for finding out the types of
//! columns.

use crate::{
    Type,
    calendar::{HOUR, MINUTE},
    front_end::dates,
};

/// Reads a value of a type other than text, without its quotes. `None` if it isn't one.
pub fn parse(text: &[u8], ty: Type) -> Option<i64> {
    let text = text.trim_ascii();
    match ty {
        Type::Int64 => whole_number(text, 0, true),
        Type::Float64 => str::from_utf8(text).ok()?.parse::<f64>().ok().map(|float| float.to_bits() as i64),
        Type::Boolean if text.eq_ignore_ascii_case(b"true") => Some(1),
        Type::Boolean if text.eq_ignore_ascii_case(b"false") => Some(0),
        Type::Date => dates::date(str::from_utf8(text).ok()?),
        Type::Timestamp => moment(str::from_utf8(text).ok()?, dates::timestamp, 1),
        Type::TimestampNs => moment(str::from_utf8(text).ok()?, dates::timestamp_ns, 1000),
        _ => None,
    }
}

/// A timestamp in UTC, or in the time zone that comes after it, such as `Z`, `+02`, `+0200` or `+02:00`. `read` is for one without
/// a time zone, and returns this many units for each microsecond.
pub(crate) fn moment(text: &str, read: fn(&str) -> Option<i64>, units: i64) -> Option<i64> {
    if let Some(utc) = text.strip_suffix('Z') {
        return read(utc);
    }
    let after_date = text.find([' ', 'T']).unwrap_or(text.len());
    let Some(at) = text.rfind(['+', '-']).filter(|at| *at > after_date) else { return read(text) };
    let (hours, minutes) = match text.as_bytes()[at + 1..] {
        [a, b] => ([a, b], [b'0'; 2]),
        [a, b, c, d] | [a, b, b':', c, d] => ([a, b], [c, d]),
        _ => return None,
    };
    let number = |digits: [u8; 2]| digits.iter().all(|digit| digit.is_ascii_digit()).then(|| ((digits[0] - b'0') * 10 + digits[1] - b'0') as i64);
    let ahead = number(hours).filter(|hours| *hours < 24)? * HOUR + number(minutes).filter(|minutes| *minutes < 60)? * MINUTE;
    // There has to be a time.
    let local = read(text[..at].contains(':').then_some(&text[..at])?)?;
    let ahead = ahead * units;
    if text.as_bytes()[at] == b'+' { local.checked_sub(ahead) } else { local.checked_add(ahead) }
}

/// The closest integer to a number that can have a point and an exponent, after moving the point by this many digits. If two are equally
/// close, it's the even one, or the one that is further away from 0.
pub(crate) fn whole_number(text: &[u8], scale: u8, to_even: bool) -> Option<i64> {
    let (negative, text) = match text {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, text),
    };
    let (text, exponent) = match text.iter().position(|byte| byte.eq_ignore_ascii_case(&b'e')) {
        Some(at) => (&text[..at], str::from_utf8(&text[at + 1..]).ok()?.parse::<i32>().ok()?),
        None => (text, 0),
    };
    let point = text.iter().position(|byte| *byte == b'.');
    let (whole, fraction) = point.map_or((text, &[][..]), |at| (&text[..at], &text[at + 1..]));
    let digits = || whole.iter().chain(fraction);
    if digits().next().is_none() || !digits().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    // How many digits come before the point once it's moved. Those after it only matter for rounding.
    let kept = whole.len() as i64 + exponent as i64 + scale as i64;
    let mut number = 0i128;
    for (_, digit) in (0..kept).zip(digits()) {
        number = number * 10 + (digit - b'0') as i128;
        if number > 1 << 64 {
            return None;
        }
    }
    for _ in digits().count() as i64..kept {
        if number == 0 {
            break;
        }
        number *= 10;
        if number > 1 << 64 {
            return None;
        }
    }
    if kept >= 0 {
        let mut rest = digits().skip(kept as usize);
        let first = rest.next().map_or(0, |digit| digit - b'0');
        let is_more = rest.any(|digit| *digit != b'0');
        number += (first > 5 || first == 5 && (is_more || !to_even || number % 2 == 1)) as i128;
    }
    i64::try_from(if negative { -number } else { number }).ok()
}

/// Whether a timestamp has more than 6 digits after the point.
fn has_nanos(text: &[u8]) -> bool {
    let after_point = text.iter().skip_while(|byte| **byte != b'.').skip(1);
    after_point.take_while(|byte| byte.is_ascii_digit()).count() > 6
}

/// What the values of a column in a sample could be.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Guess {
    /// There were none, apart from nulls.
    #[default]
    Nothing,
    Is(Type),
}

impl Guess {
    /// For a single value that isn't null. Only goes for the types where nothing is lost: numbers that start with zeros or
    /// a plus are text, because these may well be something else, such as postal codes.
    pub fn new(text: &[u8]) -> Guess {
        let first = text.first().copied().unwrap_or(b' ');
        let is = |ty: Type| parse(text, ty).is_some();
        Guess::Is(match first {
            b't' | b'T' | b'f' | b'F' if is(Type::Boolean) => Type::Boolean,
            b'0'..=b'9' if text.len() >= 10 && text[4] == b'-' && text[7] == b'-' => match text.get(10) {
                None if is(Type::Date) => Type::Date,
                // Even if it's too far away for nanoseconds. Then it can't be read, instead of losing some digits.
                Some(b' ' | b'T') if text.last() != Some(&b' ') && is(Type::Timestamp) => if has_nanos(text) { Type::TimestampNs } else { Type::Timestamp },
                _ => Type::Text,
            },
            b'-' | b'.' | b'0'..=b'9' => Guess::number(text),
            b'n' | b'N' | b'i' | b'I' if is(Type::Float64) => Type::Float64,
            _ => Type::Text,
        })
    }

    fn number(text: &[u8]) -> Type {
        let digits = text.strip_prefix(b"-").unwrap_or(text);
        let starts_with_zeros = digits.len() > 1 && digits[0] == b'0' && digits[1].is_ascii_digit();
        if starts_with_zeros || !text.last().is_some_and(|byte| byte.is_ascii_graphic()) {
            return Type::Text;
        }
        // Most numbers don't have to be read for this.
        let end = digits.iter().position(|byte| !byte.is_ascii_digit()).unwrap_or(digits.len());
        let is_whole = end == digits.len();
        if is_whole && (1..=18).contains(&end) {
            return Type::Int64;
        }
        if !is_whole && end > 0 && digits[end] == b'.' && digits[end + 1..].iter().all(|byte| byte.is_ascii_digit()) {
            return Type::Float64;
        }
        if is_whole && parse(text, Type::Int64).is_some() {
            Type::Int64
        } else if parse(text, Type::Float64).is_some() {
            Type::Float64
        } else {
            Type::Text
        }
    }

    /// For a column that has both.
    pub fn or(self, other: Guess) -> Guess {
        match (self, other) {
            (Guess::Nothing, guess) | (guess, Guess::Nothing) => guess,
            (Guess::Is(a), Guess::Is(b)) if a == b => self,
            (Guess::Is(Type::Int64 | Type::Float64), Guess::Is(Type::Int64 | Type::Float64)) => Guess::Is(Type::Float64),
            (Guess::Is(Type::Date | Type::Timestamp), Guess::Is(Type::Date | Type::Timestamp)) => Guess::Is(Type::Timestamp),
            (Guess::Is(Type::Date | Type::Timestamp | Type::TimestampNs), Guess::Is(Type::Date | Type::Timestamp | Type::TimestampNs)) => Guess::Is(Type::TimestampNs),
            _ => Guess::Is(Type::Text),
        }
    }

    /// Columns without any values are text.
    pub fn ty(self) -> Type {
        if let Guess::Is(ty) = self { ty } else { Type::Text }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integers() {
        let max = "9223372036854775807";
        for (text, number) in [
            ("0", 0), ("-12", -12), ("+7", 7), ("007", 7), (" 7 ", 7), ("1.5", 2), ("2.5", 2), ("-2.5", -2), ("2.50001", 3), ("-0.5", 0), ("0.51", 1), (".5", 0), ("4.", 4),
            ("1e3", 1000), ("1.25E1", 12), ("1.35e1", 14), ("25e-1", 2), ("35e-1", 4), ("5e-1", 0), ("6e-1", 1), ("99e-3", 0), ("0e999999", 0), (max, i64::MAX),
            ("-9223372036854775808", i64::MIN), ("9223372036854775807.4", i64::MAX), ("0000000000000000000000000000012", 12), ("1e-2000000000", 0),
        ] {
            assert_eq!(parse(text.as_bytes(), Type::Int64), Some(number), "{text}");
        }
        for text in ["", "-", ".", "e3", "1e", "1e+", "12a", "1.2.3", "--1", "9223372036854775808", "9223372036854775807.5", "1e19", "1e2000000000", "0x10", "1 2", "nan"] {
            assert_eq!(parse(text.as_bytes(), Type::Int64), None, "{text}");
        }
    }

    #[test]
    fn guesses() {
        for (text, ty) in [
            ("12", Type::Int64), ("-0", Type::Int64), ("0", Type::Int64), ("99999999999999999999", Type::Float64), ("1.5", Type::Float64), (".5", Type::Float64),
            ("1e5", Type::Float64), ("nan", Type::Float64), ("-inf", Type::Float64), ("Infinity", Type::Float64), ("true", Type::Boolean), ("FALSE", Type::Boolean),
            ("2020-02-29", Type::Date), ("2021-02-29", Type::Text), ("2020-2-9", Type::Text), ("007", Type::Text), ("+5", Type::Text), ("5 ", Type::Text), ("t", Type::Text),
            ("-", Type::Text), ("", Type::Text), ("x", Type::Text), ("-007.5", Type::Text), ("infinite", Type::Text), ("1.2.3", Type::Text), ("0.5", Type::Float64),
            ("2020-01-31 10:20:30", Type::Timestamp), ("2020-01-31T10:20:30.5Z", Type::Timestamp), ("2020-01-31 10:20", Type::Timestamp),
            ("2020-01-31 10:20:30.123456789", Type::TimestampNs), ("2020-01-31 10:20:30.1234567Z", Type::TimestampNs), ("2020-01-31 10:20:30.123456+02", Type::Timestamp),
            ("3020-01-31 10:20:30.123456789", Type::TimestampNs), ("2020-01-31 10:20:30-05:30", Type::Timestamp), ("2020-01-31 10", Type::Text), ("2020-01-31 25:00:00", Type::Text),
            ("2020-02-30 10:20:30", Type::Text), ("2020-01-31 10:20:30 ", Type::Text), ("2020-01-31x", Type::Text), ("2020-01-31 ", Type::Text), ("2020-1-31 10:20:30", Type::Text),
        ] {
            assert_eq!(Guess::new(text.as_bytes()), Guess::Is(ty), "{text}");
        }
        let [int, float, date] = [Type::Int64, Type::Float64, Type::Date].map(Guess::Is);
        assert_eq!((int.or(float), Guess::Nothing.or(int), int.or(date).ty(), Guess::Nothing.ty()), (float, int, Type::Text, Type::Text));
        let timestamp = Guess::Is(Type::Timestamp);
        assert_eq!((date.or(timestamp), timestamp.or(date), timestamp.or(int).ty()), (timestamp, timestamp, Type::Text));
        let nanos = Guess::Is(Type::TimestampNs);
        assert_eq!((date.or(nanos), nanos.or(timestamp), nanos.or(nanos), nanos.or(int).ty()), (nanos, nanos, nanos, Type::Text));
    }

    #[test]
    fn timestamps() {
        let utc = |text: &str| dates::timestamp(text);
        for (text, expected) in [
            ("2020-01-31 10:20:30", utc("2020-01-31 10:20:30")), ("2020-01-31T10:20:30.5Z", utc("2020-01-31 10:20:30.5")), ("2020-01-31 10:20Z", utc("2020-01-31 10:20:00")),
            ("2020-01-31 10:20:30.123456789", utc("2020-01-31 10:20:30.123456")), ("2020-01-31 10:20:30+02", utc("2020-01-31 08:20:30")), ("2020-01-31 10:20:30.5-0530", utc("2020-01-31 15:50:30.5")),
            ("2020-01-01T00:30:00+01:00", utc("2019-12-31 23:30:00")), ("2020-01-31", utc("2020-01-31 00:00:00")),
        ] {
            assert!(expected.is_some());
            assert_eq!(parse(text.as_bytes(), Type::Timestamp), expected, "{text}");
        }
        for text in ["", "Z", "10:20:30", "2020-01-31 10:20:30+", "2020-01-31 10:20:30+2", "2020-01-31 10:20:30+02:60", "2020-01-31 10:20:30-24:00", "2020-01-31 10:20:30+x1", "2020-01-31 10:20:30 CET", "2020-01-31+02", "2020-01-31 +02:00"] {
            assert_eq!(parse(text.as_bytes(), Type::Timestamp), None, "{text}");
            assert_eq!(parse(text.as_bytes(), Type::TimestampNs), None, "{text}");
        }
        let nanos = |text: &str| dates::timestamp_ns(text);
        for (text, expected) in [
            ("2020-01-31 10:20:30.123456789+02:00", nanos("2020-01-31 08:20:30.123456789")), ("2020-01-31T10:20:30.5Z", nanos("2020-01-31 10:20:30.5")), ("2020-01-31", nanos("2020-01-31 00:00:00")),
        ] {
            assert!(expected.is_some());
            assert_eq!(parse(text.as_bytes(), Type::TimestampNs), expected, "{text}");
        }
        // Only without the time zone, there would be room for these.
        for text in ["3020-01-31 10:20:30", "2262-04-11 23:47:16.854775807-00:01", "1677-09-21 00:12:43.145224192+00:01"] {
            assert_eq!(parse(text.as_bytes(), Type::TimestampNs), None, "{text}");
        }
    }
}
