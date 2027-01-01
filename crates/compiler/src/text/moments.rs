//! Reads dates and timestamps in a format that's known while planning, such as `%d.%m.%Y`.
//!
//! The kernel is made for exactly this format. First, it assumes that all numbers have all of their digits, so that everything is at a fixed place, and vectors can check and read
//! all of it at once. If that's wrong, it goes through the text again, one part after the other. After that happened, it doesn't even try the first way for some texts. What's
//! rare, such as several spaces instead of one, and all errors are left to the simple version in Rust:
//!
//! ```text
//! 05.03.2024  →  digits at 0, 1, 3, 4 and 6 to 9, points at 2 and 5, and the end at 10
//! 5.3.2024    →  5 and a point, then 3 and a point, then 2024
//! ```

use super::{
    TextWork,
    parse::{InTexts, MOST_SHOWN, no_result},
};
use crate::{Type, Zone, calendar::{DAY, HOUR, MINUTE, SECOND, days, days_in}};
use backend::{B16, BitRange, Builder, Cond, D2, Function, P, Val, Var, X};
use kernels::generate::{lines::{OfValues, Source, dates::{days_of, pairs, utc}, nibbles}, zones::memory_of};
use std::{array::from_fn, collections::VecDeque, ops::Range, sync::LazyLock};

pub const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
pub const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// What comes next in a text.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Part {
    /// Exactly this text, which has no spaces.
    Text(Box<[u8]>),
    /// At least one space.
    Spaces,
    /// This character, or any other one that's neither a letter nor a digit.
    Separator(u8),
    /// Up to this many digits.
    Number(Unit, u8),
    /// Up to this many digits after a point, so 5 is half a second.
    Fraction(u8),
    /// Their names in English, with any case. If they are short, only the first three letters.
    Month { is_short: bool },
    Weekday { is_short: bool },
    /// `AM` or `PM`, with any case.
    HalfOfDay,
    /// How far it is ahead of UTC, such as `+02`, `+02:00`, `+0200` or `Z`.
    Offset,
    /// The name of a time zone.
    Zone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Unit {
    Year,
    /// Its last two digits.
    ShortYear,
    IsoYear,
    Month,
    Day,
    DayOfYear,
    /// From 0 for Sunday to 6, or from 1 for Monday to 7.
    Weekday,
    IsoWeekday,
    /// Counted from the first Sunday or Monday of the year.
    SundayWeek,
    MondayWeek,
    IsoWeek,
    Hour,
    /// From 1 to 12.
    HalfHour,
    Minute,
    Second,
}

/// A format, and what becomes of a text that has it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MomentFormat {
    parts: Vec<Part>,
    pub ty: Type,
    /// The year if the format has none. Months and days start with 1.
    default_year: i64,
    /// From this one on, two digits are a year of the last century.
    first_short_year: i64,
    /// As it was written, for errors.
    shown: String,
    /// The error for an empty text, which is common.
    empty: Vec<u8>,
}

/// Everything that was in a text.
#[derive(Default)]
struct Found {
    year: Option<i64>,
    month: Option<i64>,
    day: Option<i64>,
    day_of_year: Option<i64>,
    iso_year: Option<i64>,
    iso_week: Option<i64>,
    sunday_week: Option<i64>,
    monday_week: Option<i64>,
    /// From 0 for Monday to 6.
    weekday: Option<i64>,
    hour: i64,
    is_pm: Option<bool>,
    minute: i64,
    second: i64,
    nanos: i64,
    /// In microseconds.
    ahead: Option<i64>,
    zone: Option<Zone>,
}

/// With more bytes than this, the kernel could read too far after the end of a text.
const LONGEST: usize = 40;

/// Whatever comes after a number: the number, and the rest.
fn number(text: &[u8], most: u8) -> Option<(i64, &[u8])> {
    let count = text.iter().take(most as usize).take_while(|byte| byte.is_ascii_digit()).count();
    let (digits, rest) = text.split_at(count);
    (count > 0).then(|| (digits.iter().fold(0, |number, digit| number * 10 + (digit - b'0') as i64), rest))
}

/// The number of the word at the start, and the rest.
fn word<'a>(text: &'a [u8], words: &[&str], is_short: bool) -> Option<(i64, &'a [u8])> {
    words.iter().enumerate().find_map(|(number, word)| {
        let word = &word.as_bytes()[..if is_short { 3 } else { word.len() }];
        let (start, rest) = text.split_at_checked(word.len())?;
        start.eq_ignore_ascii_case(word).then_some((number as i64, rest))
    })
}

/// How far ahead of UTC a text says that it is, and the rest.
fn offset(text: &[u8]) -> Option<(i64, &[u8])> {
    let (sign, mut rest) = text.split_first()?;
    if *sign == b'Z' {
        return Some((0, rest));
    }
    let two_digits = |text: &[u8]| if let [a @ b'0'..=b'9', b @ b'0'..=b'9', ..] = text { Some(((a - b'0') * 10 + b - b'0') as i64) } else { None };
    let hours = two_digits(rest).filter(|hours| *hours < 24)?;
    rest = &rest[2..];
    let mut ahead = hours * HOUR;
    for unit in [MINUTE, SECOND] {
        let after = rest.strip_prefix(b":").unwrap_or(rest);
        let Some(more) = two_digits(after) else { break };
        ahead += (more < 60).then_some(more * unit)?;
        rest = &after[2..];
    }
    match sign {
        b'+' => Some((ahead, rest)),
        b'-' => Some((-ahead, rest)),
        _ => None,
    }
}

impl MomentFormat {
    /// Spaces around a text never matter.
    pub fn new(mut parts: Vec<Part>, ty: Type, default_year: i64, first_short_year: i64, shown: &str) -> MomentFormat {
        while parts.last() == Some(&Part::Spaces) {
            parts.pop();
        }
        let start = parts.iter().take_while(|part| **part == Part::Spaces).count();
        parts.drain(..start);
        let empty = no_result(&format!("an empty string doesn't have the format `{shown}`"));
        MomentFormat { parts, ty, default_year, first_short_year, shown: shown.into(), empty }
    }

    /// The simple version. `None` if the text doesn't have the format, or if there's no such date or time.
    pub fn read(&self, text: &[u8]) -> Option<i64> {
        let (mut rest, mut found) = (text.trim_ascii(), Found::default());
        for part in &self.parts {
            rest = self.read_part(part, rest, &mut found)?;
        }
        if rest.is_empty() { self.moment(&found) } else { None }
    }

    fn read_part<'a>(&self, part: &Part, text: &'a [u8], found: &mut Found) -> Option<&'a [u8]> {
        match part {
            Part::Text(other) => text.strip_prefix(&**other),
            Part::Spaces => {
                let rest = text.trim_ascii_start();
                (rest.len() < text.len()).then_some(rest)
            }
            Part::Separator(_) => text.split_first().filter(|(first, _)| !first.is_ascii_alphanumeric()).map(|(_, rest)| rest),
            Part::Number(unit, most) => {
                let (number, rest) = number(text, *most)?;
                let is_in = |range: Range<i64>| range.contains(&number).then_some(number);
                match unit {
                    Unit::Year => found.year = Some(number),
                    Unit::ShortYear => found.year = Some(number + if number < self.first_short_year { 2000 } else { 1900 }),
                    Unit::IsoYear => found.iso_year = Some(number),
                    Unit::Month => found.month = Some(is_in(1..13)?),
                    Unit::Day => found.day = Some(is_in(1..32)?),
                    Unit::DayOfYear => found.day_of_year = Some(is_in(1..367)?),
                    Unit::Weekday => found.weekday = Some((is_in(0..7)? + 6) % 7),
                    Unit::IsoWeekday => found.weekday = Some(is_in(1..8)? - 1),
                    Unit::SundayWeek => found.sunday_week = Some(is_in(0..54)?),
                    Unit::MondayWeek => found.monday_week = Some(is_in(0..54)?),
                    Unit::IsoWeek => found.iso_week = Some(is_in(1..54)?),
                    Unit::Hour => found.hour = is_in(0..24)?,
                    Unit::HalfHour => found.hour = is_in(1..13)?,
                    Unit::Minute => found.minute = is_in(0..60)?,
                    Unit::Second => found.second = is_in(0..60)?,
                }
                Some(rest)
            }
            Part::Fraction(most) => {
                let (digits, rest) = number(text, *most)?;
                found.nanos = digits * 10i64.pow(9 - (text.len() - rest.len()) as u32);
                Some(rest)
            }
            Part::Month { is_short } => {
                let (number, rest) = word(text, &MONTHS, *is_short)?;
                found.month = Some(number + 1);
                Some(rest)
            }
            Part::Weekday { is_short } => {
                let (number, rest) = word(text, &WEEKDAYS, *is_short)?;
                found.weekday = Some((number + 6) % 7);
                Some(rest)
            }
            Part::HalfOfDay => {
                let (half, rest) = word(text, &["AM", "PM"], false)?;
                found.is_pm = Some(half == 1);
                Some(rest)
            }
            Part::Offset => {
                let (ahead, rest) = offset(text)?;
                found.ahead = Some(ahead);
                Some(rest)
            }
            Part::Zone => {
                let end = text.iter().position(|byte| !byte.is_ascii_alphanumeric() && !b"_/+-:".contains(byte)).unwrap_or(text.len());
                let (name, rest) = text.split_at(end);
                found.zone = Some(Zone::named(str::from_utf8(name).ok()?).ok()?);
                Some(rest)
            }
        }
    }

    fn moment(&self, found: &Found) -> Option<i64> {
        let date = self.date(found)?;
        if self.ty == Type::Date {
            return Some(date);
        }
        let hour = match found.is_pm {
            Some(is_pm) if found.hour <= 12 => found.hour % 12 + if is_pm { 12 } else { 0 },
            Some(_) => return None,
            None => found.hour,
        };
        let local = date * DAY + hour * HOUR + found.minute * MINUTE + found.second * SECOND + found.nanos / 1000;
        // Without anything about a time zone, it's a local time in the one of the type.
        let zone = found.zone.or(self.ty.zone());
        let ahead = found.ahead.or(zone.map(|zone| zone.offset(local, true))).unwrap_or(0);
        let micros = local - ahead;
        if self.ty.has_nanos() { i64::try_from(micros as i128 * 1000 + found.nanos as i128 % 1000).ok() } else { Some(micros) }
    }

    fn date(&self, found: &Found) -> Option<i64> {
        // 1970 began on a Thursday.
        let after_monday = |date: i64| (date + 3).rem_euclid(7);
        let year = found.year.unwrap_or(self.default_year);
        let (month, day) = (found.month.unwrap_or(1), found.day.unwrap_or(1));
        if found.iso_year.is_some() || found.iso_week.is_some() {
            let year = found.iso_year.unwrap_or(year);
            // The first week is the one with January 4th.
            let first = days(year, 1, 4);
            let monday = first - after_monday(first) + (found.iso_week.unwrap_or(1) - 1) * 7;
            // The last week still has a Thursday of the year.
            return (monday + 3 < days(year + 1, 1, 1)).then_some(monday + found.weekday.unwrap_or(0));
        }
        let first = days(year, 1, 1);
        if let Some(week) = found.sunday_week {
            let first_sunday = first + 6 - after_monday(first);
            return Some(first_sunday + (week - 1) * 7 + (found.weekday.unwrap_or(6) + 1) % 7);
        }
        if let Some(week) = found.monday_week {
            let first_monday = first + (7 - after_monday(first)) % 7;
            return Some(first_monday + (week - 1) * 7 + found.weekday.unwrap_or(0));
        }
        match found.day_of_year {
            Some(day) => (first + day <= days(year + 1, 1, 1)).then_some(first + day - 1),
            None => (day <= days_in(year, month)).then(|| days(year, month, day)),
        }
    }

    /// The error for a text that doesn't have this format.
    pub fn error(&self, text: &[u8]) -> Vec<u8> {
        if text.is_empty() {
            return self.empty.clone();
        }
        let more = if text.len() > MOST_SHOWN { "..." } else { "" };
        let shown = String::from_utf8_lossy(&text[..text.len().min(MOST_SHOWN)]);
        no_result(&format!("'{shown}{more}' doesn't have the format `{}`, or there's no such date or time. `try_strptime` would return null instead", self.shown))
    }

    /// The most bytes that such an error has, without those of the text.
    pub fn around(&self) -> usize {
        self.shown.len() + 160
    }

    /// The memory that the kernel reads.
    pub fn memory(&self) -> Vec<Range<usize>> {
        let empty = self.empty.as_ptr_range();
        let of_zone = self.ty.zone().map_or(vec![], memory_of);
        [vec![kernels::generate::lines::dates::memory(), empty.start as usize..empty.end as usize], Names::memory(), of_zone].concat()
    }

    /// Whether the kernel can do more than leaving everything to the simple version.
    pub fn has_kernel(&self) -> bool {
        let is_known = |part: &Part| match part {
            Part::Number(unit, _) => matches!(unit, Unit::Year | Unit::ShortYear | Unit::Month | Unit::Day | Unit::DayOfYear | Unit::Hour | Unit::HalfHour | Unit::Minute | Unit::Second),
            Part::Zone => false,
            _ => true,
        };
        let has = |unit: Unit| self.parts.iter().any(|part| matches!(part, Part::Number(other, _) if *other == unit));
        let has_year = has(Unit::Year) || has(Unit::ShortYear) || self.default_year > 0;
        self.parts.iter().all(is_known) && self.parts.iter().map(Part::longest).sum::<usize>() <= LONGEST && has_year
    }

    /// See [`TextFn`](super::TextFn).
    pub fn kernel(&self) -> Function {
        if !self.has_kernel() {
            let mut f = Builder::new();
            let (_, left, _, _) = (f.parameter::<P>(), f.parameter::<X>(), f.parameter::<P>(), f.parameter::<P>());
            f.ret(left);
            return f.finish();
        }
        // After a text that didn't have all digits, some others aren't tried like that. If the next try fails, too, it's twice as many.
        const MOST_SKIPPED: u64 = 128;
        let (mut texts, at, [skipped, step, next_try]) = InTexts::with_state([0, 1, 0]);
        texts.empty[1] = self.empty.as_ptr() as u64;
        let left = texts.left();
        let f = texts.f();
        let (at, again, one_by_one) = (f.variable(at), f.label(), f.label());
        f.branch_not_zero(skipped, one_by_one);
        let unusual = texts.set_unusual(again);
        self.emit(&mut texts, at.fixed(), true);
        texts.set_unusual(unusual);

        let f = texts.f();
        f.place(again);
        let (one, most) = (f.constant::<X>(1), f.constant::<X>(MOST_SKIPPED));
        let twice = f.lsl_x(step, 1);
        let twice = f.select_x(twice, Cond::Below, most, twice, most);
        let after = f.select_x(left, Cond::Eq, next_try, twice, one);
        f.set(step, after);
        f.set(skipped, after);
        let after = f.sub_x(left, after);
        f.set(next_try, after);
        f.place(one_by_one);
        let fewer = f.sub_x_imm(skipped, 1);
        f.set(skipped, fewer);
        self.emit(&mut texts, at.fixed(), false);
        texts.into_function()
    }

    /// Reads a single text. If all numbers `have_most` digits, the parts after them are at a known place.
    fn emit(&self, texts: &mut InTexts, at: Val<P>, have_most: bool) {
        let end = texts.end();
        let mut c = Reader { f: texts.f(), at, offset: 0, end, checks: vec![], ahead: Ahead::Numbers(VecDeque::new()) };
        if have_most {
            c.read_ahead(&self.parts);
        } else {
            c.find_digits(self.parts.iter().map(Part::longest).sum());
        }
        let (mut year, mut month, mut day, mut day_of_year) = (None, None, None, None);
        let (mut hour, mut minute, mut second, mut fraction, mut is_pm, mut ahead) = (None, None, None, None, None, None);
        for (i, part) in self.parts.iter().enumerate() {
            match part {
                Part::Text(text) => c.text(text),
                Part::Spaces => c.text(b" "),
                Part::Separator(byte) => c.text(&[*byte]),
                Part::Number(Unit::Year, _) => year = Some(c.year()),
                Part::Number(Unit::ShortYear, _) => {
                    let short = c.two_digits();
                    let [new, old] = [20, 19].map(|century| c.f.constant::<X>(century));
                    let first = c.f.constant::<X>(self.first_short_year as u64);
                    year = Some([c.f.select_x(short, Cond::Below, first, new, old), short]);
                }
                Part::Number(Unit::DayOfYear, _) => {
                    let number = c.digits(3);
                    // The last day of a longer year is left to others.
                    c.check_between(number, 1, 365);
                    day_of_year = Some(number);
                }
                Part::Number(unit, _) => {
                    let number = c.two_digits();
                    match unit {
                        Unit::Month => month = Some(number),
                        Unit::Day => day = Some(number),
                        Unit::Hour | Unit::HalfHour => {
                            c.check_between(number, (*unit == Unit::HalfHour) as usize, if *unit == Unit::HalfHour { 12 } else { 23 });
                            hour = Some(number);
                        }
                        _ => {
                            c.check_between(number, 0, 59);
                            *(if *unit == Unit::Minute { &mut minute } else { &mut second }) = Some(number);
                        }
                    }
                }
                Part::Fraction(most) => fraction = Some((c.fraction(*most as usize), *most)),
                Part::Month { is_short } => month = Some(c.name(&NAMES.months, *is_short)),
                Part::Weekday { is_short } => _ = c.name(&NAMES.weekdays, *is_short),
                Part::HalfOfDay => is_pm = Some(c.half_of_day()),
                Part::Offset => ahead = Some(c.offset()),
                Part::Zone => unreachable!("there's no kernel for these"),
            }
            if have_most && part.expected().is_none() {
                c.read_ahead(&self.parts[i + 1..]);
            }
        }
        c.check_end();
        if let (Some(_), Some(hour)) = (is_pm, hour) {
            c.check_between(hour, 0, 12);
        }
        let Reader { f, mut checks, .. } = c;
        let one = f.constant::<X>(1);
        let [century, year] = year.unwrap_or_else(|| [self.default_year / 100, self.default_year % 100].map(|part| f.constant::<X>(part as u64)));
        let (month, day) = if day_of_year.is_some() { (one, one) } else { (month.unwrap_or(one), day.unwrap_or(one)) };
        let (mut date, exists) = days_of(f, [century, year, month, day]);
        checks.push(exists);
        if let Some(day) = day_of_year {
            let after = f.sub_x_imm(day, 1);
            date = f.add_x(date, after);
        }
        let value = if self.ty == Type::Date { date } else {
            let constant = |f: &mut Builder, number: i64| f.constant::<X>(number as u64);
            let zero = constant(f, 0);
            let hour = hour.map(|hour| match is_pm {
                Some(is_pm) => {
                    // 12 is the first one of each half.
                    let twelve = constant(f, 12);
                    let hour = f.select_x(hour, Cond::Eq, twelve, zero, hour);
                    f.madd_x(is_pm, twelve, hour)
                }
                None => hour,
            });
            let mut micros = { let day = constant(f, DAY); f.mul_x(date, day) };
            for (part, unit) in [(hour, HOUR), (minute, MINUTE), (second, SECOND)] {
                if let Some(part) = part {
                    let unit = constant(f, unit);
                    micros = f.madd_x(part, unit, micros);
                }
            }
            // The fraction has 9 digits if any of them are after the microseconds.
            let mut nanos = None;
            match fraction {
                Some((fraction, 9)) => nanos = Some(fraction),
                Some((fraction, most)) => {
                    let unit = constant(f, 10i64.pow(6 - most as u32));
                    micros = f.madd_x(fraction, unit, micros);
                }
                None => {}
            }
            match (ahead, self.ty.zone()) {
                (Some(ahead), _) => micros = f.sub_x(micros, ahead),
                (None, Some(zone)) => micros = utc(f, micros, zone),
                (None, None) => {}
            }
            if self.ty.has_nanos() {
                // Those at the very end of what's possible are left to others.
                const FURTHEST: i64 = i64::MAX / 1000 - SECOND;
                let (furthest, all, thousand) = (constant(f, FURTHEST), constant(f, 2 * FURTHEST), constant(f, 1000));
                let distance = f.add_x(micros, furthest);
                checks.push(f.compare_x(distance, Cond::BelowEq, all));
                f.madd_x(micros, thousand, nanos.unwrap_or(zero))
            } else {
                micros
            }
        };
        let is_usual = checks.into_iter().reduce(|all, check| f.and_x(all, check)).expect("there's always the end");
        texts.finish(value, is_usual, self.ty);
    }
}

impl Part {
    /// The most bytes that it can have if it's written in the usual way.
    fn longest(&self) -> usize {
        match self {
            Part::Text(text) => text.len(),
            Part::Spaces | Part::Separator(_) => 1,
            Part::Number(_, most) | Part::Fraction(most) => *most as usize,
            Part::Month { is_short: true } | Part::Weekday { is_short: true } => 3,
            Part::Month { .. } | Part::Weekday { .. } => 9,
            Part::HalfOfDay => 2,
            Part::Offset => 6,
            Part::Zone => 0,
        }
    }
}

/// What a byte has to be.
#[derive(Clone, Copy, PartialEq)]
enum Expected {
    Digit,
    Exactly(u8),
    /// Something that's checked later.
    Any,
}

impl Part {
    /// What its bytes have to be if it has all digits. `None` if it still can have several lengths.
    fn expected(&self) -> Option<Vec<Expected>> {
        match self {
            Part::Text(text) => Some(text.iter().copied().map(Expected::Exactly).collect()),
            Part::Spaces => Some(vec![Expected::Exactly(b' ')]),
            Part::Separator(byte) => Some(vec![Expected::Exactly(*byte)]),
            Part::Number(_, digits) | Part::Fraction(digits) => Some(vec![Expected::Digit; *digits as usize]),
            Part::Month { is_short: true } | Part::Weekday { is_short: true } => Some(vec![Expected::Any; 3]),
            Part::HalfOfDay => Some(vec![Expected::Any; 2]),
            Part::Month { .. } | Part::Weekday { .. } | Part::Offset | Part::Zone => None,
        }
    }
}

/// What's known about the bytes after the current place.
enum Ahead {
    /// All numbers have all of their digits. These are the next ones, with two digits each.
    Numbers(VecDeque<Val<X>>),
    /// There's a bit for each byte after `at`, which is 1 for digits. Bytes after the end aren't digits.
    Digits(Val<X>),
}

/// Emits code that goes through a text.
struct Reader<'a> {
    f: &'a mut Builder,
    /// The next part is this far after `at`.
    at: Val<P>,
    offset: usize,
    end: Var<P>,
    /// All of these have to be 1.
    checks: Vec<Val<X>>,
    ahead: Ahead,
}


impl Reader<'_> {
    fn byte(&mut self, after: usize) -> Val<X> {
        self.f.ldrb(self.at, self.offset + after)
    }

    /// Checks all of the next parts at once, until one that can have several lengths. Also reads their numbers with two or four digits.
    fn read_ahead(&mut self, parts: &[Part]) {
        const SIZE: usize = 16;
        struct Window {
            start: usize,
            bytes: Vec<Expected>,
            /// Where the first digits of numbers with two of them are.
            numbers: Vec<u8>,
        }
        let mut windows = vec![Window { start: 0, bytes: vec![], numbers: vec![] }];
        for (part, expected) in parts.iter().map_while(|part| part.expected().map(|expected| (part, expected))) {
            let has_pairs = matches!(part, Part::Number(_, 2 | 4));
            for bytes in expected.chunks(if has_pairs { 2 } else { 1 }) {
                let last = windows.last().expect("there's always one");
                if last.bytes.len() + bytes.len() > SIZE {
                    let start = last.start + last.bytes.len();
                    windows.push(Window { start, bytes: vec![], numbers: vec![] });
                }
                let window = windows.last_mut().expect("there's always one");
                if has_pairs {
                    window.numbers.push(window.bytes.len() as u8);
                }
                window.bytes.extend(bytes);
            }
        }
        let f = &mut *self.f;
        let (mut numbers, mut wrong) = (VecDeque::new(), None);
        for Window { start, bytes, numbers: places } in windows {
            if bytes.iter().all(|byte| *byte == Expected::Any) {
                continue;
            }
            let all = |of: fn(Expected) -> u8| -> [u8; SIZE] { from_fn(|i| of(bytes.get(i).copied().unwrap_or(Expected::Any))) };
            let least = f.constant::<B16>(all(|byte| match byte {
                Expected::Exactly(byte) => byte,
                _ => b'0',
            }));
            let most = f.constant::<B16>(all(|byte| match byte {
                Expected::Digit => 9,
                Expected::Exactly(_) => 0,
                Expected::Any => 0xff,
            }));
            let actual = f.ldur_q(self.at, start);
            let digits = f.sub_16b(actual.cast(), least);
            let others = f.cmhi_16b(digits, most);
            wrong = Some(wrong.map_or(others, |wrong| f.orr::<B16>(wrong, others)));
            if places.is_empty() {
                continue;
            }
            let lanes: [u8; SIZE] = from_fn(|i| places.get(i / 2).map_or(0xff, |first| first + i as u8 % 2));
            let found: Val<D2> = pairs(f, digits, lanes).cast();
            for (half, count) in [(0, places.len().min(4)), (1, places.len().saturating_sub(4))] {
                if count > 0 {
                    let all = if half == 0 { f.fmov_x_d(found.cast()) } else { f.umov_x_high(found) };
                    numbers.extend((0..count).map(|i| f.ubfx_x(all, BitRange { start: 16 * i as u32, len: 16 })));
                }
            }
        }
        if let Some(wrong) = wrong {
            let wrong = nibbles(f, wrong);
            self.checks.push(f.compare_x_imm(wrong, Cond::Eq, 0));
        }
        self.ahead = Ahead::Numbers(numbers);
    }

    /// Finds out which of this many bytes are digits.
    fn find_digits(&mut self, count: usize) {
        let f = &mut *self.f;
        let (zero, ten) = (f.constant::<B16>([b'0'; 16]), f.constant::<B16>([10; 16]));
        let bits = f.constant::<B16>(from_fn(|i| 1 << (i % 8)));
        let mut vectors: Vec<Val<B16>> = (0..count.div_ceil(16).next_power_of_two())
            .map(|i| {
                let bytes = f.ldur_q(self.at, 16 * i);
                let digits = f.sub_16b(bytes.cast(), zero);
                let are_digits = f.cmhi_16b(ten, digits);
                f.and::<B16>(are_digits, bits)
            })
            .collect();
        // Three times, two neighbors become one byte. With a single vector, the bits after the first 16 mean nothing, but such a text is too long anyway.
        for _ in 0..3 {
            vectors = vectors.chunks(2).map(|pair| f.addp_16b(pair[0], pair[pair.len() - 1])).collect();
        }
        let all = f.fmov_x_d(vectors[0].cast());
        let (len, ones) = (f.distance(self.end, self.at), f.constant::<X>(u64::MAX));
        let after = f.lsl_x_by(ones, len);
        self.ahead = Ahead::Digits(f.bic_x(all, after));
    }

    /// Whether this byte is a digit, if there's one bit for each of them.
    fn is_digit(&mut self, are_digits: Val<X>, after: usize) -> Val<X> {
        self.f.ubfx_x(are_digits, BitRange { start: (self.offset + after) as u32, len: 1 })
    }

    /// Goes on this many bytes after the current place.
    fn skip(&mut self, count: Val<X>) {
        let count = if self.offset > 0 { self.f.add_x_imm(count, self.offset) } else { count };
        self.at = self.f.add_p(self.at, count);
        self.offset = 0;
        if let Ahead::Digits(are_digits) = self.ahead {
            self.ahead = Ahead::Digits(self.f.lsr_x_by(are_digits, count));
        }
    }

    fn check_end(&mut self) {
        let left = self.f.distance(self.end, self.at);
        self.checks.push(self.f.compare_x_imm(left, Cond::Eq, self.offset));
    }

    fn check_between(&mut self, number: Val<X>, min: usize, max: usize) {
        let distance = if min > 0 { self.f.sub_x_imm(number, min) } else { number };
        self.checks.push(self.f.compare_x_imm(distance, Cond::BelowEq, max - min));
    }

    fn text(&mut self, text: &[u8]) {
        if let Ahead::Numbers(_) = self.ahead {
            self.offset += text.len();
            return;
        }
        for part in text.chunks(8) {
            if let [byte] = part {
                let actual = self.byte(0);
                self.checks.push(self.f.compare_x_imm(actual, Cond::Eq, *byte as usize));
            } else {
                let mut bytes = [0; 8];
                bytes[8 - part.len()..].copy_from_slice(part);
                let actual = self.f.ldur_x(self.at, self.offset);
                let actual = if part.len() < 8 { self.f.lsl_x(actual, 64 - 8 * part.len()) } else { actual };
                let expected = self.f.constant::<X>(u64::from_le_bytes(bytes));
                self.checks.push(self.f.compare_x(actual, Cond::Eq, expected));
            }
            self.offset += part.len();
        }
    }

    /// The number that a character stands for, and whether it's a digit.
    fn digit(&mut self, after: usize) -> (Val<X>, Val<X>) {
        let byte = self.byte(after);
        let digit = self.f.sub_x_imm(byte, b'0' as usize);
        (digit, self.f.compare_x_imm(digit, Cond::Below, 10))
    }

    /// One digit or two.
    fn two_digits(&mut self) -> Val<X> {
        let are_digits = match &mut self.ahead {
            Ahead::Numbers(numbers) => {
                self.offset += 2;
                return numbers.pop_front().expect("they were all read before");
            }
            Ahead::Digits(are_digits) => *are_digits,
        };
        let [is_first, is_second] = [0, 1].map(|after| self.is_digit(are_digits, after));
        self.checks.push(is_first);
        let [first, second] = [0, 1].map(|after| {
            let byte = self.byte(after);
            self.f.sub_x_imm(byte, b'0' as usize)
        });
        let (zero, ten) = (self.f.constant::<X>(0), self.f.constant::<X>(10));
        let both = self.f.madd_x(first, ten, second);
        let number = self.f.select_x(is_second, Cond::Ne, zero, both, first);
        self.offset += 1;
        self.skip(is_second);
        number
    }

    /// The last bytes are up to this many digits, and all others are zeros. If they are fewer, they are followed by zeros if `is_fraction`, or have zeros in front.
    fn aligned(&mut self, most: usize, is_fraction: bool) -> Val<X> {
        let bytes = self.f.ldur_x(self.at, self.offset);
        let digits = if let Ahead::Digits(are_digits) = self.ahead {
            let rest = if self.offset > 0 { self.f.lsr_x(are_digits, self.offset) } else { are_digits };
            let ones = self.f.constant::<X>(u64::MAX);
            let others = self.f.eor_x(rest, ones);
            let count = self.f.trailing_zeros_x(others);
            let most_digits = self.f.constant::<X>(most as u64);
            let count = self.f.select_x(count, Cond::Below, most_digits, count, most_digits);
            self.checks.push(self.f.compare_x_imm(count, Cond::Ne, 0));
            let (all, bits) = (self.f.constant::<X>(64), self.f.lsl_x(count, 3));
            let missing = self.f.sub_x(all, bits);
            let digits = self.f.lsl_x_by(bytes, missing);
            self.skip(count);
            if is_fraction {
                let digits = self.f.lsr_x_by(digits, missing);
                if most < 8 { self.f.lsl_x(digits, 64 - 8 * most) } else { digits }
            } else {
                digits
            }
        } else {
            self.offset += most;
            if most < 8 { self.f.lsl_x(bytes, 64 - 8 * most) } else { bytes }
        };
        let low = self.f.constant::<X>(u64::from_le_bytes([0x0f; 8]));
        self.f.and_x(digits, low)
    }

    /// Makes a number of every two digits, which are 16 bits apart.
    fn pairs(&mut self, digits: Val<X>) -> Val<X> {
        let (ten, mask) = (self.f.constant::<X>(10), self.f.constant::<X>(0x00ff_00ff_00ff_00ff));
        let next = self.f.lsr_x(digits, 8);
        let pairs = self.f.madd_x(digits, ten, next);
        self.f.and_x(pairs, mask)
    }

    fn whole(&mut self, digits: Val<X>) -> Val<X> {
        let pairs = self.pairs(digits);
        let (hundred, mask) = (self.f.constant::<X>(100), self.f.constant::<X>(0x0000_ffff_0000_ffff));
        let next = self.f.lsr_x(pairs, 16);
        let fours = self.f.madd_x(pairs, hundred, next);
        let fours = self.f.and_x(fours, mask);
        let ten_thousand = self.f.constant::<X>(10_000);
        let next = self.f.lsr_x(fours, 32);
        let all = self.f.madd_x(fours, ten_thousand, next);
        self.f.ubfx_x(all, BitRange { start: 0, len: 32 })
    }

    fn digits(&mut self, most: usize) -> Val<X> {
        let digits = self.aligned(most, false);
        self.whole(digits)
    }

    /// The century, and the year in it.
    fn year(&mut self) -> [Val<X>; 2] {
        if let Ahead::Numbers(_) = self.ahead {
            return [self.two_digits(), self.two_digits()];
        }
        let digits = self.aligned(4, false);
        let pairs = self.pairs(digits);
        [32, 48].map(|start| self.f.ubfx_x(pairs, BitRange { start, len: 16 }))
    }

    /// As if it had all digits.
    fn fraction(&mut self, most: usize) -> Val<X> {
        if most <= 8 {
            let digits = self.aligned(most, true);
            return self.whole(digits);
        }
        let last = self.byte(8);
        let last = self.f.sub_x_imm(last, b'0' as usize);
        // If the first digits are missing, there can't be a last one.
        let has_last = if let Ahead::Digits(are_digits) = self.ahead {
            let first = self.f.constant::<X>(0x1ff);
            let rest = if self.offset > 0 { self.f.lsr_x(are_digits, self.offset) } else { are_digits };
            let rest = self.f.and_x(rest, first);
            Some(self.f.compare_x(rest, Cond::Eq, first))
        } else {
            None
        };
        let digits = self.aligned(8, true);
        let number = self.whole(digits);
        let ten = self.f.constant::<X>(10);
        let last = match has_last {
            Some(has_last) => {
                let zero = self.f.constant::<X>(0);
                self.skip(has_last);
                self.f.select_x(has_last, Cond::Ne, zero, last, zero)
            }
            None => {
                self.offset += 1;
                last
            }
        };
        self.f.madd_x(number, ten, last)
    }

    /// 0 or 1.
    fn half_of_day(&mut self) -> Val<X> {
        let [half, m] = [0, 1].map(|after| {
            let byte = self.byte(after);
            let case = self.f.constant::<X>(0x20);
            self.f.orr_x(byte, case)
        });
        let [is_am, is_pm] = [b'a', b'p'].map(|letter| self.f.compare_x_imm(half, Cond::Eq, letter as usize));
        let is_m = self.f.compare_x_imm(m, Cond::Eq, b'm' as usize);
        let is_one = self.f.orr_x(is_am, is_pm);
        self.checks.extend([is_m, is_one]);
        self.offset += 2;
        is_pm
    }

    /// In microseconds.
    fn offset(&mut self) -> Val<X> {
        let sign = self.byte(0);
        let [is_plus, is_minus, is_utc] = [b'+', b'-', b'Z'].map(|byte| self.f.compare_x_imm(sign, Cond::Eq, byte as usize));
        let is_signed = self.f.orr_x(is_plus, is_minus);
        let is_known = self.f.orr_x(is_signed, is_utc);
        self.checks.push(is_known);
        let ten = self.f.constant::<X>(10);
        let [(a, is_a), (b, is_b)] = [1, 2].map(|after| self.digit(after));
        let hours = self.f.madd_x(a, ten, b);
        let is_hour = self.f.compare_x_imm(hours, Cond::Below, 24);
        let are_digits = self.f.and_x(is_a, is_b);
        let has_hours = self.f.and_x(are_digits, is_hour);
        let has_hours = self.f.orr_x(has_hours, is_utc);
        self.checks.push(has_hours);
        // There can be a colon before the minutes, and they can be missing.
        let colon = self.byte(3);
        let colon = self.f.compare_x_imm(colon, Cond::Eq, b':' as usize);
        let after = self.f.add_p(self.at, colon);
        let [c, d] = [3, 4].map(|place| {
            let byte = self.f.ldrb(after, self.offset + place);
            self.f.sub_x_imm(byte, b'0' as usize)
        });
        let minutes = self.f.madd_x(c, ten, d);
        // 6 and more tens are too many.
        let is_c = self.f.compare_x_imm(c, Cond::Below, 10);
        let is_d = self.f.compare_x_imm(d, Cond::Below, 10);
        let left = self.f.distance(self.end, self.at);
        let left = self.f.sub_x_imm(left, self.offset);
        let len = self.f.add_x_imm(colon, 5);
        let is_inside = self.f.compare_x(left, Cond::Ge, len);
        let has_minutes = self.f.and_x(is_c, is_d);
        let has_minutes = self.f.and_x(has_minutes, is_inside);
        let zero = self.f.constant::<X>(0);
        let minutes = self.f.select_x(has_minutes, Cond::Ne, zero, minutes, zero);
        self.checks.push(self.f.compare_x_imm(minutes, Cond::Below, 60));
        let (three, one) = (self.f.constant::<X>(3), self.f.constant::<X>(1));
        let len = self.f.select_x(has_minutes, Cond::Ne, zero, len, three);
        let len = self.f.select_x(is_utc, Cond::Ne, zero, one, len);
        let (sixty, minute) = (self.f.constant::<X>(60), self.f.constant::<X>(MINUTE as u64));
        let ahead = self.f.madd_x(hours, sixty, minutes);
        let ahead = self.f.mul_x(ahead, minute);
        let behind = self.f.sub_x(zero, ahead);
        let ahead = self.f.select_x(is_minus, Cond::Ne, zero, behind, ahead);
        let ahead = self.f.select_x(is_utc, Cond::Ne, zero, zero, ahead);
        self.skip(len);
        ahead
    }

    /// The number of a month or a weekday from 1 on.
    fn name(&mut self, names: &Names, is_short: bool) -> Val<X> {
        let case = self.f.constant::<X>(u64::from_le_bytes([0x20; 8]));
        let bytes = self.f.ldur_x(self.at, self.offset);
        let letters = self.f.orr_x(bytes, case);
        let start = self.f.ubfx_x(letters, BitRange { start: 0, len: 24 });
        let factor = self.f.constant::<X>(names.factor);
        let slot = self.f.mul_x(start, factor);
        let slot = self.f.lsr_x(slot, 64 - SLOT_BITS as usize);
        let table = self.f.constant::<P>(names.slots.as_ptr() as u64);
        let place = self.f.lsl_x(slot, size_of::<Name>().ilog2() as usize);
        let entry = self.f.add_p(table, place);
        let (all, mask) = self.f.ldp_x(entry, 0);
        let (ninth, info) = self.f.ldp_x(entry, 16);
        let number = self.f.ubfx_x(info, BitRange { start: 0, len: 8 });
        if is_short {
            let expected = self.f.ubfx_x(all, BitRange { start: 0, len: 24 });
            self.checks.push(self.f.compare_x(start, Cond::Eq, expected));
            self.offset += 3;
            return number;
        }
        let first = self.f.and_x(letters, mask);
        let is_first = self.f.compare_x(first, Cond::Eq, all);
        // Only a few have a ninth letter.
        let last = self.byte(8);
        let last = self.f.orr_x(last, case);
        let last = self.f.eor_x(last, ninth);
        let last = self.f.ubfx_x(last, BitRange { start: 0, len: 8 });
        let is_last = self.f.compare_x_imm(last, Cond::Eq, 0);
        let len = self.f.lsr_x(info, 8);
        let is_short = self.f.compare_x_imm(len, Cond::Below, 9);
        let is_last = self.f.orr_x(is_last, is_short);
        self.checks.extend([is_first, is_last]);
        self.skip(len);
        number
    }
}

/// A word in lowercase.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct Name {
    /// Its first 8 letters, and a mask for as many bytes.
    letters: u64,
    mask: u64,
    ninth: u64,
    /// Its number from 1 on, and from bit 8 on its length.
    info: u64,
}

const SLOT_BITS: u32 = 4;

/// Some words by their first three letters, which are different for each of them. A factor moves these to different slots.
struct Names {
    factor: u64,
    slots: [Name; 1 << SLOT_BITS],
}

struct AllNames {
    months: Names,
    weekdays: Names,
}

static NAMES: LazyLock<AllNames> = LazyLock::new(|| AllNames { months: Names::new(&MONTHS), weekdays: Names::new(&WEEKDAYS) });

impl Names {
    fn new(words: &[&str]) -> Names {
        let start = |word: &str| u32::from_le_bytes(from_fn(|i| if i < 3 { word.as_bytes()[i] | 0x20 } else { 0 })) as u64;
        let slot = |word: &str, factor: u64| (start(word).wrapping_mul(factor) >> (64 - SLOT_BITS)) as usize;
        let has_no_double = |factor: &u64| words.iter().fold(Some(0u32), |used, word| used.filter(|used| used >> slot(word, *factor) & 1 == 0).map(|used| used | 1 << slot(word, *factor))).is_some();
        let factor = (1..).map(|i: u64| i.wrapping_mul(0x9e37_79b9_7f4a_7c15)).find(has_no_double).expect("one of them works");
        let mut slots = [Name::default(); 1 << SLOT_BITS];
        for (number, word) in words.iter().enumerate() {
            let letters: Vec<u8> = word.bytes().map(|byte| byte | 0x20).collect();
            let first = |bytes: &dyn Fn(usize) -> u8| u64::from_le_bytes(from_fn(|i| if i < letters.len() { bytes(i) } else { 0 }));
            slots[slot(word, factor)] = Name { letters: first(&|i| letters[i]), mask: first(&|_| 0xff), ninth: letters.get(8).copied().unwrap_or(0) as u64, info: number as u64 + 1 | (letters.len() as u64) << 8 };
        }
        Names { factor, slots }
    }

    fn memory() -> Vec<Range<usize>> {
        [&NAMES.months, &NAMES.weekdays].map(|names| { let range = names.slots.as_ptr_range(); range.start as usize..range.end as usize }).to_vec()
    }
}

/// What the kernel leaves out, see [`parse_unusual`](super::parse::parse_unusual).
pub fn read_unusual(format: &MomentFormat, texts: &[super::Bytes], explains: bool, results: *mut u8, work: &mut TextWork) {
    super::parse::write_unusual(texts, explains, results, work, &|text| format.read(text), &|text| format.error(text));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for (names, words) in [(&NAMES.months, &MONTHS[..]), (&NAMES.weekdays, &WEEKDAYS[..])] {
            assert_eq!(names.slots.iter().filter(|name| name.info > 0).count(), words.len());
        }
    }
}
