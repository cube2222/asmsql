//! Functions of dates, for four of them at once. Loops over single rows use this as well, and only look at the first lane.
//!
//! Years start in March here, so that the day that only some of them have is the last one. Then the starts of years and
//! months are close to evenly spaced, and a multiplication and a shift find the right one, without any branches or tables.
//! That's from "Euclidean Affine Functions and Applications to Calendar Algorithms" by Neri and Schneider.

use super::{division::by_constant_lanes, lanes::{Calculator, Lanes}};
use crate::{Arithmetic, Bounds, calendar::{BLOCK, DateFunction, START}};
use backend::{Builder, S4, Val};

/// Dates that are certainly after the first one that we count from, if that's some blocks of 400 years earlier. That's
/// about 370,000 years in both directions, and includes all timestamps.
const USUAL: Bounds = Bounds { min: -(1 << 27), max: 1 << 27, nullable: false };
const EARLIER: i64 = USUAL.max / BLOCK + 1;

const MONTHS_PER_BLOCK: i64 = 12 * 400;

/// The parts of a date. The days and years are counted from some March 1st, at the start of a block of 400 years, so that
/// neither of them is negative.
#[derive(Clone, Copy)]
pub struct Civil {
    days: Val<S4>,
    year: Val<S4>,
    /// From 3 for March to 14 for February.
    month: Val<S4>,
    /// Of the month, from 0 on.
    day: Val<S4>,
    /// How many blocks after year 0 that is.
    blocks: Blocks,
}

#[derive(Clone, Copy)]
enum Blocks {
    Same(i64),
    Each(Val<S4>),
}

/// The results have 32 bits. They have to fit.
pub fn of_dates(calculator: &mut Calculator, function: DateFunction, dates: Lanes, bounds: Bounds) -> Val<S4> {
    if function == DateFunction::FromMonths {
        let months = calculator.narrow(dates);
        return start_of_any_month(calculator.f, months);
    }
    let civil = civil(calculator, dates, bounds);
    let Civil { days, year, month, day, blocks } = civil;
    let f = &mut *calculator.f;
    let one = all(f, 1);
    match function {
        DateFunction::Year => {
            let last = all(f, 12);
            let is_next = f.cmgt_4s(month, last);
            // It's -1 if so.
            let year = f.sub_4s(year, is_next);
            blocks.add(f, year, 400, 0)
        }
        DateFunction::Month => {
            let before = civil.months_before(f);
            f.add_4s(before, one)
        }
        DateFunction::Day => f.add_4s(day, one),
        DateFunction::DayOfYear => {
            let first = civil.first_month(f, 12);
            let start = start_of_earlier_month(f, first);
            let before = f.sub_4s(days, start);
            f.add_4s(before, one)
        }
        DateFunction::StartOfYear | DateFunction::StartOfQuarter => {
            let first = civil.first_month(f, if function == DateFunction::StartOfYear { 12 } else { 3 });
            let start = start_of_earlier_month(f, first);
            blocks.add(f, start, BLOCK, -START)
        }
        DateFunction::StartOfMonth => {
            let start = f.sub_4s(days, day);
            blocks.add(f, start, BLOCK, -START)
        }
        DateFunction::AddMonths(more) => {
            let (more_blocks, more) = ((more as i64).div_euclid(MONTHS_PER_BLOCK), (more as i64).rem_euclid(MONTHS_PER_BLOCK));
            let (months, more) = (civil.months(f), all(f, more));
            let first = f.add_4s(months, more);
            let next = f.add_4s(first, one);
            let (start, end) = (start_of_month(f, first), start_of_month(f, next));
            let (same_day, last) = (f.add_4s(start, day), f.sub_4s(end, one));
            let days = f.smin_4s(same_day, last);
            blocks.add(f, days, BLOCK, more_blocks * BLOCK - START)
        }
        DateFunction::Months => {
            let months = civil.months(f);
            // They are counted from March.
            blocks.add(f, months, MONTHS_PER_BLOCK, 2)
        }
        DateFunction::FromMonths => unreachable!("that's about a month"),
    }
}

/// The first day of a month that is counted from January of year 0, if there's a date for it. In between, this is about days from so many years ago that they don't
/// fit in 32 bits. But they are only added up, so the last 32 bits of the result are still right.
fn start_of_any_month(f: &mut Builder, months: Val<S4>) -> Val<S4> {
    /// More than there are before year 0.
    const BLOCKS: i64 = (1 << 31) / BLOCK + 1;
    let more = all(f, BLOCKS * MONTHS_PER_BLOCK - 2);
    let later = f.add_4s(months, more);
    let start = start_of_month(f, later);
    let less = all(f, BLOCKS * BLOCK + START);
    f.sub_4s(start, less)
}

fn all(f: &mut Builder, number: i64) -> Val<S4> {
    f.constant([number as u32; 4])
}

impl Blocks {
    /// The number after this many blocks with the given size, and with a constant added to it.
    fn add(self, f: &mut Builder, value: Val<S4>, size: i64, constant: i64) -> Val<S4> {
        let (value, constant) = match self {
            Blocks::Same(blocks) => (value, blocks * size + constant),
            Blocks::Each(blocks) => {
                let size = all(f, size);
                let before = f.mul_4s(blocks, size);
                (f.add_4s(value, before), constant)
            }
        };
        if constant == 0 {
            return value;
        }
        let constant = all(f, constant);
        f.add_4s(value, constant)
    }
}

impl Civil {
    /// Since the date that everything is counted from.
    fn months(self, f: &mut Builder) -> Val<S4> {
        let (twelve, march) = (all(f, 12), all(f, 3));
        let before = f.mul_4s(self.year, twelve);
        let months = f.add_4s(before, self.month);
        f.sub_4s(months, march)
    }

    /// How many months there are since January.
    fn months_before(self, f: &mut Builder) -> Val<S4> {
        let (one, twelve) = (all(f, 1), all(f, 12));
        let is_next = f.cmgt_4s(self.month, twelve);
        let less = f.and(is_next, twelve);
        let months = f.sub_4s(self.month, one);
        f.sub_4s(months, less)
    }

    /// The first month of the same year, if it's split into parts with this many months. It can be negative.
    fn first_month(self, f: &mut Builder, size: u32) -> Val<S4> {
        let (months, mut before) = (self.months(f), self.months_before(f));
        if size < 12 {
            let parts = by_constant_lanes(f, before, size);
            let size = all(f, size as i64);
            let earlier = f.mul_4s(parts, size);
            before = f.sub_4s(before, earlier);
        }
        f.sub_4s(months, before)
    }
}

/// Splits dates into their parts.
fn civil(calculator: &mut Calculator, dates: Lanes, bounds: Bounds) -> Civil {
    let is_usual = USUAL.contains(bounds.min as i128) && USUAL.contains(bounds.max as i128);
    let known = is_usual.then(|| calculator.narrow(dates));
    if let Some(civil) = known.and_then(|dates| calculator.known.civil.get(&dates)) {
        return *civil;
    }
    let (days, first, blocks) = if let Some(days) = known {
        (days, EARLIER * BLOCK + START, Blocks::Same(-EARLIER))
    } else {
        let [blocks, days] = [Arithmetic::Floor, Arithmetic::Modulo].map(|op| {
            let lanes = calculator.arithmetic(op, [dates, Lanes::Constant(BLOCK)], [bounds, Bounds::constant(BLOCK)], None, None);
            calculator.narrow(lanes)
        });
        (days, START, Blocks::Each(blocks))
    };
    let f = &mut *calculator.f;
    let first = all(f, first);
    let days = f.add_4s(days, first);

    // First 100 years, and then single ones, both in quarters of a day. The last quarter of each day tells how many are over.
    let (two, three) = (all(f, 2), all(f, 3));
    let quarters = f.ushl_4s(days, two);
    let quarters: Val<S4> = f.orr(quarters, three);
    let centuries = by_constant_lanes(f, quarters, BLOCK as u32);
    let size = all(f, BLOCK);
    let before = f.mul_4s(centuries, size);
    let left = f.sub_4s(quarters, before);
    let left: Val<S4> = f.orr(left, three);
    let years = by_constant_lanes(f, left, 1461);
    let size = all(f, 1461);
    let before = f.mul_4s(years, size);
    let (before, left) = (f.ushr_4s(before, 2), f.ushr_4s(left, 2));
    let day_of_year = f.sub_4s(left, before);
    let hundred = all(f, 100);
    let year = f.mul_4s(centuries, hundred);
    let year = f.add_4s(year, years);

    // The month is in the high half of this, and the low half tells the day. Dividing that by 2141 only takes 32 bits.
    let (slope, start) = (all(f, 2141), all(f, 197_913));
    let line = f.mul_4s(day_of_year, slope);
    let line = f.add_4s(line, start);
    let month = f.ushr_4s(line, 16);
    let low = all(f, 0xffff);
    let low = f.and(line, low);
    let inverse = all(f, 62_690);
    let day = f.mul_4s(low, inverse);
    let day = f.ushr_4s(day, 27);
    let civil = Civil { days, year, month, day, blocks };
    if let Some(dates) = known {
        calculator.known.civil.insert(dates, civil);
    }
    civil
}

/// The first day of a month. Both are counted from the same first of March.
fn start_of_month(f: &mut Builder, months: Val<S4>) -> Val<S4> {
    let year = by_constant_lanes(f, months, 12);
    let twelve = all(f, 12);
    let before = f.mul_4s(year, twelve);
    let month = f.sub_4s(months, before);
    // One more day every 4 years, but not every 100, but every 400.
    let days = all(f, 365);
    let days = f.mul_4s(year, days);
    let more = f.ushr_4s(year, 2);
    let days = f.add_4s(days, more);
    let centuries = by_constant_lanes(f, year, 100);
    let days = f.sub_4s(days, centuries);
    let more = f.ushr_4s(centuries, 2);
    let days = f.add_4s(days, more);
    let (slope, start) = (all(f, 979), all(f, 18));
    let line = f.mul_4s(month, slope);
    let line = f.add_4s(line, start);
    let before = f.ushr_4s(line, 5);
    f.add_4s(days, before)
}

/// The same for a month that can be up to a year before that date. So this looks at the one that is a block later.
fn start_of_earlier_month(f: &mut Builder, months: Val<S4>) -> Val<S4> {
    let (more_months, more_days) = (all(f, MONTHS_PER_BLOCK), all(f, BLOCK));
    let later = f.add_4s(months, more_months);
    let start = start_of_month(f, later);
    f.sub_4s(start, more_days)
}

#[cfg(test)]
mod tests {
    use super::{super::lanes::Known, *};
    use DateFunction::{FromMonths, Months};
    use backend::{Kernel, P, Pool};

    /// Calculates four results at a time.
    fn kernel(function: DateFunction, bounds: Bounds) -> Kernel {
        let mut f = Builder::new();
        let (dates, results) = (f.parameter::<P>(), f.parameter::<P>());
        let lanes = f.ldr_q(dates, 0).cast();
        let result = of_dates(&mut Calculator { f: &mut f, known: &mut Known::default(), zeros: None }, function, Lanes::Narrow(lanes), bounds);
        f.str_q(result.cast::<backend::Q>(), results, 0);
        let done = f.mov_x_imm(0);
        f.ret(done);
        Kernel::new(&f.finish().allocate(Pool::ALL))
    }

    #[test]
    fn all_dates() {
        use DateFunction::*;
        // Some years around 0 and around now, and everything else in larger steps.
        let near = (-800_000..200_000).chain(USUAL.min..USUAL.min + 200_000).chain(USUAL.max - 200_000..=USUAL.max);
        let usual: Vec<i64> = near.chain((USUAL.min..USUAL.max).step_by(1009)).collect();
        let limits = crate::Type::Date.limits();
        let ends = (limits.min..limits.min + 200_000).chain(limits.max - 200_000..=limits.max);
        let any: Vec<i64> = ends.chain((limits.min..limits.max).step_by(16_381)).collect();
        for function in [Year, Month, Day, DayOfYear, StartOfYear, StartOfQuarter, StartOfMonth, AddMonths(0), AddMonths(1), AddMonths(-13), AddMonths(100_000), Months] {
            for (dates, bounds) in [(&usual, USUAL), (&usual, limits), (&any, limits)] {
                let kernel = kernel(function, bounds);
                for dates in dates.as_chunks::<4>().0 {
                    let (input, mut results) = (dates.map(|date| date as i32), [0i32; 4]);
                    unsafe { kernel.function::<unsafe extern "C" fn(*const i32, *mut i32) -> u64>()(input.as_ptr(), results.as_mut_ptr()) };
                    let expected = dates.map(|date| function.apply(date));
                    // Not all results exist.
                    let matters = |result: i64| limits.contains(result as i128);
                    let is_same = |(result, expected): (i32, i64)| result as i64 == expected || !matters(expected);
                    assert!(results.into_iter().zip(expected).all(is_same), "{function:?} of {dates:?} is {results:?} instead of {expected:?}");
                }
            }
        }
    }

    #[test]
    fn all_months() {
        let limits = crate::Type::Date.limits();
        // Only those whose first day is a date.
        let months = Bounds::new(Months.apply(limits.min) + 1, Months.apply(limits.max));
        let near = (months.min..months.min + 100_000).chain(-100_000..100_000).chain(months.max - 100_000..=months.max);
        let all: Vec<i64> = near.chain((months.min..months.max).step_by(101)).collect();
        let kernel = kernel(FromMonths, months);
        for months in all.as_chunks::<4>().0 {
            let (input, mut results) = (months.map(|month| month as i32), [0i32; 4]);
            unsafe { kernel.function::<unsafe extern "C" fn(*const i32, *mut i32) -> u64>()(input.as_ptr(), results.as_mut_ptr()) };
            assert_eq!(results.map(i64::from), months.map(|month| FromMonths.apply(month)), "{months:?}");
        }
    }
}
