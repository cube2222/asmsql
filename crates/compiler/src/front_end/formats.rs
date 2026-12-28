//! Formats of dates and timestamps, as in C's `strftime`: `%Y-%m-%d`.
//!
//! A format becomes a text that's [put together](crate::ExprKind::Concat), so the generated code is made for exactly this one, and writes fixed parts and numbers at once.

use super::{days, types, unsupported, zones};
use crate::{Arithmetic, Comparison, Expr, Result, Type, Zone, calendar::{DAY, HOUR, MINUTE, SECOND}};

/// A part of a format.
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    Text(String),
    /// A number, with zeros in front until it has this many digits. With 0, it doesn't get any.
    Number(Number, u8),
    /// One of a few words. If it's short, only its first three letters.
    Word(Word, bool),
    /// How far local time is ahead of UTC, such as `+02`, and the name of the time zone.
    Offset,
    Zone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Number {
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
    /// How many Sundays or Mondays there were in the year.
    SundayWeek,
    MondayWeek,
    IsoWeek,
    Hour,
    /// From 1 to 12.
    HalfHour,
    Minute,
    Second,
    /// After the second.
    Millis,
    Micros,
    Nanos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Word {
    Weekday,
    Month,
    /// `AM` or `PM`.
    HalfOfDay,
}

const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];

/// Reads a format. Everything that DuckDB has means the same, and `%F`, `%D` and `%R` are there as well.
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
            Some('y') => Piece::Number(Number::ShortYear, digits(2)),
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
            Some('g') => Piece::Number(Number::Millis, 3),
            Some('f') => Piece::Number(Number::Micros, 6),
            Some('n') => Piece::Number(Number::Nanos, 9),
            Some('a') => Piece::Word(Word::Weekday, true),
            Some('A') => Piece::Word(Word::Weekday, false),
            Some('b' | 'h') => Piece::Word(Word::Month, true),
            Some('B') => Piece::Word(Word::Month, false),
            Some('p') => Piece::Word(Word::HalfOfDay, false),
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
    let (moment, value) = (value.clone(), zones::local(value));
    let part = |piece: &Piece| match piece {
        // Without a time zone, it's the one of UTC, which has no name.
        Piece::Offset => Ok(if moment.ty.zone().is_some() { moment.clone().offset_text() } else { Expr::text(b"+00") }),
        Piece::Zone => Ok(Expr::text(moment.ty.zone().map_or("", Zone::name).as_bytes())),
        Piece::Text(text) => Ok(Expr::text(text.as_bytes())),
        Piece::Number(number, 0) => Ok(number_of(*number, value.clone())?),
        Piece::Number(number, digits) => Ok(Expr::padded(number_of(*number, value.clone())?, *digits)),
        Piece::Word(word, is_short) => word_of(*word, *is_short, value.clone()),
    };
    let text = types::concat(pieces.iter().map(part).collect::<Result<_>>()?)?;
    // One without any part of the date is a constant, but still null for null.
    if value.columns().is_empty() || !text.columns().is_empty() { Ok(text) } else { Ok(Expr::case(value.is_present(), text, Expr::null(Type::Text))) }
}

fn number_of(number: Number, value: Expr) -> Result<Expr> {
    let calculate = |op, value: Expr, constant: i64| types::with_constant(op, value, constant, Type::Int64);
    let part = |name: &str| days::part(name, value.clone());
    // The days before the first Sunday or Monday belong to week 0.
    let week = |weekday: Expr| Ok(calculate(Arithmetic::Floor, types::calculation(Arithmetic::Subtract, calculate(Arithmetic::Add, part("doy")?, 6), weekday, Type::Int64), 7));
    // Within the day, there's nothing negative anymore. A date is always at midnight, and may be too far away for a timestamp.
    let time = || if value.ty == Type::Date { types::long(0) } else { types::with_constant(Arithmetic::Modulo, types::timestamp(value.clone()), DAY, Type::Int64) };
    let of_time = |unit: i64, count: i64| {
        let units = calculate(Arithmetic::Floor, time(), unit);
        if unit * count == DAY { units } else { calculate(Arithmetic::Modulo, units, count) }
    };
    match number {
        Number::Year => part("year"),
        Number::ShortYear => types::absolute(calculate(Arithmetic::Remainder, part("year")?, 100)),
        Number::IsoYear => part("isoyear"),
        Number::Month => part("month"),
        Number::Day => part("day"),
        Number::DayOfYear => part("doy"),
        Number::Weekday => part("dow"),
        Number::IsoWeekday => part("isodow"),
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
        Number::Millis => Ok(of_time(SECOND / 1000, 1000)),
        Number::Micros => Ok(calculate(Arithmetic::Modulo, time(), SECOND)),
        Number::Nanos if value.ty == Type::TimestampNs => Ok(calculate(Arithmetic::Modulo, value.clone(), SECOND * 1000)),
        Number::Nanos => Ok(calculate(Arithmetic::Multiply, calculate(Arithmetic::Modulo, time(), SECOND), 1000)),
    }
}

/// `dayname`, `monthname` and so on.
pub fn word_of(word: Word, is_short: bool, value: Expr) -> Result<Expr> {
    let text = |word: &str| Expr::text(&word.as_bytes()[..if is_short { 3 } else { word.len() }]);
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
        Word::HalfOfDay => one_of(types::with_constant(Arithmetic::Floor, number_of(Number::Hour, value)?, 12, Type::Int64), 0, &["AM", "PM"]),
    })
}
