//! Dates, timestamps and intervals in constants, and the names of their parts.

use crate::{
    Type,
    calendar::{DAY, HOUR, MINUTE, SECOND, days, days_in},
};
use sqlparser::ast::DateTimeField;

/// Reads `1994-01-31`. The month and the day can also have a single digit, and years after 9999 more than four. The years before the first one are written as `0044-03-15 (BC)`, as
/// we print them, or without the brackets, as in PostgreSQL.
pub fn date(text: &str) -> Option<i64> {
    let text = text.trim();
    let before = [" (BC)", " BC"].iter().find_map(|era| text.strip_suffix(era));
    let mut parts = before.unwrap_or(text).split('-').zip([7, 2, 2, 0]).map(|(part, most)| number(part, most));
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    // The year before the first one is 1 BC. There, it's also called 0.
    let year = if before.is_some() { Some(1 - year).filter(|year| *year < 1)? } else { year };
    let exists = parts.next().is_none() && (1..=12).contains(&month) && (1..=days_in(year, month)).contains(&day);
    exists.then(|| days(year, month, day)).filter(|days| Type::Date.limits().contains(*days as i128))
}

/// One with at most this many digits, and nothing else.
fn number(text: &str, most: usize) -> Option<i64> {
    if text.len() <= most && text.bytes().all(|byte| byte.is_ascii_digit()) { text.parse().ok() } else { None }
}

/// In microseconds. More than 6 digits after the point are cut off.
#[cfg(test)]
pub fn timestamp(text: &str) -> Option<i64> {
    let (seconds, nanos) = moment(text)?;
    Some(seconds.checked_mul(SECOND)? + nanos / 1000)
}

/// In nanoseconds. More than 9 digits after the point are cut off. `None` as well if it's too far away.
#[cfg(test)]
pub fn timestamp_ns(text: &str) -> Option<i64> {
    let (seconds, nanos) = moment(text)?;
    i64::try_from(seconds as i128 * SECOND as i128 * 1000 + nanos as i128).ok()
}

/// Reads `1994-01-31 10:20:30.5`, also with a `T` in between. The seconds, and all of the time, can be left out. Returns the
/// number of seconds, and the nanoseconds after that.
pub fn moment(text: &str) -> Option<(i64, i64)> {
    // As microseconds, a date can be too far away.
    let start = |date: &str| self::date(date).map(|days| days * (DAY / SECOND));
    let text = text.trim();
    // What comes last is the time, because there can be a `(BC)` before it.
    let Some((date, time)) = text.rsplit_once([' ', 'T']).filter(|(_, time)| time.contains(':')) else { return Some((start(text)?, 0)) };
    let (seconds, nanos) = time_of_day(time)?;
    Some((start(date).filter(|_| !date.ends_with(' '))? + seconds, nanos))
}

/// Reads `10:20:30.5` as the seconds since midnight, and the nanoseconds after that. The seconds can be left out.
fn time_of_day(time: &str) -> Option<(i64, i64)> {
    let (time, fraction) = time.split_once('.').map_or((time, None), |(time, fraction)| (time, Some(fraction)));
    let mut parts = time.split(':').map(|part| number(part, 2));
    let (hour, minute, second) = (parts.next()??, parts.next()??, parts.next());
    let exists = parts.next().is_none() && hour < 24 && minute < 60 && (second.is_some() || fraction.is_none());
    let second = second.unwrap_or(Some(0))?;
    let fraction = fraction.unwrap_or("0");
    let is_number = !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit());
    let nanos = fraction.bytes().chain([b'0'; 9]).take(9).fold(0, |number, digit| number * 10 + digit as i64 - b'0' as i64);
    let time = hour * HOUR + minute * MINUTE + second * SECOND;
    (exists && second < 60 && is_number).then_some((time / SECOND, nanos))
}

/// The same as one of the types for the time of a day, without anything that's smaller than its unit. 24:00 is the end of the day.
pub fn time(text: &str, ty: Type) -> Option<i64> {
    let text = text.trim();
    let units = if ty.has_nanos() { 1000 } else { 1 };
    if let Some((seconds, nanos)) = time_of_day(text) {
        return Some(seconds * SECOND * units + nanos * units / 1000);
    }
    let after_hour = text.strip_prefix("24")?;
    (time_of_day(&format!("00{after_hour}"))? == (0, 0)).then_some(DAY * units)
}

/// A constant interval. Its parts are added in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Interval {
    pub months: i64,
    pub days: i64,
    pub micros: i64,
}

/// As in PostgreSQL and DuckDB, for whatever is left of a month.
pub const DAYS_PER_MONTH: i64 = 30;
pub const SECONDS_PER_DAY: f64 = 86_400.0;

impl Interval {
    /// Such as `3` and `MONTH`, or `1 year -2.5 days 10:20:30` without a unit. As in PostgreSQL, that can also be `1h30m`, `3 10:20:30`, or `P1DT12H` as in ISO 8601.
    pub fn new(text: &str, unit: Option<&DateTimeField>) -> Option<Interval> {
        if let Some(unit) = unit {
            return Interval::times(text.trim(), &unit.to_string());
        }
        if let Some(text) = text.trim().strip_prefix('P') {
            return Interval::of_iso(text);
        }
        let mut sum = Interval::default();
        let words = words(text);
        let mut words = words.iter().map(String::as_str).peekable();
        words.peek()?;
        while let Some(word) = words.next() {
            let next = match word {
                time if time.contains(':') => Interval { micros: clock(time)?, ..Default::default() },
                "ago" if words.peek().is_none() => return sum.times_exactly(-1),
                // Before a time, a number without a unit is one of days, and at the end, it's one of seconds.
                number if words.peek().is_some_and(|next| next.contains(':')) => Interval::times(number, "day")?,
                number => Interval::times(number, words.next().unwrap_or("second"))?,
            };
            sum = sum.plus(next)?;
        }
        Some(sum)
    }

    /// What comes after the `P`, such as `1Y2M3DT4H5M6.5S`. An `M` stands for minutes after the `T`, and for months before it.
    fn of_iso(text: &str) -> Option<Interval> {
        let (days, time) = text.split_once('T').map_or((text, None), |(days, time)| (days, Some(time)));
        let mut sum = None;
        for (part, units) in [(days, &[('Y', "year"), ('M', "month"), ('W', "week"), ('D', "day")][..]), (time.unwrap_or(""), &[('H', "hour"), ('M', "minute"), ('S', "second")])] {
            let mut rest = part;
            while let Some(at) = rest.find(|char: char| char.is_ascii_alphabetic()) {
                let (_, unit) = units.iter().find(|(letter, _)| rest[at..].starts_with(*letter))?;
                sum = Some(Interval::times(&rest[..at], unit)?.plus(sum.unwrap_or_default())?);
                rest = &rest[at + 1..];
            }
            if !rest.is_empty() {
                return None;
            }
        }
        sum
    }

    /// This many units, which can have digits after the point.
    fn times(count: &str, unit: &str) -> Option<Interval> {
        let one = Interval::unit(unit)?;
        let (count, digits) = decimal(count)?;
        if digits == 0 {
            return one.times_exactly(count);
        }
        // What's left of a year are whole months, and what's left of a month or a day becomes a part of the next smaller unit.
        let split = |count: i128, one: i64| (count * one as i128 / 10i128.pow(digits), count * one as i128 % 10i128.pow(digits));
        let round = |count: i128| {
            let half = 10i128.pow(digits) / 2;
            i64::try_from((count + count.signum() * half) / 10i128.pow(digits)).ok()
        };
        if one.months >= 12 {
            return Some(Interval { months: round(count as i128 * one.months as i128)?, ..Default::default() });
        }
        let (months, rest) = split(count as i128, one.months);
        let (days, rest) = split(count as i128 * one.days as i128 + rest * DAYS_PER_MONTH as i128, 1);
        let micros = round(count as i128 * one.micros as i128 + rest * DAY as i128)?;
        Some(Interval { months: months.try_into().ok()?, days: days.try_into().ok()?, micros })
    }

    /// One of them.
    pub fn unit(name: &str) -> Option<Interval> {
        let (months, days, micros) = match &part_name(name)[..] {
            "millennium" => (12_000, 0, 0),
            "century" => (1200, 0, 0),
            "decade" => (120, 0, 0),
            "year" => (12, 0, 0),
            "quarter" => (3, 0, 0),
            "month" => (1, 0, 0),
            "week" => (0, 7, 0),
            "day" => (0, 1, 0),
            "hour" => (0, 0, HOUR),
            "minute" => (0, 0, MINUTE),
            "second" => (0, 0, SECOND),
            "millisecond" => (0, 0, SECOND / 1000),
            "microsecond" => (0, 0, 1),
            _ => return None,
        };
        Some(Interval { months, days, micros })
    }

    pub fn times_exactly(self, count: i64) -> Option<Interval> {
        Some(Interval { months: self.months.checked_mul(count)?, days: self.days.checked_mul(count)?, micros: self.micros.checked_mul(count)? })
    }

    /// This many times, or divided by it. What's left of a month goes to its days, and what's left of a day to its time, with the same rounding as in PostgreSQL and DuckDB.
    /// The same for values that are only known later is [`intervals::times_real`](super::intervals::times_real).
    pub fn times_real(self, count: f64, divides: bool) -> Option<Interval> {
        let part = |part: i64| if divides { part as f64 / count } else { part as f64 * count };
        // Floats can't have most fractions exactly.
        let rounded = |number: f64| (number * 1e6).round_ties_even() / 1e6;
        let (months, days) = (part(self.months), part(self.days));
        let days_of_month = rounded(months.fract() * DAYS_PER_MONTH as f64);
        let seconds = rounded((days.fract() + days_of_month.fract()) * SECONDS_PER_DAY);
        let more_days = (seconds / SECONDS_PER_DAY).trunc();
        let micros = part(self.micros) + (seconds - more_days * SECONDS_PER_DAY) * 1e6;
        let whole = |number: f64| (number.abs() < 9e18).then_some(number as i64);
        Some(Interval { months: whole(months.trunc())?, days: whole(days.trunc() + more_days + days_of_month.trunc())?, micros: whole(micros.round_ties_even())? })
    }

    pub fn plus(self, other: Interval) -> Option<Interval> {
        Some(Interval { months: self.months.checked_add(other.months)?, days: self.days.checked_add(other.days)?, micros: self.micros.checked_add(other.micros)? })
    }

    /// Whether there are 32 bits for its months and its days, as in PostgreSQL, DuckDB and DataFusion.
    pub fn is_possible(self) -> bool {
        [self.months, self.days].into_iter().all(|count| i32::try_from(count).is_ok())
    }

    /// The length that it's compared by, where a month has 30 days. `None` if it's too long for that.
    pub fn compared(self) -> Option<i64> {
        self.months.checked_mul(DAYS_PER_MONTH)?.checked_add(self.days)?.checked_mul(DAY)?.checked_add(self.micros)
    }

    /// In microseconds. `None` if there are months in it, because these have different lengths.
    pub fn length(self) -> Option<i64> {
        if self.months == 0 { self.days.checked_mul(DAY)?.checked_add(self.micros) } else { None }
    }
}

/// `infinity` and `-infinity`, for a date or a timestamp.
pub fn infinite(text: &[u8], ty: Type) -> Option<i64> {
    let (sign, word) = match text {
        [b'-', word @ ..] => (-1, word),
        [b'+', word @ ..] => (1, word),
        word => (1, word),
    };
    ty.infinity().filter(|_| word.eq_ignore_ascii_case(b"infinity")).map(|infinity| sign * infinity)
}

/// The words of a text, where a unit can also come right after its number, and a number right after the unit before. There can be commas in between.
fn words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = vec![];
    for word in text.split(|char: char| char.is_whitespace() || char == ',').filter(|word| !word.is_empty()) {
        match words.last_mut() {
            // In `1 month - 1 day`, the sign belongs to what comes after it.
            Some(sign) if ["+", "-"].contains(&&sign[..]) && word.starts_with(|char: char| char.is_ascii_digit()) => sign.push_str(word),
            _ => words.push(word.into()),
        }
    }
    let parts = |word: String| word.as_bytes().chunk_by(|a, b| a.is_ascii_alphabetic() == b.is_ascii_alphabetic()).map(|part| String::from_utf8_lossy(part).into_owned()).collect::<Vec<_>>();
    words.into_iter().flat_map(parts).collect()
}

/// A number without its point, and how many digits come after it.
fn decimal(text: &str) -> Option<(i64, u32)> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    // The first one can have a sign.
    let is_known = !fraction.contains(['+', '-']) && !(whole.trim_start_matches(['+', '-']).is_empty() && fraction.is_empty());
    let number = is_known.then(|| format!("{whole}{fraction}").parse().ok())??;
    Some((number, fraction.len() as u32))
}

/// Reads `-10:20:30.5`, where the seconds can be left out. In microseconds.
fn clock(text: &str) -> Option<i64> {
    let (sign, text) = text.strip_prefix('-').map_or((1, text.trim_start_matches('+')), |text| (-1, text));
    let mut parts = text.splitn(3, ':');
    let (hours, minutes, seconds) = (number(parts.next()?, 9)?, number(parts.next()?, 2)?, parts.next().unwrap_or("0"));
    let (seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let (seconds, digits) = (number(seconds, 2)?, fraction.len().min(6));
    number(fraction, 18)?;
    let micros = number(&fraction[..digits], 6)? * 10i64.pow(6 - digits as u32);
    (!text.starts_with(':') && minutes < 60 && seconds < 60).then_some(sign * (hours * HOUR + minutes * MINUTE + seconds * SECOND + micros))
}

/// Other names for some parts of a date or an interval.
const OTHER_NAMES: [(&str, &str); 34] = [
    ("y", "year"),
    ("yr", "year"),
    ("yrs", "year"),
    ("mon", "month"),
    ("mons", "month"),
    ("w", "week"),
    ("d", "day"),
    ("dayofmonth", "day"),
    ("h", "hour"),
    ("hr", "hour"),
    ("hrs", "hour"),
    ("m", "minute"),
    ("min", "minute"),
    ("mins", "minute"),
    ("s", "second"),
    ("sec", "second"),
    ("secs", "second"),
    ("ms", "millisecond"),
    ("msec", "millisecond"),
    ("msecs", "millisecond"),
    ("us", "microsecond"),
    ("usec", "microsecond"),
    ("usecs", "microsecond"),
    ("centuries", "century"),
    ("millennia", "millennium"),
    ("millenia", "millennium"),
    ("millenium", "millennium"),
    ("weekofyear", "week"),
    ("dayofweek", "dow"),
    ("weekday", "dow"),
    ("dayofyear", "doy"),
    ("c", "century"),
    ("dec", "decade"),
    ("decs", "decade"),
];

/// The names of the same part of a date or an interval. Many have a second one for several of them.
pub fn part_name(name: &str) -> String {
    let name = name.to_lowercase();
    let other = OTHER_NAMES.iter().find(|(other, _)| *other == name).map(|(_, part)| *part);
    other.unwrap_or(name.strip_suffix('s').unwrap_or(&name)).into()
}

/// All names that units can have, in lowercase.
pub fn unit_names() -> Vec<String> {
    let units = ["millennium", "century", "decade", "year", "quarter", "month", "week", "day", "hour", "minute", "second", "millisecond", "microsecond"];
    let others = OTHER_NAMES.iter().filter(|(_, part)| units.contains(part)).map(|(other, _)| other.to_string());
    units.iter().flat_map(|unit| [unit.to_string(), format!("{unit}s")]).chain(others).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{parse_text, parse_value, printed};

    #[test]
    fn dates() {
        for (text, expected) in [("1970-01-01", 0), ("1969-12-31", -1), ("2000-02-29", 11_016), ("2013-07-15", 15_901), ("0001-01-01", -719_162), ("01970-1-2", 1), ("10000-01-01", 2_932_897), ("0001-12-31 (BC)", -719_163), ("0001-12-31 BC", -719_163), ("0000-12-31", -719_163)] {
            assert_eq!(date(text), Some(expected), "{text}");
        }
        for text in ["", "1994", "1994-01", "1994-13-01", "1994-00-01", "1994-02-29", "1994-01-32", "1994-01-01-01", "1994-01-01-", "1994-01-01 10:00", "x-01-01", "+194-01-01", "1994-001-01", "0000-01-01 (BC)", "0044-03-15(BC)", "0044-03-15 (AD)", "0043-02-29 (BC)", "5881580-07-11", "9999999-01-01", "9999999-01-01 (BC)", "12345678-01-01"] {
            assert_eq!(date(text), None, "{text}");
        }
    }

    /// Whatever we print can be read again, up to the ends of what there is.
    #[test]
    fn printed_dates() {
        let mut state = 1;
        for ty in [Type::Date, Type::Timestamp, Type::TimestampNs] {
            let limits = ty.limits();
            for round in 0..2000 {
                let number = match round {
                    0 => limits.min,
                    1 => limits.max,
                    _ => (random::next(&mut state) as i64 >> (random::next(&mut state) % 40)).clamp(limits.min, limits.max),
                };
                let text = printed(number, ty);
                assert_eq!(parse_text(text.as_bytes(), ty), Some(number), "{text}");
                assert_eq!(parse_value(text.as_bytes(), ty), Some(number), "{text}");
            }
        }
    }

    #[test]
    fn timestamps() {
        for (text, expected) in [
            ("1970-01-01", 0),
            ("1970-01-01 00:01", MINUTE),
            ("1970-01-02T01:02:03", DAY + HOUR + 2 * MINUTE + 3 * SECOND),
            ("1969-12-31 23:59:59.999999", -1),
            (" 1970-01-01 00:00:00.5 ", SECOND / 2),
            ("1970-01-01 00:00:00.0000019", 1),
            ("10000-01-01 00:00:01", 2_932_897 * DAY + SECOND),
            ("0001-12-31 (BC) 23:00", -719_162 * DAY - HOUR),
        ] {
            assert_eq!(timestamp(text), Some(expected), "{text}");
        }
        for text in ["", "10:00", "1970-01-01 10", "1970-01-01 24:00", "1970-01-01 10:60", "1970-01-01 10:00:60", "1970-01-01 10:00.5", "1970-01-01 10:00:00.", "1970-01-01 10:00:00Z", "1970-01-32 10:00", "1970-01-01 10:00:00.x", "1970-01-01 010:00", "1970-01-01 +1:00", "1970-01-01  10:00", "294247-01-10 04:00:55", "5881580-07-10 00:00"] {
            assert_eq!(timestamp(text), None, "{text}");
        }
    }

    #[test]
    fn nanoseconds() {
        for (text, expected) in [
            ("1970-01-01 00:00:00.0000019", Some(1900)),
            ("1969-12-31 23:59:59.9999999999", Some(-1)),
            ("2262-04-11 23:47:16.854775807", Some(i64::MAX)),
            ("2262-04-11 23:47:16.854775808", None),
            ("1677-09-21 00:12:43.145224192", Some(i64::MIN)),
            ("1677-09-21", None),
        ] {
            assert_eq!(timestamp_ns(text), expected, "{text}");
        }
    }

    #[test]
    fn intervals() {
        let interval = |months, days, micros| Some(Interval { months, days, micros });
        for (text, expected) in [
            ("1 year 2 weeks -3 hours", interval(12, 14, -3 * HOUR)),
            ("1 decade", interval(120, 0, 0)),
            ("1.5 years", interval(18, 0, 0)),
            ("1.55 years", interval(19, 0, 0)),
            ("1.5 months", interval(1, 15, 0)),
            ("-1.05 months", interval(-1, -1, -12 * HOUR)),
            ("1.5 weeks", interval(0, 10, 12 * HOUR)),
            (".5 seconds", interval(0, 0, SECOND / 2)),
            ("1 day 02:03:04.5", interval(0, 1, 2 * HOUR + 3 * MINUTE + 4 * SECOND + SECOND / 2)),
            ("-26:30", interval(0, 0, -26 * HOUR - 30 * MINUTE)),
            ("1h 5min 7us", interval(0, 0, HOUR + 5 * MINUTE + 7)),
            ("90", interval(0, 0, 90 * SECOND)),
            ("1 day 2 hours ago", interval(0, -1, -2 * HOUR)),
            ("00:00:00.1234567", interval(0, 0, 123_456)),
            ("1h30m", interval(0, 0, HOUR + 30 * MINUTE)),
            ("2 days, 3:04:05", interval(0, 2, 3 * HOUR + 4 * MINUTE + 5 * SECOND)),
            ("3 10:20", interval(0, 3, 10 * HOUR + 20 * MINUTE)),
            ("P1Y2M3DT4H5M6.5S", interval(14, 3, 4 * HOUR + 5 * MINUTE + 6 * SECOND + SECOND / 2)),
            (" PT-1.5H ", interval(0, 0, -HOUR - 30 * MINUTE)),
            ("P2W", interval(0, 14, 0)),
            ("P", None), ("PT", None), ("P1", None), ("P1H", None), ("PT1D", None), ("PD", None), ("p1D", None), ("P1DT1HT1H", None),
            ("day", None), ("", None), ("1 day 5x", None), ("1:2:3:4", None), ("10:60", None), ("10:00:60", None), (":10", None), ("1.2.3 days", None), ("1.-5 days", None), ("- days", None), ("ago 1 day", None),
            ("10:00:00.x", None), ("99999999999999999999 days", None), ("9223372036854775807 years", None),
        ] {
            assert_eq!(Interval::new(text, None), expected, "{text}");
        }
        assert_eq!(Interval::new("90", Some(&DateTimeField::Day)), interval(0, 90, 0));
        assert_eq!(Interval::new("-2", Some(&DateTimeField::Years)), interval(-24, 0, 0));
        assert_eq!(Interval::new("5", Some(&DateTimeField::Milliseconds)), interval(0, 0, 5000));
        assert_eq!(Interval::new("1.5", Some(&DateTimeField::Day)), interval(0, 1, 12 * HOUR));
        assert_eq!(Interval::new("x", Some(&DateTimeField::Day)), None);
        let month = interval(1, 0, 0).unwrap();
        assert_eq!((month.times_real(0.5, false), month.times_real(1.05, false), month.times_real(-2.4, false)), (interval(0, 15, 0), interval(1, 1, 12 * HOUR), interval(-2, -12, 0)));
        assert_eq!((month.length(), interval(0, 2, -1).unwrap().length()), (None, Some(2 * DAY - 1)));
    }
}
