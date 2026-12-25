//! Dates, timestamps and intervals in constants.

use crate::calendar::{DAY, DateFunction, HOUR, MINUTE, SECOND, days, days_in};
use sqlparser::ast::DateTimeField;

/// Reads `1994-01-31`. The month and the day can also have a single digit.
pub fn date(text: &str) -> Option<i64> {
    let mut parts = text.trim().split('-').zip([4, 2, 2, 0]).map(|(part, most)| number(part, most));
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    let exists = parts.next().is_none() && (1..=12).contains(&month) && (1..=days_in(year, month)).contains(&day);
    exists.then(|| days(year, month, day))
}

/// One with at most this many digits, and nothing else.
fn number(text: &str, most: usize) -> Option<i64> {
    if text.len() <= most && text.bytes().all(|byte| byte.is_ascii_digit()) { text.parse().ok() } else { None }
}

/// In microseconds. More than 6 digits after the point are cut off.
pub fn timestamp(text: &str) -> Option<i64> {
    let (seconds, nanos) = moment(text)?;
    Some(seconds * SECOND + nanos / 1000)
}

/// In nanoseconds. More than 9 digits after the point are cut off. `None` as well if it's too far away.
pub fn timestamp_ns(text: &str) -> Option<i64> {
    let (seconds, nanos) = moment(text)?;
    i64::try_from(seconds as i128 * SECOND as i128 * 1000 + nanos as i128).ok()
}

/// Reads `1994-01-31 10:20:30.5`, also with a `T` in between. The seconds, and all of the time, can be left out. Returns the
/// number of seconds, and the nanoseconds after that.
fn moment(text: &str) -> Option<(i64, i64)> {
    let text = text.trim();
    let Some((date, time)) = text.split_once([' ', 'T']) else { return Some((self::date(text)? * DAY / SECOND, 0)) };
    let (time, fraction) = time.split_once('.').map_or((time, None), |(time, fraction)| (time, Some(fraction)));
    let mut parts = time.split(':').map(|part| number(part, 2));
    let (hour, minute, second) = (parts.next()??, parts.next()??, parts.next());
    let exists = parts.next().is_none() && hour < 24 && minute < 60 && (second.is_some() || fraction.is_none());
    let second = second.unwrap_or(Some(0))?;
    let fraction = fraction.unwrap_or("0");
    let is_number = !fraction.is_empty() && fraction.bytes().all(|byte| byte.is_ascii_digit());
    let nanos = fraction.bytes().chain([b'0'; 9]).take(9).fold(0, |number, digit| number * 10 + digit as i64 - b'0' as i64);
    let time = hour * HOUR + minute * MINUTE + second * SECOND;
    (exists && second < 60 && is_number).then_some(((self::date(date)? * DAY + time) / SECOND, nanos))
}

/// The parts of an interval. They are added in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Interval {
    pub months: i64,
    pub days: i64,
    pub micros: i64,
}

impl Interval {
    /// Such as `3` and `MONTH`, or `1 year 2 days` without a unit.
    pub fn new(text: &str, unit: Option<&DateTimeField>) -> Option<Interval> {
        if let Some(unit) = unit {
            return Interval::times(text.trim().parse().ok()?, &unit.to_string());
        }
        let words: Vec<&str> = text.split_whitespace().collect();
        let mut sum = (!words.is_empty() && words.len().is_multiple_of(2)).then_some(Interval::default())?;
        for pair in words.chunks(2) {
            let Interval { months, days, micros } = Interval::times(pair[0].parse().ok()?, pair[1])?;
            sum = Interval { months: sum.months + months, days: sum.days + days, micros: sum.micros + micros };
        }
        Some(sum)
    }

    fn times(count: i32, unit: &str) -> Option<Interval> {
        let count = count as i64;
        let (months, days, micros) = match unit.to_lowercase().trim_end_matches('s') {
            "year" => (12, 0, 0),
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
        Some(Interval { months: count * months, days: count * days, micros: count * micros })
    }

    pub fn negated(self) -> Interval {
        Interval { months: -self.months, days: -self.days, micros: -self.micros }
    }

    /// The function that adds the months. `None` if there are too many.
    pub fn add_months(self) -> Option<DateFunction> {
        self.months.try_into().ok().map(DateFunction::AddMonths)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        for (text, expected) in [("1970-01-01", 0), ("1969-12-31", -1), ("2000-02-29", 11_016), ("2013-07-15", 15_901), ("0001-01-01", -719_162)] {
            assert_eq!(date(text), Some(expected), "{text}");
        }
        for text in ["", "1994", "1994-01", "1994-13-01", "1994-00-01", "1994-02-29", "1994-01-32", "1994-01-01-01", "1994-01-01-", "1994-01-01 10:00", "x-01-01", "+194-01-01", "1994-001-01", "01994-01-01"] {
            assert_eq!(date(text), None, "{text}");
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
        ] {
            assert_eq!(timestamp(text), Some(expected), "{text}");
        }
        for text in ["", "10:00", "1970-01-01 10", "1970-01-01 24:00", "1970-01-01 10:60", "1970-01-01 10:00:60", "1970-01-01 10:00.5", "1970-01-01 10:00:00.", "1970-01-01 10:00:00Z", "1970-01-32 10:00", "1970-01-01 10:00:00.x", "1970-01-01 010:00", "1970-01-01 +1:00"] {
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
        let add = |start: &str, months: i64| Interval { months, ..Default::default() }.add_months().unwrap().apply(date(start).unwrap());
        assert_eq!(add("1994-01-01", 12), date("1995-01-01").unwrap());
        assert_eq!(add("1994-01-31", 1), date("1994-02-28").unwrap());
        assert_eq!(add("1994-03-31", -1), date("1994-02-28").unwrap());
        assert_eq!(add("1996-02-29", -12), date("1995-02-28").unwrap());
        let interval = |months, days, micros| Some(Interval { months, days, micros });
        assert_eq!(Interval::new("90", Some(&DateTimeField::Day)), interval(0, 90, 0));
        assert_eq!(Interval::new("-2", Some(&DateTimeField::Years)), interval(-24, 0, 0));
        assert_eq!(Interval::new("1 year 2 weeks -3 hours", None), interval(12, 14, -3 * HOUR));
        assert_eq!(Interval::new("5", Some(&DateTimeField::Milliseconds)), interval(0, 0, 5000));
        for (text, unit) in [("1", Some(DateTimeField::Century)), ("1 decade", None), ("day", None), ("", None), ("1.5", Some(DateTimeField::Day))] {
            assert_eq!(Interval::new(text, unit.as_ref()), None, "{text}");
        }
    }
}
