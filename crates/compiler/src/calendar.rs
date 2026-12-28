//! Calculating with dates, which are numbers of days since 1970-01-01, and with timestamps, which are numbers of
//! microseconds since then. Generated code does the same with SIMD, in `generate/calendar.rs`.

use crate::{Bounds, Type};

pub const SECOND: i64 = 1_000_000;
pub const MINUTE: i64 = 60 * SECOND;
pub const HOUR: i64 = 60 * MINUTE;
pub const DAY: i64 = 24 * HOUR;

/// A day in the unit of a type. `None` if it's not about days, and also with a time zone, where they don't all have the same length.
pub fn length_of_day(ty: Type) -> Option<i64> {
    match ty {
        Type::Date => Some(1),
        Type::Timestamp => Some(DAY),
        Type::TimestampNs => Some(DAY * 1000),
        _ => None,
    }
}

/// All blocks of 400 years have this many days.
pub const BLOCK: i64 = 146_097;
/// From the start of March of year 0 to 1970-01-01.
pub const START: i64 = 719_468;

/// Further away than any date, and any month.
pub const FAR: i64 = 1 << 40;

/// Something about a date, or in one case about a month, that depends on how long months and years are. Everything else about dates and timestamps is only division.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DateFunction {
    Year,
    /// From 1 to 12.
    Month,
    /// Of the month, from 1 on.
    Day,
    /// From 1 to 366.
    DayOfYear,
    /// The first day of the same year, quarter or month.
    StartOfYear,
    StartOfQuarter,
    StartOfMonth,
    /// The date this many months later. If the month is too short for the day, it becomes the last one.
    AddMonths(i32),
    /// How many months there are between the start of year 0 and that of its month.
    Months,
    /// The other way around: the first day of the month with this number.
    FromMonths,
}

impl DateFunction {
    pub fn apply(self, date: i64) -> i64 {
        if self == DateFunction::FromMonths {
            return days(date.div_euclid(12), date.rem_euclid(12) + 1, 1);
        }
        let (year, month, day) = civil(date);
        match self {
            DateFunction::Year => year,
            DateFunction::Month => month,
            DateFunction::Day => day,
            DateFunction::DayOfYear => date - days(year, 1, 1) + 1,
            DateFunction::StartOfYear => days(year, 1, 1),
            DateFunction::StartOfQuarter => days(year, (month - 1) / 3 * 3 + 1, 1),
            DateFunction::StartOfMonth => days(year, month, 1),
            DateFunction::AddMonths(months) => {
                let month = year * 12 + month - 1 + months as i64;
                let (year, month) = (month.div_euclid(12), month.rem_euclid(12) + 1);
                days(year, month, day.min(days_in(year, month)))
            }
            DateFunction::Months => year * 12 + month - 1,
            DateFunction::FromMonths => unreachable!("that's about a month"),
        }
    }

    pub fn is_date(self) -> bool {
        !matches!(self, DateFunction::Year | DateFunction::Month | DateFunction::Day | DateFunction::DayOfYear | DateFunction::Months)
    }

    /// Whether a later date never has an earlier result.
    pub fn is_growing(self) -> bool {
        !matches!(self, DateFunction::Month | DateFunction::Day | DateFunction::DayOfYear)
    }

    /// The results for dates within these bounds. If nothing is known about them, that's still more than any date can be.
    pub fn bounds(self, dates: Bounds) -> Bounds {
        let dates = Bounds { min: dates.min.clamp(-FAR, FAR), max: dates.max.clamp(-FAR, FAR), ..dates };
        let is_same = |function: DateFunction| function.apply(dates.min) == function.apply(dates.max);
        match self {
            DateFunction::Month if !is_same(DateFunction::Year) => Bounds::new(1, 12),
            DateFunction::Day if !is_same(DateFunction::StartOfMonth) => Bounds::new(1, 31),
            DateFunction::DayOfYear if !is_same(DateFunction::Year) => Bounds::new(1, 366),
            // In all other cases, a later date never has an earlier result.
            _ => Bounds::new(self.apply(dates.min), self.apply(dates.max)),
        }
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        // One day after the other, with the usual rules.
        let (mut year, mut month, mut day) = (-1200, 1, 1);
        for date in days(year, month, day)..days(2800, 1, 1) {
            assert_eq!((civil(date), days(year, month, day)), ((year, month, day), date));
            let is_leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
            let len = [31, 28 + is_leap as i64, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month as usize - 1];
            assert_eq!(days_in(year, month), len);
            (year, month, day) = match (month, day) {
                (12, 31) => (year + 1, 1, 1),
                _ if day == len => (year, month + 1, 1),
                _ => (year, month, day + 1),
            };
        }
        assert_eq!(civil(0), (1970, 1, 1));
        for month in -30_000..30_000_i64 {
            let first = DateFunction::FromMonths.apply(month);
            assert_eq!((civil(first), DateFunction::Months.apply(first)), ((month.div_euclid(12), month.rem_euclid(12) + 1, 1), month));
        }
        for date in [i32::MIN as i64, i32::MAX as i64] {
            let (year, month, day) = civil(date);
            assert_eq!(days(year, month, day), date);
        }
    }

    #[test]
    fn bounds_have_all_results() {
        use DateFunction::*;
        for function in [Year, Month, Day, DayOfYear, StartOfYear, StartOfQuarter, StartOfMonth, AddMonths(1), AddMonths(-13), Months, FromMonths] {
            for min in (10_000..11_000).step_by(7) {
                for len in [0, 1, 27, 31, 400] {
                    let all = (min..=min + len).map(|date| function.apply(date));
                    let Bounds { min, max, .. } = function.bounds(Bounds::new(min, min + len));
                    assert!(all.into_iter().all(|result| (min..=max).contains(&result)), "{function:?}");
                }
            }
        }
    }

    /// All dates have a result within the bounds, also if nothing is known about them.
    #[test]
    fn bounds_of_any_date() {
        use DateFunction::*;
        for function in [Year, Month, Day, DayOfYear, StartOfYear, StartOfQuarter, StartOfMonth, AddMonths(-5), AddMonths(i32::MAX), Months, FromMonths] {
            let Bounds { min, max, .. } = function.bounds(Bounds::ANY);
            for date in [i32::MIN as i64, -1, 0, 19_000, i32::MAX as i64] {
                assert!((min..=max).contains(&function.apply(date)), "{function:?} of {date}");
            }
        }
    }
}
