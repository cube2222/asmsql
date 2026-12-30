//! Formats of dates and timestamps, as in C's `strftime`: `%Y-%m-%d`, or as in PostgreSQL's `to_char`: `YYYY-MM-DD`. Both become the same pieces.
//!
//! For writing, a format becomes a text that's [put together](crate::ExprKind::Concat), so the generated code is made for exactly this one, and writes fixed parts and numbers at
//! once. For reading, it becomes a [`MomentFormat`], which also has code of its own.

use super::{days, types, unsupported, zones};
use crate::{
    Arithmetic, Comparison, Expr, MomentFormat, NumberForm, Result, Type, Zone,
    calendar::{DAY, HOUR, MINUTE, SECOND},
    moments::{MONTHS, Part, Unit, WEEKDAYS},
};
use std::sync::Arc;

/// A part of a format.
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Text(String),
    /// A number, with zeros in front until it has this many digits. With 0, it doesn't get any.
    Number(Number, u8),
    /// What comes after such a number in English: `st`, `nd`, `rd` or `th`, or the same in uppercase.
    Ending(Number, bool),
    Word(Word, Shape),
    /// How far local time is ahead of UTC, such as `+02`, only its hours, only its minutes, and the name of the time zone.
    Offset,
    OffsetHours,
    OffsetMinutes,
    Zone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Number {
    Year,
    /// Its last digits.
    LastOfYear(u8),
    IsoYear,
    LastOfIsoYear,
    Century,
    Quarter,
    Month,
    Day,
    DayOfYear,
    /// From 0 for Sunday to 6, from 1 to 7, or from 1 for Monday to 7.
    Weekday,
    WeekdayFromOne,
    IsoWeekday,
    /// How many Sundays or Mondays there were in the year.
    SundayWeek,
    MondayWeek,
    IsoWeek,
    /// The first 7 days of the year or the month are in week 1, and so on.
    SevenDaysOfYear,
    SevenDaysOfMonth,
    /// Since 4714 BC.
    Julian,
    Hour,
    /// From 1 to 12.
    HalfHour,
    Minute,
    Second,
    SecondOfDay,
    /// This many digits after the second.
    Fraction(u8),
}

/// One of a few words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    Weekday,
    Month,
    /// `AM` or `PM`, or the same with points.
    HalfOfDay,
    HalfOfDayWithPoints,
}

/// How a word is written.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Shape {
    /// Only its first three letters.
    pub is_short: bool,
    pub case: WordCase,
    /// With spaces after it, up to the length of the longest one.
    pub is_padded: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WordCase {
    /// `March`, but always `AM`.
    #[default]
    Usual,
    Upper,
    Lower,
}

const SHORT: Shape = Shape { is_short: true, case: WordCase::Usual, is_padded: false };

/// Reads a format as in C. Everything that DuckDB has means the same, and `%F`, `%D` and `%R` are there as well.
pub fn pieces(format: &str) -> Result<Vec<Piece>> {
    let (mut pieces, mut chars) = (vec![], format.chars());
    while let Some(char) = chars.next() {
        if char != '%' {
            add_text(&mut pieces, char);
            continue;
        }
        let mut code = chars.next();
        // Without zeros in front.
        let is_plain = code == Some('-');
        if is_plain {
            code = chars.next();
        }
        let digits = |digits: u8| if is_plain { 0 } else { digits };
        let piece = match code {
            Some('Y') => Piece::Number(Number::Year, 4),
            Some('G') => Piece::Number(Number::IsoYear, 4),
            Some('y') => Piece::Number(Number::LastOfYear(2), digits(2)),
            Some('m') => Piece::Number(Number::Month, digits(2)),
            Some('d') => Piece::Number(Number::Day, digits(2)),
            Some('j') => Piece::Number(Number::DayOfYear, digits(3)),
            Some('H') => Piece::Number(Number::Hour, digits(2)),
            Some('I') => Piece::Number(Number::HalfHour, digits(2)),
            Some('M') => Piece::Number(Number::Minute, digits(2)),
            Some('S') => Piece::Number(Number::Second, digits(2)),
            _ if is_plain => return unsupported(format!("`%-` before something that has no zeros, in the format `{format}`")),
            Some('w') => Piece::Number(Number::Weekday, 1),
            Some('u') => Piece::Number(Number::IsoWeekday, 1),
            Some('U') => Piece::Number(Number::SundayWeek, 2),
            Some('W') => Piece::Number(Number::MondayWeek, 2),
            Some('V') => Piece::Number(Number::IsoWeek, 2),
            Some('g') => Piece::Number(Number::Fraction(3), 3),
            Some('f') => Piece::Number(Number::Fraction(6), 6),
            Some('n') => Piece::Number(Number::Fraction(9), 9),
            Some('a') => Piece::Word(Word::Weekday, SHORT),
            Some('A') => Piece::Word(Word::Weekday, Shape::default()),
            Some('b' | 'h') => Piece::Word(Word::Month, SHORT),
            Some('B') => Piece::Word(Word::Month, Shape::default()),
            Some('p') => Piece::Word(Word::HalfOfDay, Shape::default()),
            Some('%') => {
                add_text(&mut pieces, '%');
                continue;
            }
            Some('z') => Piece::Offset,
            Some('Z') => Piece::Zone,
            Some(code) if let Some(same) = same_as(code) => {
                pieces.extend(self::pieces(same)?);
                continue;
            }
            Some(code) => return unsupported(format!("`%{code}` in the format `{format}`")),
            None => return unsupported(format!("a `%` at the end of the format `{format}`")),
        };
        pieces.push(piece);
    }
    Ok(pieces)
}

fn add_text(pieces: &mut Vec<Piece>, char: char) {
    if let Some(Piece::Text(text)) = pieces.last_mut() { text.push(char) } else { pieces.push(Piece::Text(char.into())) }
}

/// Short for several others.
fn same_as(code: char) -> Option<&'static str> {
    match code {
        'c' => Some("%Y-%m-%d %H:%M:%S"),
        'x' | 'F' => Some("%Y-%m-%d"),
        'X' | 'T' => Some("%H:%M:%S"),
        'D' => Some("%m/%d/%y"),
        'R' => Some("%H:%M"),
        _ => None,
    }
}

/// The text of a date or a timestamp.
pub fn formatted(value: Expr, pieces: &[Piece]) -> Result<Expr> {
    if types::is_null(&value) {
        return Ok(Expr::null(Type::Text));
    }
    if value.ty.is_time_of_day() && !pieces.iter().all(is_about_time) {
        return unsupported("a format with parts of a date for a TIME");
    }
    let (moment, value) = (value.clone(), zones::local(value));
    let part = |piece: &Piece| match piece {
        // Without a time zone, it's the one of UTC, which has no name.
        Piece::Offset => Ok(if moment.ty.zone().is_some() { moment.clone().offset_text() } else { Expr::text(b"+00") }),
        Piece::OffsetHours => Ok(sign_and_hours(&moment)?),
        Piece::OffsetMinutes => Ok(Expr::in_form(types::absolute(offset_part(&moment, "timezone_minute")?)?, NumberForm::Padded(2))),
        Piece::Zone => Ok(Expr::text(moment.ty.zone().map_or("", Zone::name).as_bytes())),
        Piece::Text(text) => Ok(Expr::text(text.as_bytes())),
        Piece::Number(number, 0) => Ok(number_of(*number, value.clone())?),
        Piece::Number(number, digits) => Ok(Expr::in_form(number_of(*number, value.clone())?, NumberForm::Padded(*digits))),
        Piece::Word(word, shape) => word_of(*word, *shape, value.clone()),
        Piece::Ending(number, is_upper) => ending_of(number_of(*number, value.clone())?, *is_upper),
    };
    let text = types::concat(pieces.iter().map(part).collect::<Result<_>>()?)?;
    // One without any part of the date is a constant, but still null for null.
    if value.columns().is_empty() || !text.columns().is_empty() { Ok(text) } else { Ok(Expr::case(value.is_present(), text, Expr::null(Type::Text))) }
}

/// Whether it doesn't need a date.
fn is_about_time(piece: &Piece) -> bool {
    match piece {
        Piece::Text(_) | Piece::Word(Word::HalfOfDay | Word::HalfOfDayWithPoints, _) => true,
        Piece::Number(number, _) | Piece::Ending(number, _) => matches!(number, Number::Hour | Number::HalfHour | Number::Minute | Number::Second | Number::SecondOfDay | Number::Fraction(_)),
        _ => false,
    }
}

fn number_of(number: Number, value: Expr) -> Result<Expr> {
    let calculate = |op, value: Expr, constant: i64| types::with_constant(op, value, constant, Type::Int64);
    let part = |name: &str| days::part(name, value.clone());
    // The days before the first Sunday or Monday belong to week 0.
    let week = |weekday: Expr| Ok(calculate(Arithmetic::Floor, types::calculation(Arithmetic::Subtract, calculate(Arithmetic::Add, part("doy")?, 6), weekday, Type::Int64), 7));
    // Within the day, there's nothing negative anymore. A date is always at midnight, and may be too far away for a timestamp.
    let time = || match value.ty {
        Type::Date => types::long(0),
        Type::Time | Type::TimeNs => types::converted(types::as_time(value.clone(), Type::Time), Type::Int64),
        _ => types::with_constant(Arithmetic::Modulo, types::timestamp(value.clone()), DAY, Type::Int64),
    };
    let of_time = |unit: i64, count: i64| {
        let units = calculate(Arithmetic::Floor, time(), unit);
        if unit * count == DAY { units } else { calculate(Arithmetic::Modulo, units, count) }
    };
    match number {
        Number::Year => part("year"),
        Number::LastOfYear(digits) => types::absolute(calculate(Arithmetic::Remainder, part("year")?, 10i64.pow(digits as u32))),
        Number::IsoYear => part("isoyear"),
        Number::LastOfIsoYear => types::absolute(calculate(Arithmetic::Remainder, part("isoyear")?, 100)),
        Number::Century => part("century"),
        Number::Quarter => part("quarter"),
        Number::Month => part("month"),
        Number::Day => part("day"),
        Number::DayOfYear => part("doy"),
        Number::Weekday => part("dow"),
        Number::WeekdayFromOne => Ok(calculate(Arithmetic::Add, part("dow")?, 1)),
        Number::IsoWeekday => part("isodow"),
        Number::SevenDaysOfYear => Ok(calculate(Arithmetic::Floor, calculate(Arithmetic::Add, part("doy")?, 6), 7)),
        Number::SevenDaysOfMonth => Ok(calculate(Arithmetic::Floor, calculate(Arithmetic::Add, part("day")?, 6), 7)),
        // 1970 began on day 2,440,588.
        Number::Julian => Ok(calculate(Arithmetic::Add, types::date(value.clone()), 2_440_588)),
        Number::SundayWeek => week(part("dow")?),
        Number::MondayWeek => week(days::after_monday(types::date(value.clone()))),
        Number::IsoWeek => part("week"),
        Number::Hour => Ok(of_time(HOUR, 24)),
        Number::HalfHour => {
            // 0 and 12 are both written as 12.
            let hour = calculate(Arithmetic::Modulo, calculate(Arithmetic::Add, of_time(HOUR, 24), 11), 12);
            Ok(calculate(Arithmetic::Add, hour, 1))
        }
        Number::Minute => Ok(of_time(MINUTE, 60)),
        Number::Second => Ok(of_time(SECOND, 60)),
        Number::SecondOfDay => Ok(calculate(Arithmetic::Floor, time(), SECOND)),
        Number::Fraction(digits @ 0..6) => { let count = 10i64.pow(digits as u32); Ok(of_time(SECOND / count, count)) }
        Number::Fraction(6) => Ok(calculate(Arithmetic::Modulo, time(), SECOND)),
        Number::Fraction(_) if value.ty.has_nanos() => Ok(calculate(Arithmetic::Modulo, value.clone(), SECOND * 1000)),
        Number::Fraction(_) => Ok(calculate(Arithmetic::Multiply, calculate(Arithmetic::Modulo, time(), SECOND), 1000)),
    }
}

/// `dayname`, `monthname` and so on.
pub fn word_of(word: Word, shape: Shape, value: Expr) -> Result<Expr> {
    let text = |word: &str| {
        let word = if shape.is_short { &word[..3] } else { word };
        let word = match shape.case {
            WordCase::Usual => word.to_string(),
            WordCase::Upper => word.to_uppercase(),
            WordCase::Lower => word.to_lowercase(),
        };
        // September and Wednesday have 9 letters.
        Expr::text(if shape.is_padded { format!("{word:9}") } else { word }.as_bytes())
    };
    let one_of = |number: Expr, first: i64, words: &[&str]| {
        if let Some(number) = types::constant(&number) {
            return text(words[(number - first) as usize]);
        }
        if types::is_null(&number) {
            return Expr::null(Type::Text);
        }
        let null = Expr::null(Type::Text);
        words.iter().enumerate().rev().fold(null, |others, (i, word)| {
            let is_this = Expr::compare(Comparison::Eq, number.clone(), Expr::constant(first + i as i64, Type::Int64));
            Expr::case(is_this, text(word), others)
        })
    };
    Ok(match word {
        Word::Weekday => one_of(days::part("dow", value)?, 0, &WEEKDAYS),
        Word::Month => one_of(days::part("month", value)?, 1, &MONTHS),
        Word::HalfOfDay | Word::HalfOfDayWithPoints => {
            let half = types::with_constant(Arithmetic::Floor, number_of(Number::Hour, value)?, 12, Type::Int64);
            one_of(half, 0, if word == Word::HalfOfDay { &["AM", "PM"] } else { &["A.M.", "P.M."] })
        }
    })
}

/// The hours of an offset with their sign, such as `+02`.
fn sign_and_hours(moment: &Expr) -> Result<Expr> {
    let offset = offset_part(moment, "timezone")?;
    let is_behind = types::against(Comparison::Lt, offset.clone(), 0, 0)?;
    let sign = types::either(is_behind, Expr::text(b"-"), Expr::text(b"+"));
    types::concat(vec![sign, Expr::in_form(types::with_constant(Arithmetic::Floor, types::absolute(offset)?, 3600, Type::Int64), NumberForm::Padded(2))])
}

/// Without a time zone, it's the one of UTC.
fn offset_part(moment: &Expr, name: &str) -> Result<Expr> {
    if moment.ty.zone().is_some() { days::part(name, moment.clone()) } else { Ok(types::long(0)) }
}

/// `st`, `nd`, `rd` or `th`.
fn ending_of(number: Expr, is_upper: bool) -> Result<Expr> {
    let calculate = |count: i64| types::with_constant(Arithmetic::Modulo, number.clone(), count, Type::Int64);
    let text = |ending: &str| Expr::text(if is_upper { ending.to_uppercase() } else { ending.into() }.as_bytes());
    let one_of = |number: Expr, numbers: std::ops::RangeInclusive<i64>| {
        types::against(Comparison::Ge, number.clone(), *numbers.start() as i128, 0).and_then(|is_from| Ok(types::and(is_from, types::against(Comparison::Le, number, *numbers.end() as i128, 0)?)))
    };
    // 11, 12 and 13 aren't like 1, 2 and 3.
    let is_teen = one_of(calculate(100), 11..=13)?;
    let endings = [(1, "st"), (2, "nd"), (3, "rd")].into_iter().try_rfold(text("th"), |others, (last, ending)| Ok::<_, crate::Error>(types::either(one_of(calculate(10), last..=last)?, text(ending), others)))?;
    Ok(types::either(is_teen, text("th"), endings))
}

// ---- PostgreSQL ----

/// What PostgreSQL has in its formats, longer ones first. Only names are different in upper and lower case.
const PATTERNS: [&str; 57] = [
    "Y,YYY", "SSSSS", "MONTH", "Month", "month", "YYYY", "IYYY", "IDDD", "SSSS", "HH24", "HH12", "A.M.", "P.M.", "a.m.", "p.m.", "B.C.", "A.D.", "b.c.", "a.d.", "YYY", "IYY", "DDD", "MON", "Mon", "mon", "DAY", "Day", "day", "TZH", "TZM",
    "FF1", "FF2", "FF3", "FF4", "FF5", "FF6", "HH", "MI", "SS", "MS", "US", "YY", "IY", "MM", "DD", "ID", "WW", "IW", "CC", "RM", "TZ", "OF", "AM", "PM", "BC", "AD", "DY",
];
const SHORT_PATTERNS: [&str; 6] = ["D", "W", "Q", "J", "Y", "I"];

/// Reads a format as in PostgreSQL. Everything that isn't a pattern stands for itself, and so does what's in double quotes.
pub fn postgres_pieces(format: &str) -> Result<Vec<Piece>> {
    let not_supported = |what: &str| unsupported(format!("`{what}` in the format `{format}`"));
    let (mut pieces, mut rest) = (vec![], format);
    let starts_with = |rest: &str, pattern: &str| rest.get(..pattern.len()).is_some_and(|start| start.eq_ignore_ascii_case(pattern));
    while let Some(first) = rest.chars().next() {
        if first == '"' {
            let mut chars = rest[1..].char_indices();
            while let Some((_, char)) = chars.next().filter(|(_, char)| *char != '"') {
                // A quote after a backslash is one.
                let char = if char == '\\' { chars.next().map_or(char, |(_, next)| next) } else { char };
                add_text(&mut pieces, char);
            }
            rest = chars.as_str();
            continue;
        }
        if let Some(after) = rest.strip_prefix("\\\"") {
            add_text(&mut pieces, '"');
            rest = after;
            continue;
        }
        // Without zeros or spaces around it.
        let is_plain = starts_with(rest, "FM");
        let start = if is_plain { &rest[2..] } else { rest };
        if starts_with(start, "FX") || starts_with(start, "TM") {
            return not_supported(&start[..2]);
        }
        let find = |patterns: &[&'static str]| patterns.iter().copied().find(|pattern| start.starts_with(pattern)).or_else(|| patterns.iter().copied().find(|pattern| starts_with(start, pattern)));
        let Some(pattern) = find(&PATTERNS).or_else(|| find(&SHORT_PATTERNS)) else {
            if is_plain && start.is_empty() {
                break;
            }
            let char = start.chars().next().expect("there's one");
            add_text(&mut pieces, char);
            rest = &start[char.len_utf8()..];
            continue;
        };
        let written = &start[..pattern.len()];
        rest = &start[pattern.len()..];
        let digits = |digits: u8| if is_plain { 0 } else { digits };
        let case = match (written.chars().next(), written.chars().nth(1)) {
            (Some('A'..='Z'), Some('a'..='z')) => WordCase::Usual,
            (Some('A'..='Z'), _) => WordCase::Upper,
            _ => WordCase::Lower,
        };
        let name = |word: Word| Piece::Word(word, Shape { case, is_short: false, is_padded: !is_plain });
        let short_name = |word: Word| Piece::Word(word, Shape { case, is_short: true, is_padded: false });
        let half = |word: Word| Piece::Word(word, Shape { case, ..Shape::default() });
        let piece = match &pattern.to_uppercase()[..] {
            "YYYY" => Piece::Number(Number::Year, digits(4)),
            "YYY" => Piece::Number(Number::LastOfYear(3), digits(3)),
            "YY" => Piece::Number(Number::LastOfYear(2), digits(2)),
            "Y" => Piece::Number(Number::LastOfYear(1), 1),
            "IYYY" => Piece::Number(Number::IsoYear, digits(4)),
            "IY" => Piece::Number(Number::LastOfIsoYear, digits(2)),
            "CC" => Piece::Number(Number::Century, digits(2)),
            "Q" => Piece::Number(Number::Quarter, 1),
            "MM" => Piece::Number(Number::Month, digits(2)),
            "MONTH" => name(Word::Month),
            "MON" => short_name(Word::Month),
            "DAY" => name(Word::Weekday),
            "DY" => short_name(Word::Weekday),
            "DD" => Piece::Number(Number::Day, digits(2)),
            "DDD" => Piece::Number(Number::DayOfYear, digits(3)),
            "D" => Piece::Number(Number::WeekdayFromOne, 1),
            "ID" => Piece::Number(Number::IsoWeekday, 1),
            "WW" => Piece::Number(Number::SevenDaysOfYear, digits(2)),
            "W" => Piece::Number(Number::SevenDaysOfMonth, 1),
            "IW" => Piece::Number(Number::IsoWeek, digits(2)),
            "J" => Piece::Number(Number::Julian, 0),
            "HH24" => Piece::Number(Number::Hour, digits(2)),
            "HH" | "HH12" => Piece::Number(Number::HalfHour, digits(2)),
            "MI" => Piece::Number(Number::Minute, digits(2)),
            "SS" => Piece::Number(Number::Second, digits(2)),
            "SSSS" | "SSSSS" => Piece::Number(Number::SecondOfDay, 0),
            "MS" => Piece::Number(Number::Fraction(3), 3),
            "US" => Piece::Number(Number::Fraction(6), 6),
            fraction if let Some(count) = fraction.strip_prefix("FF") => { let count = count.parse().expect("it's a digit"); Piece::Number(Number::Fraction(count), count) }
            "AM" | "PM" => half(Word::HalfOfDay),
            "A.M." | "P.M." => half(Word::HalfOfDayWithPoints),
            "OF" => Piece::Offset,
            "TZH" => Piece::OffsetHours,
            "TZM" => Piece::OffsetMinutes,
            "TZ" => Piece::Zone,
            _ => return not_supported(written),
        };
        pieces.push(piece.clone());
        // `TH` after a number, but in `DDTHH24`, the T stands for itself.
        if let Piece::Number(number, _) = piece && starts_with(rest, "TH") && !starts_with(rest, "THH") {
            pieces.push(Piece::Ending(number, rest.starts_with("T")));
            rest = &rest[2..];
        }
    }
    Ok(pieces)
}

/// Those of any format. The ones as in C have a `%` somewhere.
pub fn any_pieces(format: &str) -> Result<Vec<Piece>> {
    if format.contains('%') { pieces(format) } else { postgres_pieces(format) }
}

/// The text of `to_char`.
pub fn to_char(value: Expr, format: &str) -> Result<Expr> {
    let pieces = any_pieces(format)?;
    if !format.contains('%') && pieces.contains(&Piece::Zone) {
        return unsupported(format!("`TZ` in the format `{format}`, because we don't know abbreviations such as `CEST`. `OF` is the offset"));
    }
    formatted(value, &pieces)
}

// ---- Reading ----

/// Whether a text with this format says how far it is from UTC, and whether it has nanoseconds.
fn has_zone_and_nanos(pieces: &[Piece]) -> (bool, bool) {
    let has_zone = pieces.iter().any(|piece| matches!(piece, Piece::Offset | Piece::OffsetHours | Piece::Zone));
    (has_zone, pieces.iter().any(|piece| matches!(piece, Piece::Number(Number::Fraction(7..), _))))
}

/// The format of texts that are read, with the type of the result.
fn readable(format: &str, pieces: &[Piece], ty: Type) -> Result<MomentFormat> {
    let is_postgres = !format.contains('%');
    let not_supported = || unsupported(format!("reading dates and times with the format `{format}`"));
    let mut parts: Vec<Part> = vec![];
    let mut rest = pieces;
    while let Some((piece, after)) = rest.split_first() {
        rest = after;
        let number = |unit: Unit, digits: u8| Part::Number(unit, digits);
        parts.push(match piece {
            Piece::Text(text) => {
                for part in text_parts(text, is_postgres) {
                    if part != Part::Spaces || parts.last() != Some(&Part::Spaces) {
                        parts.push(part);
                    }
                }
                continue;
            }
            Piece::Number(of, _) => match of {
                Number::Year => number(Unit::Year, 4),
                Number::LastOfYear(2) => number(Unit::ShortYear, 2),
                Number::IsoYear => number(Unit::IsoYear, 4),
                Number::Month => number(Unit::Month, 2),
                Number::Day => number(Unit::Day, 2),
                Number::DayOfYear => number(Unit::DayOfYear, 3),
                Number::Weekday => number(Unit::Weekday, 1),
                Number::IsoWeekday => number(Unit::IsoWeekday, 1),
                Number::SundayWeek => number(Unit::SundayWeek, 2),
                Number::MondayWeek => number(Unit::MondayWeek, 2),
                Number::IsoWeek => number(Unit::IsoWeek, 2),
                Number::Hour => number(Unit::Hour, 2),
                Number::HalfHour => number(Unit::HalfHour, 2),
                Number::Minute => number(Unit::Minute, 2),
                Number::Second => number(Unit::Second, 2),
                Number::Fraction(digits) => Part::Fraction(*digits),
                _ => return not_supported(),
            },
            Piece::Word(Word::Month, shape) => Part::Month { is_short: shape.is_short },
            Piece::Word(Word::Weekday, shape) => Part::Weekday { is_short: shape.is_short },
            Piece::Word(Word::HalfOfDay, _) => Part::HalfOfDay,
            Piece::Offset => Part::Offset,
            // `TZH:TZM` and `TZHTZM`.
            Piece::OffsetHours => {
                rest = match rest {
                    [Piece::OffsetMinutes, after @ ..] => after,
                    [Piece::Text(colon), Piece::OffsetMinutes, after @ ..] if colon == ":" => after,
                    _ => rest,
                };
                Part::Offset
            }
            Piece::Zone => Part::Zone,
            _ => return not_supported(),
        });
    }
    // PostgreSQL's years start with 1 BC, and it splits short ones elsewhere than C.
    let (default_year, first_short_year) = if is_postgres { (0, 70) } else { (1900, 69) };
    Ok(MomentFormat::new(parts, ty, default_year, first_short_year, format))
}

/// Spaces stand for any number of them, and in PostgreSQL, a separator for any other one.
fn text_parts(text: &str, is_postgres: bool) -> Vec<Part> {
    let mut parts: Vec<Part> = vec![];
    for char in text.chars() {
        let part = match char {
            _ if char.is_ascii_whitespace() => Part::Spaces,
            _ if is_postgres && char.is_ascii_punctuation() => Part::Separator(char as u8),
            _ => {
                let bytes = char.to_string().into_bytes();
                match parts.last_mut() {
                    Some(Part::Text(text)) => {
                        *text = [&text[..], &bytes].concat().into();
                        continue;
                    }
                    _ => Part::Text(bytes.into()),
                }
            }
        };
        if part != Part::Spaces || parts.last() != Some(&Part::Spaces) {
            parts.push(part);
        }
    }
    parts
}

/// `strptime`, with one or several formats. The first one that a text has counts. The result has a time zone if one of them does, and is null if none of them fits and it's `or_null`.
pub fn parsed(text: Expr, formats: &[String], or_null: bool, session: Zone) -> Result<Expr> {
    let pieces = formats.iter().map(|format| pieces(format)).collect::<Result<Vec<_>>>()?;
    let (has_zone, has_nanos) = pieces.iter().map(|pieces| has_zone_and_nanos(pieces)).fold((false, false), |a, b| (a.0 || b.0, a.1 || b.1));
    let ty = if has_nanos { Type::TimestampNs } else { Type::Timestamp };
    let ty = if has_zone { ty.in_zone(session) } else { ty };
    let formats = formats.iter().zip(&pieces).map(|(format, pieces)| readable(format, pieces, ty).map(Arc::new)).collect::<Result<Vec<_>>>()?;
    let Some((last, others)) = formats.split_last() else { return unsupported("`strptime` without a format") };
    let last = if or_null { Expr::moment_or_null(text.clone(), last.clone()) } else { Expr::moment(text.clone(), last.clone()) };
    Ok(others.iter().rev().fold(last, |rest, format| Expr::moment_or_null(text.clone(), format.clone()).or_else(rest)))
}

/// The format of texts that are all dates, or all timestamps.
pub fn moment_format(format: &str, is_date: bool, session: Zone) -> Result<MomentFormat> {
    let pieces = pieces(format)?;
    let (has_zone, has_nanos) = has_zone_and_nanos(&pieces);
    let ty = if has_nanos { Type::TimestampNs } else { Type::Timestamp };
    readable(format, &pieces, if is_date { Type::Date } else if has_zone { ty.in_zone(session) } else { ty })
}

/// `to_date` and `to_timestamp` with a format.
pub fn read_as(text: Expr, format: &str, ty: Type) -> Result<Expr> {
    Ok(Expr::moment(text, Arc::new(readable(format, &any_pieces(format)?, ty)?)))
}
