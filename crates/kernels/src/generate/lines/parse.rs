//! Simple versions of the kernels in Rust, for values that are written in an unusual way, and for finding out the types of
//! columns.

use super::moments;
use extension::{Type, Zone, calendar::{HOUR, MINUTE, SECOND}};

/// Reads a value of a type other than text, without its quotes. `None` if it isn't one.
pub fn parse(text: &[u8], ty: Type) -> Option<i64> {
    let text = text.trim_ascii();
    if let Some(infinite) = moments::infinite(text, ty) {
        return Some(infinite);
    }
    match ty {
        Type::Int64 => whole_number(text, 0, true),
        // Large ones only without a point or an exponent.
        Type::UInt64 => str::from_utf8(text).ok()?.parse::<u64>().ok().or_else(|| whole_number(text, 0, true)?.try_into().ok()).map(|number| number as i64 ^ i64::MIN),
        Type::Float64 => str::from_utf8(text).ok()?.parse::<f64>().ok().map(|float| float.to_bits() as i64),
        Type::Boolean if text.eq_ignore_ascii_case(b"true") => Some(1),
        Type::Boolean if text.eq_ignore_ascii_case(b"false") => Some(0),
        Type::Date => moments::date(str::from_utf8(text).ok()?),
        Type::Time | Type::TimeNs => moments::time(str::from_utf8(text).ok()?, ty),
        // It would lose what it says about its time zone.
        Type::Timestamp | Type::TimestampNs if has_zone(text) => None,
        _ if matches!(ty.without_zone(), Type::Timestamp | Type::TimestampNs) => moment(str::from_utf8(text).ok()?, ty),
        _ => None,
    }
}

/// A timestamp of a type, in UTC or in the time zone that comes after it: `Z`, `+02`, `+0200`, `+02:00` or `+01:24:30`. If the type has a zone, that can also be a name such as `Europe/Warsaw`,
/// and without anything, it's local time in the zone of the type.
pub fn moment(text: &str, ty: Type) -> Option<i64> {
    // Given how far a local time is ahead of UTC. Only the moment itself has to fit.
    let read = |text: &str, ahead: &dyn Fn(i64) -> i64| {
        let (seconds, nanos) = moments::moment(text)?;
        let local = seconds.checked_mul(SECOND)?.checked_add(nanos / 1000)?;
        let micros = local as i128 - ahead(local) as i128;
        let number = if ty.has_nanos() { micros * 1000 + nanos as i128 % 1000 } else { micros };
        ty.limits().contains(number).then_some(number as i64)
    };
    let local = |zone: Zone, text: &str| read(text, &|time| zone.offset(time, true));
    if let Some(utc) = text.strip_suffix('Z') {
        return read(utc, &|_| 0);
    }
    let after_date = text.find([' ', 'T']).unwrap_or(text.len());
    if let Some(zone) = ty.zone() {
        // A name can have digits and signs as well, but starts with a letter.
        let name = text.rfind(' ').filter(|at| *at > after_date && text[at + 1..].starts_with(|first: char| first.is_ascii_alphabetic()));
        if let Some(at) = name {
            return local(Zone::named(&text[at + 1..]).ok()?, &text[..at]);
        }
        if text.rfind(['+', '-']).is_none_or(|at| at <= after_date) {
            return local(zone, text);
        }
    }
    let Some(at) = text.rfind(['+', '-']).filter(|at| *at > after_date) else { return read(text, &|_| 0) };
    let (hours, minutes, seconds) = match text.as_bytes()[at + 1..] {
        [a, b] => ([a, b], [b'0'; 2], [b'0'; 2]),
        [a, b, c, d] | [a, b, b':', c, d] => ([a, b], [c, d], [b'0'; 2]),
        // Before clocks went by zones.
        [a, b, b':', c, d, b':', e, f] => ([a, b], [c, d], [e, f]),
        _ => return None,
    };
    let number = |digits: [u8; 2]| digits.iter().all(|digit| digit.is_ascii_digit()).then(|| ((digits[0] - b'0') * 10 + digits[1] - b'0') as i64);
    let is_part = |part: &i64| *part < 60;
    let ahead = number(hours).filter(|hours| *hours < 24)? * HOUR + number(minutes).filter(is_part)? * MINUTE + number(seconds).filter(is_part)? * SECOND;
    // There has to be a time.
    let local = text[..at].contains(':').then_some(&text[..at])?;
    // Without a zone in the type, it's the time that's written there, as in PostgreSQL and DuckDB.
    let ahead = if ty.zone().is_none() { 0 } else { ahead };
    read(local, &|_| if text.as_bytes()[at] == b'+' { ahead } else { -ahead })
}

/// The closest integer to a number that can have a point and an exponent, after moving the point by this many digits. If two are equally
/// close, it's the even one, or the one that is further away from 0.
pub fn whole_number(text: &[u8], scale: u8, to_even: bool) -> Option<i64> {
    wide_number(text, scale, to_even, 1 << 64).and_then(|number| i64::try_from(number).ok())
}

/// The same with up to 128 bits. `None` as well if it's much larger than `most`.
pub fn wide_number(text: &[u8], scale: u8, to_even: bool, most: i128) -> Option<i128> {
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
        number = number.checked_mul(10)?.checked_add((digit - b'0') as i128)?;
        if number > most {
            return None;
        }
    }
    for _ in digits().count() as i64..kept {
        if number == 0 {
            break;
        }
        number = number.checked_mul(10)?;
        if number > most {
            return None;
        }
    }
    if kept >= 0 {
        let mut rest = digits().skip(kept as usize);
        let first = rest.next().map_or(0, |digit| digit - b'0');
        let is_more = rest.any(|digit| *digit != b'0');
        number += (first > 5 || first == 5 && (is_more || !to_even || number % 2 == 1)) as i128;
    }
    Some(if negative { -number } else { number })
}

/// Whether a timestamp says how far it is from UTC.
pub fn has_zone(text: &[u8]) -> bool {
    text.ends_with(b"Z") || text.iter().skip_while(|byte| !b" T".contains(byte)).any(|byte| b"+-".contains(byte))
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
    /// Whole numbers, of which some are negative. For most purposes, that's a [`Type::Int64`] like any other, but not together with one that's too large for it.
    Negative,
    /// Only `infinity`, which can be a number, a date or a timestamp.
    Infinite,
}

impl Guess {
    /// For a single value that isn't null. Only goes for the types where nothing is lost: numbers that start with zeros or
    /// a plus are text, because these may well be something else, such as postal codes. Timestamps that say how far they are from UTC are shown in this zone.
    pub fn new(text: &[u8], zone: Zone) -> Guess {
        let first = text.first().copied().unwrap_or(b' ');
        let is = |ty: Type| parse(text, ty).is_some();
        Guess::Is(match first {
            b't' | b'T' | b'f' | b'F' if is(Type::Boolean) => Type::Boolean,
            b'0'..=b'9' if text.len() >= 10 && text[4] == b'-' && text[7] == b'-' => match text.get(10) {
                None if is(Type::Date) => Type::Date,
                // Even if it's too far away for nanoseconds. Then it can't be read, instead of losing some digits.
                Some(b' ' | b'T') if text.last() != Some(&b' ') && str::from_utf8(text).is_ok_and(|text| moment(text, Type::Timestamp).is_some()) => {
                    let ty = if has_nanos(text) { Type::TimestampNs } else { Type::Timestamp };
                    if has_zone(text) { ty.in_zone(zone) } else { ty }
                }
                _ => Type::Text,
            },
            // Without seconds, it could also be minutes and seconds, or the result of a game.
            b'0'..=b'9' if text.len() >= 8 && text[2] == b':' && text[5] == b':' && is(Type::Time) => if has_nanos(text) { Type::TimeNs } else { Type::Time },
            b'-' | b'i' | b'I' if moments::infinite(text, Type::Date).is_some() => return Guess::Infinite,
            b'-' if Guess::number(text) == Type::Int64 => return Guess::Negative,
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
        } else if is_whole && parse(text, Type::UInt64).is_some() {
            Type::UInt64
        } else if parse(text, Type::Float64).is_some() {
            Type::Float64
        } else {
            Type::Text
        }
    }

    /// For a column that has both. If only some timestamps say how far they are from UTC, the others are in local time.
    pub fn or(self, other: Guess) -> Guess {
        match (self, other) {
            (Guess::Nothing, guess) | (guess, Guess::Nothing) => guess,
            (Guess::Is(a), Guess::Is(b)) if a == b => self,
            (Guess::Negative, Guess::Negative | Guess::Is(Type::Int64)) | (Guess::Is(Type::Int64), Guess::Negative) => Guess::Negative,
            (Guess::Infinite, Guess::Infinite) => self,
            (Guess::Infinite, other @ Guess::Is(ty)) | (other @ Guess::Is(ty), Guess::Infinite) if ty.infinity().is_some() => other,
            // No digit of these gets lost.
            (Guess::Is(Type::Int64 | Type::UInt64), Guess::Is(Type::Int64 | Type::UInt64)) => Guess::Is(Type::UInt64),
            _ if self.is_number() && other.is_number() => Guess::Is(Type::Float64),
            (Guess::Is(a), Guess::Is(b)) if [a, b].iter().all(|ty| matches!(ty.without_zone(), Type::Date | Type::Timestamp | Type::TimestampNs)) => {
                let ty = if a.has_nanos() || b.has_nanos() { Type::TimestampNs } else { Type::Timestamp };
                Guess::Is(a.zone().or(b.zone()).map_or(ty, |zone| ty.in_zone(zone)))
            }
            (Guess::Is(a), Guess::Is(b)) if a.is_time_of_day() && b.is_time_of_day() => Guess::Is(Type::TimeNs),
            _ => Guess::Is(Type::Text),
        }
    }

    fn is_number(self) -> bool {
        matches!(self, Guess::Negative | Guess::Infinite | Guess::Is(Type::Int64 | Type::UInt64 | Type::Float64))
    }

    /// Columns without any values are text.
    pub fn ty(self) -> Type {
        match self {
            Guess::Is(ty) => ty,
            Guess::Negative => Type::Int64,
            Guess::Infinite => Type::Float64,
            Guess::Nothing => Type::Text,
        }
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
        let utc = Zone::utc();
        let (with_zone, nanos_with_zone) = (Type::TimestampTz(utc), Type::TimestampTzNs(utc));
        for (text, ty) in [
            ("12", Type::Int64), ("0", Type::Int64), ("9223372036854775808", Type::UInt64), ("18446744073709551615", Type::UInt64), ("99999999999999999999", Type::Float64), ("-9223372036854775809", Type::Float64), ("1.5", Type::Float64), (".5", Type::Float64),
            ("1e5", Type::Float64), ("nan", Type::Float64), ("-inf", Type::Float64), ("true", Type::Boolean), ("FALSE", Type::Boolean),
            ("2020-02-29", Type::Date), ("2021-02-29", Type::Text), ("2020-2-9", Type::Text), ("007", Type::Text), ("+5", Type::Text), ("5 ", Type::Text), ("t", Type::Text),
            ("-", Type::Text), ("", Type::Text), ("x", Type::Text), ("-007.5", Type::Text), ("infinite", Type::Text), ("1.2.3", Type::Text), ("0.5", Type::Float64),
            ("2020-01-31 10:20:30", Type::Timestamp), ("2020-01-31T10:20:30.5Z", with_zone), ("2020-01-31 10:20", Type::Timestamp),
            ("2020-01-31 10:20:30.123456789", Type::TimestampNs), ("2020-01-31 10:20:30.1234567Z", nanos_with_zone), ("2020-01-31 10:20:30.123456+02", with_zone),
            ("3020-01-31 10:20:30.123456789", Type::TimestampNs), ("2020-01-31 10:20:30-05:30", with_zone), ("2020-01-31 10:20:30 Europe/Warsaw", Type::Text), ("2020-01-31 10", Type::Text), ("2020-01-31 25:00:00", Type::Text),
            ("2020-02-30 10:20:30", Type::Text), ("2020-01-31 10:20:30 ", Type::Text), ("2020-01-31x", Type::Text), ("2020-01-31 ", Type::Text), ("2020-1-31 10:20:30", Type::Text),
            ("10:20:30", Type::Time), ("10:20:30.1234567", Type::TimeNs), ("23:59:59.999999", Type::Time), ("24:00:00", Type::Time), ("10:20", Type::Text), ("24:00:01", Type::Text), ("10:20:60", Type::Text), ("1:20:30", Type::Text), ("10:20:30Z", Type::Text),
        ] {
            assert_eq!(Guess::new(text.as_bytes(), utc), Guess::Is(ty), "{text}");
        }
        let infinite = Guess::new(b"-Infinity", utc);
        assert_eq!((infinite, infinite.ty()), (Guess::Infinite, Type::Float64));
        for (ty, both) in [(Type::Date, Type::Date), (Type::Timestamp, Type::Timestamp), (with_zone, with_zone), (Type::Int64, Type::Float64), (Type::Float64, Type::Float64), (Type::Text, Type::Text), (Type::Boolean, Type::Text), (Type::Time, Type::Text)] {
            assert_eq!([infinite.or(Guess::Is(ty)), Guess::Is(ty).or(infinite)], [Guess::Is(both); 2], "{ty}");
        }
        let [int, float, date, large] = [Type::Int64, Type::Float64, Type::Date, Type::UInt64].map(Guess::Is);
        let negative = Guess::new(b"-5", utc);
        assert_eq!((negative, negative.or(int), int.or(negative), negative.ty(), negative.or(float), negative.or(date).ty()), (Guess::Negative, negative, negative, Type::Int64, float, Type::Text));
        assert_eq!((int.or(large), large.or(int), large.or(negative), negative.or(large), large.or(float)), (large, large, float, float, float));
        assert_eq!((int.or(float), Guess::Nothing.or(int), int.or(date).ty(), Guess::Nothing.ty()), (float, int, Type::Text, Type::Text));
        let timestamp = Guess::Is(Type::Timestamp);
        assert_eq!((date.or(timestamp), timestamp.or(date), timestamp.or(int).ty()), (timestamp, timestamp, Type::Text));
        let nanos = Guess::Is(Type::TimestampNs);
        assert_eq!((date.or(nanos), nanos.or(timestamp), nanos.or(nanos), nanos.or(int).ty()), (nanos, nanos, nanos, Type::Text));
        let [zone, both] = [with_zone, nanos_with_zone].map(Guess::Is);
        assert_eq!((date.or(zone), zone.or(timestamp), nanos.or(zone), zone.or(both), zone.or(int).ty()), (zone, zone, both, both, Type::Text));
    }

    #[test]
    fn timestamps() {
        let utc = |text: &str| moments::moment(text).and_then(|(seconds, nanos)| Some(seconds.checked_mul(SECOND)? + nanos / 1000));
        let nanos = |text: &str| moments::moment(text).and_then(|(seconds, nanos)| i64::try_from(seconds as i128 * SECOND as i128 * 1000 + nanos as i128).ok());
        for (text, expected) in [
            ("2020-01-31 10:20:30", "2020-01-31 10:20:30"), ("2020-01-31T10:20:30.5", "2020-01-31 10:20:30.5"), ("2020-01-31 10:20", "2020-01-31 10:20:00"), ("2020-01-31 10:20:30.123456789", "2020-01-31 10:20:30.123456789"),
            ("2020-01-31", "2020-01-31 00:00:00"),
        ] {
            assert!(utc(expected).is_some());
            assert_eq!((parse(text.as_bytes(), Type::Timestamp), parse(text.as_bytes(), Type::TimestampNs)), (utc(expected), nanos(expected)), "{text}");
        }
        // Without a time zone in the type, casts ignore an offset, but in files, it's an error.
        for (text, expected) in [
            ("2020-01-31T10:20:30.5Z", "2020-01-31 10:20:30.5"), ("2020-01-31 10:20Z", "2020-01-31 10:20:00"), ("2020-01-31 10:20:30+02", "2020-01-31 10:20:30"), ("2020-01-31 10:20:30.5-0530", "2020-01-31 10:20:30.5"),
            ("2020-01-01T00:30:00+01:00", "2020-01-01 00:30:00"), ("2020-01-31 10:20:30.123456789+02:00", "2020-01-31 10:20:30.123456789"),
        ] {
            assert_eq!((moment(text, Type::Timestamp), moment(text, Type::TimestampNs)), (utc(expected), nanos(expected)), "{text}");
            assert_eq!((parse(text.as_bytes(), Type::Timestamp), parse(text.as_bytes(), Type::TimestampNs)), (None, None), "{text}");
        }
        for text in ["", "Z", "10:20:30", "2020-01-31 10:20:30+", "2020-01-31 10:20:30+2", "2020-01-31 10:20:30+02:60", "2020-01-31 10:20:30-24:00", "2020-01-31 10:20:30+x1", "2020-01-31 10:20:30 CET", "2020-01-31+02", "2020-01-31 +02:00"] {
            assert_eq!((moment(text, Type::Timestamp), moment(text, Type::TimestampNs)), (None, None), "{text}");
            assert_eq!(parse(text.as_bytes(), Type::Timestamp), None, "{text}");
        }
        // Local times, once in summer and once in winter, and two that are there twice or not at all.
        let warsaw = Type::TimestampTz(Zone::named("Europe/Warsaw").unwrap());
        for (text, expected) in [
            ("2024-07-01 12:00:00", "2024-07-01 10:00:00"), ("2024-01-01", "2023-12-31 23:00:00"), ("2024-07-01 12:00:00Z", "2024-07-01 12:00:00"), ("2024-07-01T12:00:00.5-03", "2024-07-01 15:00:00.5"),
            ("2024-07-01 12:00 America/New_York", "2024-07-01 16:00:00"), ("2024-07-01 12:00:00 UTC", "2024-07-01 12:00:00"), ("2024-07-01 12:00:00 Etc/GMT+5", "2024-07-01 17:00:00"), ("1850-07-01 12:00:00-04:56:02", "1850-07-01 16:56:02"),
            ("2024-10-27 02:30:00", "2024-10-27 01:30:00"), ("2024-03-31 02:30:00", "2024-03-31 01:30:00"),
        ] {
            assert_eq!(parse(text.as_bytes(), warsaw), utc(expected), "{text}");
        }
        for text in ["", "Z", "2024-07-01 Europe/Warsaw", "2024-07-01 12:00 Nowhere/City", "2024-07-01 12:00:00 +"] {
            assert_eq!(parse(text.as_bytes(), warsaw), None, "{text}");
        }
        // The local time wouldn't fit here.
        assert_eq!(parse(b"2262-04-12 07:02:47.9434521+14:00", Type::TimestampTzNs(Zone::utc())), nanos("2262-04-11 17:02:47.9434521"));
        assert_eq!(parse(b"2262-04-12 07:02:47.9434521", Type::TimestampTzNs(Zone::named("Pacific/Apia").unwrap())), nanos("2262-04-11 18:02:47.9434521"));
        // Only without the time zone, there would be room for these.
        for text in ["3020-01-31 10:20:30", "2262-04-11 23:47:16.854775807-00:01", "1677-09-21 00:12:43.145224192+00:01"] {
            assert_eq!(parse(text.as_bytes(), Type::TimestampTzNs(Zone::utc())), None, "{text}");
        }
    }
}
