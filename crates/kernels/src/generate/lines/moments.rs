//! Reads dates and times in plain Rust, also for constants in queries.

use extension::{Type, calendar::{DAY, HOUR, MINUTE, SECOND, days, days_in}};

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
pub fn number(text: &str, most: usize) -> Option<i64> {
    if text.len() <= most && text.bytes().all(|byte| byte.is_ascii_digit()) { text.parse().ok() } else { None }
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

/// `infinity` and `-infinity`, for a date or a timestamp.
pub fn infinite(text: &[u8], ty: Type) -> Option<i64> {
    let (sign, word) = match text {
        [b'-', word @ ..] => (-1, word),
        [b'+', word @ ..] => (1, word),
        word => (1, word),
    };
    ty.infinity().filter(|_| word.eq_ignore_ascii_case(b"infinity")).map(|infinity| sign * infinity)
}
