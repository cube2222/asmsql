//! Dates are numbers of days since 1970-01-01, and timestamps are numbers of microseconds since then, both without leap seconds.

pub const SECOND: i64 = 1_000_000;
pub const MINUTE: i64 = 60 * SECOND;
pub const HOUR: i64 = 60 * MINUTE;
pub const DAY: i64 = 24 * HOUR;

/// All blocks of 400 years have this many days.
pub const BLOCK: i64 = 146_097;
/// From the start of March of year 0 to 1970-01-01.
pub const START: i64 = 719_468;

pub fn days_in(year: i64, month: i64) -> i64 {
    let (next_year, next_month) = if month == 12 { (year + 1, 1) } else { (year, month + 1) };
    days(next_year, next_month, 1) - days(year, month, 1)
}

pub fn days(year: i64, month: i64, day: i64) -> i64 {
    // Years start in March here, so that the day that only some years have is the last one.
    let (year, month) = if month <= 2 { (year - 1, month + 9) } else { (year, month - 3) };
    let (block, year) = (year.div_euclid(400), year.rem_euclid(400));
    block * BLOCK + year * 365 + year / 4 - year / 100 + (153 * month + 2) / 5 + day - 1 - START
}

/// Year, month and day.
pub fn civil(date: i64) -> (i64, i64, i64) {
    let days = date + START;
    let (block, day) = (days.div_euclid(BLOCK), days.rem_euclid(BLOCK));
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    (block * 400 + year + (month <= 2) as i64, month, day)
}
