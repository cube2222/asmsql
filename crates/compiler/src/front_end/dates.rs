//! Dates and intervals in constants. A date is the number of days since 1970-01-01.

use sqlparser::ast::DateTimeField;

/// Reads `1994-01-31`.
pub fn parse(text: &str) -> Option<i64> {
    let mut parts = text.trim().split('-').map(|part| part.parse::<u32>().ok().map(i64::from));
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    let exists = parts.next().is_none() && year <= 9999 && (1..=12).contains(&month) && (1..=days_in(year, month)).contains(&day);
    exists.then(|| days(year, month, day))
}

/// Adds months, and then days. If the month is too short for the day, it becomes the last one.
pub fn add(date: i64, months: i64, more_days: i64) -> i64 {
    let (year, month, day) = civil(date);
    let month = year * 12 + month - 1 + months;
    let (year, month) = (month.div_euclid(12), month.rem_euclid(12) + 1);
    days(year, month, day.min(days_in(year, month))) + more_days
}

/// The months and days of an interval such as `3` and `MONTH`, or `1 year 2 days` without a unit.
pub fn interval(text: &str, unit: Option<&DateTimeField>) -> Option<(i64, i64)> {
    if let Some(unit) = unit {
        return times(text.trim().parse().ok()?, &unit.to_string());
    }
    let words: Vec<&str> = text.split_whitespace().collect();
    let mut sum = (!words.is_empty() && words.len().is_multiple_of(2)).then_some((0, 0))?;
    for pair in words.chunks(2) {
        let (months, days) = times(pair[0].parse().ok()?, pair[1])?;
        sum = (sum.0 + months, sum.1 + days);
    }
    Some(sum)
}

fn times(count: i32, unit: &str) -> Option<(i64, i64)> {
    let count = count as i64;
    match unit.to_lowercase().trim_end_matches('s') {
        "year" => Some((count * 12, 0)),
        "month" => Some((count, 0)),
        "week" => Some((0, count * 7)),
        "day" => Some((0, count)),
        _ => None,
    }
}

fn days_in(year: i64, month: i64) -> i64 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    days(next_year, next_month, 1) - days(year, month, 1)
}

/// All blocks of 400 years have this many days.
const BLOCK: i64 = 146_097;
/// From the start of March of year 0 to 1970-01-01.
const START: i64 = 719_468;

fn days(year: i64, month: i64, day: i64) -> i64 {
    // Years start in March here, so that the day that only some years have is the last one.
    let (year, month) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let (block, year) = (year.div_euclid(400), year.rem_euclid(400));
    block * BLOCK + year * 365 + year / 4 - year / 100 + (153 * month + 2) / 5 + day - 1 - START
}

/// Year, month and day.
fn civil(date: i64) -> (i64, i64, i64) {
    // Years have 365 or 366 days, so this is at most a few of them too late.
    let mut year = 1970 + date / if date > 0 { 365 } else { 366 };
    while days(year, 1, 1) > date {
        year -= 1;
    }
    let mut month = 12;
    while days(year, month, 1) > date {
        month -= 1;
    }
    (year, month, date - days(year, month, 1) + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        for (text, date) in [("1970-01-01", 0), ("1969-12-31", -1), ("2000-02-29", 11_016), ("2013-07-15", 15_901), ("0001-01-01", -719_162)] {
            assert_eq!(parse(text), Some(date), "{text}");
        }
        for text in ["", "1994", "1994-01", "1994-13-01", "1994-00-01", "1994-02-29", "1994-01-32", "1994-01-01-01", "1994-01-01 10:00", "x-01-01"] {
            assert_eq!(parse(text), None, "{text}");
        }
        for date in (-800_000..1_000_000).step_by(17) {
            let (year, month, day) = civil(date);
            assert_eq!(days(year, month, day), date);
            assert!((1..=12).contains(&month) && (1..=days_in(year, month)).contains(&day));
        }
    }

    #[test]
    fn intervals() {
        let date = |text| parse(text).unwrap();
        assert_eq!(add(date("1994-01-01"), 12, 0), date("1995-01-01"));
        assert_eq!(add(date("1994-01-31"), 1, 0), date("1994-02-28"));
        assert_eq!(add(date("1994-03-31"), -1, -1), date("1994-02-27"));
        assert_eq!(add(date("1996-02-29"), -12, 0), date("1995-02-28"));
        assert_eq!(interval("90", Some(&DateTimeField::Day)), Some((0, 90)));
        assert_eq!(interval("-2", Some(&DateTimeField::Years)), Some((-24, 0)));
        assert_eq!(interval("1 year 2 weeks", None), Some((12, 14)));
        for (text, unit) in [("1", Some(DateTimeField::Hour)), ("1 hour", None), ("day", None), ("", None), ("1.5", Some(DateTimeField::Day))] {
            assert_eq!(interval(text, unit.as_ref()), None, "{text}");
        }
    }
}
