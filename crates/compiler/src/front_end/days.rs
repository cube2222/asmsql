//! Functions of dates and timestamps. All of them are arithmetic on days and microseconds, together with a few [functions](DateFunction) of the calendar.

use super::{
    dates::{self, part_name},
    expression::{Scope, alternatives, constant_text, expression, literal_of, string, text},
    formats::{self, Shape, Word},
    intervals::{self, Interval, Timed, is_zero, product, sum},
    number_formats,
    types::{self, calculation, constant, date, is_moment, length_of_day, long, timestamp, with_constant},
    unsupported, zones,
};
use crate::{
    Arithmetic, Comparison, Expr, Result, Type,
    calendar::{DAY, DateFunction, HOUR, MINUTE, SECOND},
};
use sqlparser::ast;

/// When the statement started.
pub fn now(scope: &dyn Scope) -> Expr {
    let context = scope.around().context;
    Expr::constant(context.now, Type::TimestampTz(context.zone))
}

/// `(start, end) OVERLAPS (start, end)`: whether both periods have something in common, without their ends. Instead of an end, there can be an interval, and both can also be in the other
/// order. A period without any length is a single moment. If an end is null, the result only is if it could make a difference.
pub fn overlaps(expr: &ast::Expr, periods: [&ast::Expr; 2], scope: &mut dyn Scope) -> Result<Expr> {
    let [ast::Expr::Tuple(first), ast::Expr::Tuple(second)] = periods else { return unsupported(expr) };
    let [[first_start, first_end], [second_start, second_end]] = [&first[..], &second[..]] else { return unsupported(expr) };
    let lengths = [first_end, second_end].map(|end| match intervals::timed(end, scope) {
        Ok(Timed::Interval(interval)) => Some(interval),
        _ => None,
    });
    let written = [Some(first_start), Some(first_end).filter(|_| lengths[0].is_none()), Some(second_start), Some(second_end).filter(|_| lengths[1].is_none())];
    let moments = alternatives(&written, scope)?;
    if let Some(other) = moments.iter().find(|moment| !types::is_null(moment) && !is_moment(moment.ty) && !moment.ty.is_time_of_day()) {
        return unsupported(format!("`{expr}` with {}, because it's about dates and times", other.ty));
    }
    let [first_start, first_end, second_start, second_end] = moments.try_into().expect("there are four");
    let [first, second] = lengths;
    // The earlier one comes first. If only one of them is there, it's the start.
    let in_order = |start: Expr, end: Expr, length: Option<Interval>| -> Result<[Expr; 2]> {
        let end = length.map_or(end, |length| moved(start.clone(), length));
        let [start, end] = types::alternatives(vec![Some(start), Some(end)])?.try_into().expect("there are two");
        let is_turned = types::compare(Comparison::Lt, end.clone(), start.clone())?;
        let last = Expr::case(start.clone().is_null(), Expr::null(end.ty), end.clone());
        Ok([Expr::case(is_turned.clone(), end.clone(), types::first_present(vec![start.clone(), end])), Expr::case(is_turned, start, last)])
    };
    let (first, second) = (in_order(first_start, first_end, first)?, in_order(second_start, second_end, second)?);
    let compare = |op, left: &Expr, right: &Expr| types::compare(op, left.clone(), right.clone());
    // Whether the later one starts before the other one ends, or null if one of the ends isn't there.
    let unknown = |end: &Expr| Expr::case(end.clone().is_null(), Expr::null(Type::Boolean), Expr::constant(0, Type::Boolean));
    let starts_within = |later: &[Expr; 2], earlier: &[Expr; 2]| -> Result<Expr> { Ok(types::or(compare(Comparison::Lt, &later[0], &earlier[1])?, unknown(&later[1]))) };
    let same = types::and(compare(Comparison::Eq, &first[1], &first[1])?, compare(Comparison::Eq, &second[1], &second[1])?);
    let result = Expr::case(compare(Comparison::Lt, &first[0], &second[0])?, starts_within(&second, &first)?, same);
    let result = Expr::case(compare(Comparison::Gt, &first[0], &second[0])?, starts_within(&first, &second)?, result);
    let is_missing = types::or(first[0].clone().is_null(), second[0].clone().is_null());
    Ok(Expr::case(is_missing, Expr::null(Type::Boolean), result))
}

/// A date or a timestamp, which can also be a string.
pub fn day(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = day_or_time(expr, value, scope)?;
    if value.ty.is_time_of_day() {
        return unsupported(format!("`{expr}` with TIME, because it's about dates and timestamps"));
    }
    Ok(value)
}

/// The same, or the time of a day.
fn day_or_time(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    let value = match string(value) {
        Some(text) => literal_of(text, Type::Timestamp)?,
        None => expression(value, scope)?,
    };
    match value.ty {
        ty if is_moment(ty) || ty.is_time_of_day() => Ok(value),
        _ if types::is_null(&value) => Ok(Expr::null(Type::Timestamp)),
        ty => unsupported(format!("`{expr}` with {ty}, because it's about dates and timestamps")),
    }
}

/// The same, but it can also be an interval.
fn day_or_interval(expr: &ast::Expr, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Timed> {
    if string(value).is_none() && let Timed::Interval(interval) = intervals::timed(value, scope)? {
        return Ok(Timed::Interval(interval));
    }
    let value = if string(value).is_some() { day(expr, value, scope)? } else { expression(value, scope)? };
    Ok(Timed::Value(value))
}

/// A function with this name, if there's one about dates.
pub fn function(expr: &ast::Expr, name: &str, arguments: &[ast::Expr], scope: &mut dyn Scope) -> Result<Expr> {
    let is_whole = |value: &Expr| matches!(value.ty, Type::Int32 | Type::Int64);
    match (name, arguments) {
        ("now" | "current_timestamp", []) => Ok(now(scope)),
        ("localtimestamp", []) => Ok(zones::local(now(scope))),
        ("localtime" | "current_time", []) => types::cast(now(scope), Type::Time),
        ("current_date" | "today", []) => types::cast(now(scope), Type::Date),
        ("date", [value]) => types::cast(expression(value, scope)?, Type::Date),
        ("date_part" | "datepart", [name, value]) if let Some(name) = constant_text(name) => extract(expr, &name, value, scope),
        (name, [value]) if is_part(name) => extract(expr, name, value, scope),
        ("date_trunc" | "datetrunc", [name, value]) if let Some(name) = constant_text(name) => match day_or_interval(expr, value, scope)? {
            Timed::Interval(interval) => interval.start_of(&name),
            Timed::Value(value) => start_of(&name, value),
        },
        ("date_trunc" | "datetrunc", [name, value, zone]) if let (Some(name), Some(zone)) = (constant_text(name), constant_text(zone)) => {
            zones::in_other_zone(zones::named(&zone)?, day(expr, value, scope)?, scope.around().context.zone, |value| start_of(&name, value))
        }
        ("timezone", [zone, value]) if let Some(zone) = constant_text(zone) => zones::at_time_zone(expr, &zone, value, scope),
        ("timezone" | "timezone_hour" | "timezone_minute", [value]) => extract(expr, name, value, scope),
        ("date_diff" | "datediff" | "date_sub" | "datesub", [name_of_part, start, end]) if let Some(part) = constant_text(name_of_part) => {
            let (start, end) = (day_or_time(expr, start, scope)?, day_or_time(expr, end, scope)?);
            let is_time = |value: &Expr| value.ty.is_time_of_day();
            if (is_time(&start) || is_time(&end)) && (zones::part_of_day(&part).is_none() || is_time(&start) != is_time(&end) && !types::is_null(&start) && !types::is_null(&end)) {
                return unsupported(format!("`{expr}` with {} and {}", start.ty, end.ty));
            }
            let (start, end) = (on_first_day(start), on_first_day(end));
            if name.ends_with("diff") { boundaries_between(&part, start, end) } else { units_between(&part, start, end) }
        }
        ("date_add", [value, interval]) => match (day(expr, value, scope)?, intervals::timed(interval, scope)?) {
            (value, Timed::Interval(interval)) => added(value, interval),
            // `date_add(day, 5)`
            (day, Timed::Value(days)) => types::arithmetic(Arithmetic::Add, day, days),
        },
        ("last_day", [value]) => Ok(last_of_month(date(zones::local(day(expr, value, scope)?)))),
        ("dayname", [value]) => formats::word_of(Word::Weekday, Shape::default(), zones::local(day(expr, value, scope)?)),
        ("monthname", [value]) => formats::word_of(Word::Month, Shape::default(), zones::local(day(expr, value, scope)?)),
        ("make_time", [hour, minute, second]) => {
            let (hour, minute, second) = (expression(hour, scope)?, expression(minute, scope)?, expression(second, scope)?);
            if !is_whole(&hour) || !is_whole(&minute) || !types::is_number(second.ty) && !second.ty.is_float() {
                return unsupported(expr);
            }
            // Of the first day, where 24:00 is the start of the next one.
            Ok(types::converted(with_time(Expr::constant(0, Type::Date), [hour, minute], second)?, Type::Time))
        }
        ("strftime", [first, second]) => {
            // The format can come first as well.
            let is_format = |value: &ast::Expr| constant_text(value).is_some_and(|text| text.contains('%'));
            let (value, format) = if is_format(first) && !is_format(second) { (second, first) } else { (first, second) };
            let value = day_or_time(expr, value, scope)?;
            match constant_text(format) {
                Some(format) => formats::formatted(value, &formats::pieces(&format)?),
                None if super::expression::is_null(format) => Ok(Expr::null(Type::Text)),
                None => unsupported(format!("`{expr}`, because the format isn't a constant")),
            }
        }
        ("to_char", [number, format]) if let Some(formatted) = number_formats::to_char(expr, number, format, scope) => formatted,
        ("to_char", [value, format]) => {
            let value = day_or_time(expr, value, scope)?;
            match constant_text(format) {
                Some(format) => formats::to_char(value, &format),
                None if super::expression::is_null(format) => Ok(Expr::null(Type::Text)),
                None => unsupported(format!("`{expr}`, because the format isn't a constant")),
            }
        }
        ("strptime" | "try_strptime" | "to_date" | "to_timestamp", [value, format]) => {
            let (value, session) = (text(expr, value, scope)?, scope.around().context.zone);
            let formats = match format {
                ast::Expr::Array(formats) if name.ends_with("strptime") => formats.elem.iter().map(constant_text).collect(),
                _ => constant_text(format).map(|format| vec![format]),
            };
            match (formats, name) {
                (None, "strptime" | "try_strptime") if super::expression::is_null(format) => Ok(Expr::null(Type::Timestamp)),
                (None, "to_date") if super::expression::is_null(format) => Ok(Expr::null(Type::Date)),
                (None, _) if super::expression::is_null(format) => Ok(Expr::null(Type::TimestampTz(session))),
                (None, _) => unsupported(format!("`{expr}`, because the format isn't a constant")),
                (Some(formats), "to_date") => formats::read_as(value, &formats[0], Type::Date),
                (Some(formats), "to_timestamp") => formats::read_as(value, &formats[0], Type::TimestampTz(session)),
                (Some(formats), _) => formats::parsed(value, &formats, name == "try_strptime", session),
            }
        }
        ("make_date", [days]) => match expression(days, scope)? {
            days if is_whole(&days) => types::cast(days, Type::Date),
            _ => unsupported(expr),
        },
        ("make_date", [year, month, day]) => {
            let numbers = [year, month, day].map(|part| expression(part, scope));
            let [year, month, day] = numbers;
            let parts = [year?, month?, day?];
            if parts.iter().all(is_whole) { from_parts(parts) } else { unsupported(expr) }
        }
        ("make_timestamptz", [parts @ .., zone]) if parts.len() == 6 && let Some(zone) = constant_text(zone) => {
            Ok(zones::moment_in(zones::named(&zone)?, function(expr, "make_timestamp", parts, scope)?, scope.around().context.zone))
        }
        ("make_timestamptz", [_, _, _, _, _, _]) => types::cast(function(expr, "make_timestamp", arguments, scope)?, Type::TimestampTz(scope.around().context.zone)),
        ("to_timestamp", [seconds]) => {
            let (seconds, ty) = (expression(seconds, scope)?, Type::TimestampTz(scope.around().context.zone));
            match seconds.ty {
                _ if types::is_null(&seconds) => Ok(Expr::null(ty)),
                Type::Int32 | Type::Int64 => Ok(types::from_units(seconds, SECOND, ty)),
                other if types::is_number(other) || other.is_float() => Ok(types::converted(micros_of(seconds)?, ty)),
                _ => unsupported(expr),
            }
        }
        ("make_timestamp", [year, month, day, hour, minute, second]) => {
            let [year, month, day, hour, minute] = [year, month, day, hour, minute].map(|part| expression(part, scope));
            let (day_parts, time_parts, second) = ([year?, month?, day?], [hour?, minute?], expression(second, scope)?);
            if !day_parts.iter().chain(&time_parts).all(is_whole) || !types::is_number(second.ty) && !second.ty.is_float() {
                return unsupported(expr);
            }
            with_time(from_parts(day_parts)?, time_parts, second)
        }
        ("epoch_ms" | "epoch_us" | "epoch_ns" | "make_timestamp" | "make_timestamp_ns", [value]) => match (name, day_or_interval(expr, value, scope)?) {
            // The other way around, from a number of units.
            ("epoch_ms", Timed::Value(count)) if is_whole(&count) => Ok(types::from_units(count, 1000, Type::Timestamp)),
            ("make_timestamp", Timed::Value(count)) if is_whole(&count) => Ok(types::from_units(count, 1, Type::Timestamp)),
            ("make_timestamp_ns", Timed::Value(count)) if is_whole(&count) => Ok(types::from_units(count, 1, Type::TimestampNs)),
            ("epoch_ms" | "epoch_us" | "epoch_ns", value) => units_since_1970(expr, value, match name {
                "epoch_ms" => 1_000_000,
                "epoch_us" => 1000,
                _ => 1,
            }),
            _ => unsupported(expr),
        },
        ("time_bucket" | "date_bin", [width, value, origin @ ..]) if origin.len() <= 1 => {
            let width = match string(width) {
                Some(_) => Timed::Interval(intervals::constant(&constant_text(width).expect("it's a string"))?),
                None => intervals::timed(width, scope)?,
            };
            let width = match width {
                Timed::Interval(width) => width.known(),
                Timed::Value(_) => None,
            };
            let Some(width) = width else { return unsupported(format!("`{expr}`, because the width isn't a constant")) };
            let value = day_or_time(expr, value, scope)?;
            if value.ty.is_time_of_day() {
                let value = types::as_time(value, Type::Time);
                let Some(length) = width.length().filter(|length| width.months == 0 && *length > 0 && origin.is_empty()) else { return unsupported(expr) };
                return Ok(rounded_down(value, length, long(0), Type::Time));
            }
            // Instead of a start, it can also have a time zone.
            if let [zone] = origin && let Some(zone) = constant_text(zone).and_then(|name| zones::named(&name).ok()) {
                return zones::in_other_zone(zone, value, scope.around().context.zone, |value| bucket(expr, width, value, None, name == "date_bin"));
            }
            let origin = origin.first().map(|origin| day_or_interval(expr, origin, scope)).transpose()?;
            let Some(zone) = value.ty.zone() else { return bucket(expr, width, value, origin, name == "date_bin") };
            // As in all others, everything is in UTC then, also days and months.
            let ty = Type::TimestampTz(zone);
            let utc = |value: Expr| types::cast(value, ty).map(zones::utc);
            let origin = origin.map(|origin| if let Timed::Value(origin) = origin { utc(origin).map(Timed::Value) } else { Ok(origin) }).transpose()?;
            Ok(types::converted(bucket(expr, width, utc(value)?, origin, name == "date_bin")?, ty))
        }
        _ => unsupported(expr),
    }
}

// ---- Parts ----

fn of_date(function: DateFunction, date: Expr) -> Expr {
    match constant(&date).map(|date| function.apply(date)) {
        Some(result) if Type::Date.limits().contains(result as i128) => Expr::constant(result, Expr::of_date(function, date).ty),
        _ => Expr::of_date(function, date),
    }
}

/// How many days it is after the last Monday.
pub fn after_monday(date: Expr) -> Expr {
    // 1970 began on a Thursday.
    with_constant(Arithmetic::Modulo, with_constant(Arithmetic::Add, date, 3, Type::Int64), 7, Type::Int64)
}

/// How many Mondays there were since some day, up to this one.
fn weeks(date: Expr) -> Expr {
    with_constant(Arithmetic::Floor, with_constant(Arithmetic::Add, date, 3, Type::Int64), 7, Type::Int64)
}

/// The Thursday of its week. A week belongs to the year that has most of its days, which is the one of its Thursday.
fn thursday(date: Expr) -> Expr {
    with_constant(Arithmetic::Multiply, weeks(date), 7, Type::Int64)
}

/// Whether `extract` has a function of its own with this name.
fn is_part(name: &str) -> bool {
    [
        "year", "quarter", "month", "week", "weekofyear", "day", "dayofmonth", "dayofweek", "weekday", "isodow", "dayofyear", "hour", "minute", "second", "millisecond", "microsecond", "isoyear", "decade", "century", "millennium",
        "epoch",
    ].contains(&name)
}

/// `extract`, or `date_part`. The result is a whole number, except for `epoch`.
pub fn extract(expr: &ast::Expr, name: &str, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    // `extract('year' FROM x)` works as well.
    let name = name.trim_matches('\'');
    match day_or_interval(expr, value, scope)? {
        Timed::Interval(interval) => interval.part(name),
        Timed::Value(value) => part(name, value),
    }
}

/// The time of a day as if it was on 1970-01-01. Others stay as they are.
fn on_first_day(value: Expr) -> Expr {
    match value.ty {
        Type::Time => types::converted(value, Type::Timestamp),
        Type::TimeNs => types::converted(value, Type::TimestampNs),
        _ => value,
    }
}

/// The same for a date, a timestamp, or the time of a day.
pub fn part(name: &str, value: Expr) -> Result<Expr> {
    if types::is_null(&value) {
        return Ok(Expr::null(if part_name(name) == "epoch" { Type::Float64 } else { Type::Int64 }));
    }
    if value.ty.is_time_of_day() {
        // 24:00 has an hour of its own.
        return match &part_name(name)[..] {
            "hour" => Ok(with_constant(Arithmetic::Floor, types::as_time(value, Type::Time), HOUR, Type::Int64)),
            "minute" | "second" | "millisecond" | "microsecond" | "epoch" => part(name, on_first_day(value)),
            _ => unsupported(format!("the {name} of {}", value.ty)),
        };
    }
    if !is_moment(value.ty) {
        return unsupported(format!("the {name} of {}", value.ty));
    }
    if value.ty.zone().is_some() {
        let name = part_name(name);
        return zones::part_of_offset(&name, &value).map_or_else(|| part(&name, if name == "epoch" { zones::utc(value) } else { zones::local(value) }), Ok);
    }
    let calculate = |op, value: Expr, constant: i64| with_constant(op, value, constant, Type::Int64);
    let of_day = |unit: i64, count: i64, value: Expr| calculate(Arithmetic::Modulo, calculate(Arithmetic::Floor, timestamp(value), unit), count);
    let year = |value: Expr| of_date(DateFunction::Year, date(value));
    // They start with the year 1, and the one before that is -1.
    let centuries = |value: Expr, years: i64| {
        let is_later = types::against(Comparison::Gt, year(value.clone()), 0, 0)?;
        types::arithmetic(Arithmetic::Add, centuries(year(value), years), types::cast(is_later, Type::Int64)?)
    };
    Ok(match &part_name(name)[..] {
        "millennium" => centuries(value, 1000)?,
        "century" => centuries(value, 100)?,
        "decade" => calculate(Arithmetic::Floor, year(value), 10),
        "year" => year(value),
        "isoyear" => of_date(DateFunction::Year, thursday(date(value))),
        "quarter" => calculate(Arithmetic::Floor, calculate(Arithmetic::Add, of_date(DateFunction::Month, date(value)), 2), 3),
        "month" => of_date(DateFunction::Month, date(value)),
        "day" => of_date(DateFunction::Day, date(value)),
        "doy" => of_date(DateFunction::DayOfYear, date(value)),
        // Sunday is 0, or 7.
        "dow" => calculate(Arithmetic::Modulo, calculate(Arithmetic::Add, date(value), 4), 7),
        "isodow" => calculate(Arithmetic::Add, after_monday(date(value)), 1),
        "week" => {
            let days_before = calculate(Arithmetic::Subtract, of_date(DateFunction::DayOfYear, thursday(date(value))), 1);
            calculate(Arithmetic::Add, calculate(Arithmetic::Floor, days_before, 7), 1)
        }
        "hour" => of_day(HOUR, 24, value),
        "minute" => of_day(MINUTE, 60, value),
        "second" => of_day(SECOND, 60, value),
        // Together with the seconds.
        "millisecond" => of_day(SECOND / 1000, 60_000, value),
        "microsecond" => of_day(1, MINUTE, value),
        "epoch" if value.ty == Type::TimestampNs => seconds(value, 1000 * SECOND)?,
        "epoch" => seconds(timestamp(value), SECOND)?,
        _ => return unsupported(format!("the `{name}` of a date")),
    })
}

/// How many of these years are over, where each one starts with a year such as 2001.
fn centuries(year: Expr, years: i64) -> Expr {
    with_constant(Arithmetic::Floor, with_constant(Arithmetic::Subtract, year, 1, Type::Int64), years, Type::Int64)
}

/// The number that stands for a value, in seconds with this many units.
pub fn seconds(value: Expr, unit: i64) -> Result<Expr> {
    // Unlike a cast, a sum with nothing is null for an infinite timestamp.
    let count = if value.ty.infinity().is_some() && constant(&value).is_none() { Expr::arithmetic(Arithmetic::Add, value, long(0), Type::Int64) } else { types::converted(value, Type::Int64) };
    types::quotient(types::cast(count, Type::Float64)?, types::float(unit as f64, Type::Float64))
}

/// A number of units with this many nanoseconds each, rounded down. For an interval, it's how long that is.
fn units_since_1970(expr: &ast::Expr, value: Timed, unit: i64) -> Result<Expr> {
    let value = match value {
        Timed::Interval(interval) => interval.length(),
        Timed::Value(value) if is_moment(value.ty) && value.ty.has_nanos() => return Ok(with_constant(Arithmetic::Floor, zones::utc(value), unit, Type::Int64)),
        Timed::Value(value) if is_moment(value.ty) => timestamp(zones::utc(value)),
        Timed::Value(_) => return unsupported(expr),
    };
    Ok(if unit < 1000 { with_constant(Arithmetic::Multiply, value, 1000, Type::Int64) } else { with_constant(Arithmetic::Floor, value, unit / 1000, Type::Int64) })
}

/// `date_trunc`: the start of the year, hour and so on. The result is always a timestamp in microseconds, as in DuckDB. That's
/// enough for all of them, and in nanoseconds, the first day would start before the first timestamp.
fn start_of(name: &str, value: Expr) -> Result<Expr> {
    if types::is_null(&value) {
        return Ok(Expr::null(if value.ty.is_time_of_day() { Type::Time } else { value.ty.zone().map_or(Type::Timestamp, Type::TimestampTz) }));
    }
    // As for timestamps, microseconds are enough for all of them.
    let value = types::as_time(value, Type::Time);
    if value.ty == Type::Time && let Some(unit) = zones::part_of_day(name) {
        return Ok(types::from_units(with_constant(Arithmetic::Floor, value, unit, Type::Int64), unit, Type::Time));
    }
    if !is_moment(value.ty) {
        return unsupported(format!("the start of the {name} of {}", value.ty));
    }
    if value.ty.zone().is_some() {
        return match zones::part_of_day(name) {
            Some(unit) => Ok(zones::start_of(value, unit)),
            None => zones::start_of_bucket(value, None, |value| start_of(name, value)),
        };
    }
    let of_day = |unit: i64, value: Expr| types::from_units(with_constant(Arithmetic::Floor, timestamp(value), unit, Type::Int64), unit, Type::Timestamp);
    // The first one starts this many months after the year 0.
    let of_months = |count: i64, first: i64, value: Expr| first_of_month(rounded_down(of_date(DateFunction::Months, date(value)), count, long(first), Type::Int64));
    Ok(match &part_name(name)[..] {
        "millennium" => timestamp(of_months(12_000, 12, value)),
        "century" => timestamp(of_months(1200, 12, value)),
        "decade" => timestamp(of_months(120, 0, value)),
        "year" => timestamp(of_date(DateFunction::StartOfYear, date(value))),
        "quarter" => timestamp(of_date(DateFunction::StartOfQuarter, date(value))),
        "month" => timestamp(of_date(DateFunction::StartOfMonth, date(value))),
        "week" => timestamp(with_constant(Arithmetic::Subtract, thursday(date(value)), 3, Type::Date)),
        "day" => timestamp(date(value)),
        "hour" => of_day(HOUR, value),
        "minute" => of_day(MINUTE, value),
        "second" => of_day(SECOND, value),
        "millisecond" => of_day(SECOND / 1000, value),
        "microsecond" => timestamp(value),
        _ => return unsupported(format!("`date_trunc` with `{name}`")),
    })
}

// ---- Months ----

/// Given its number, counted from the start of year 0.
fn first_of_month(month: Expr) -> Expr {
    of_date(DateFunction::FromMonths, month)
}

fn last_of_month(date: Expr) -> Expr {
    let next = first_of_month(with_constant(Arithmetic::Add, of_date(DateFunction::Months, date), 1, Type::Int64));
    with_constant(Arithmetic::Subtract, next, 1, Type::Date)
}

/// The same day of another month, or its last one if the month is too short for it.
fn day_in_month(date: Expr, month: Expr) -> Expr {
    let days = with_constant(Arithmetic::Subtract, of_date(DateFunction::Day, date), 1, Type::Int64);
    let same = calculation(Arithmetic::Add, first_of_month(month.clone()), days, Type::Int64);
    let next = first_of_month(with_constant(Arithmetic::Add, month, 1, Type::Int64));
    let last = with_constant(Arithmetic::Subtract, next, 1, Type::Int64);
    match constant(&same).zip(constant(&last)) {
        Some((same, last)) => long(same.min(last)),
        None => Expr::extreme(false, same, last),
    }
}

/// The same as [`moved`] for a query that calculates it. In all other engines, a date plus an interval is a timestamp, so that's an error if there's no timestamp for the
/// result. For short intervals, nobody needs that check.
pub fn added(value: Expr, later: Interval) -> Result<Expr> {
    let is_short = later.known().is_some_and(|known| known.months.abs() <= 12_000 && known.days.abs() <= 400_000);
    let moved = moved(value, later);
    if moved.ty != Type::Date || is_short || types::is_null(&moved) {
        return Ok(moved);
    }
    let last = (Type::Timestamp.limits().max / DAY) as i128;
    let day = types::converted(moved.clone(), Type::Int64);
    let is_beyond = types::against(Comparison::Gt, day.clone(), last, 0)?.or(types::against(Comparison::Lt, day, -last, 0)?).and(moved.clone().is_infinite().negated());
    types::unless(is_beyond, "a date plus an interval is out of range for timestamps", moved)
}

/// A date or timestamp plus an interval. A date stays one, unless the interval has a time. Only the result has to be in range, and not
/// what it would be after just the months.
pub fn moved(value: Expr, later: Interval) -> Expr {
    if types::is_null(&value) {
        return value;
    }
    let Interval { months, days, micros, .. } = later.next_to(value.ty);
    if value.ty.is_time_of_day() {
        // Without the days, it can't be too large. It goes on after midnight.
        let (ty, units) = (value.ty, if value.ty.has_nanos() { 1000 } else { 1 });
        let rest = product(with_constant(Arithmetic::Modulo, micros, DAY, Type::Int64), long(units), Type::Int64);
        let later = with_constant(Arithmetic::Modulo, calculation(Arithmetic::Add, value, rest, Type::Int64), units * DAY, ty);
        // Days and months make no difference, unless nobody knows how many there are.
        let is_unknown = [months, days].into_iter().filter(|count| constant(count).is_none()).map(Expr::is_null).reduce(Expr::or);
        return is_unknown.map_or(later.clone(), |is_unknown| types::either(is_unknown, Expr::null(ty), later));
    }
    if value.ty.zone().is_some() {
        return zones::moved(value, Interval::new(months, days, long(0)), micros);
    }
    let value = if !is_zero(&micros) && value.ty == Type::Date { timestamp(value) } else { value };
    let (ty, day) = (value.ty, length_of_day(value.ty).expect("it's a date or a timestamp"));
    let micros = product(micros, long(if ty == Type::TimestampNs { 1000 } else { 1 }), Type::Int64);
    if is_zero(&months) {
        let more = sum(product(days, long(day), Type::Int64), micros, Type::Int64);
        return sum(value, more, ty);
    }
    let date = date(value.clone());
    let with_months = match constant(&months).and_then(|months| i32::try_from(months).ok()) {
        Some(months) => of_date(DateFunction::AddMonths(months), date),
        None => {
            let month = calculation(Arithmetic::Add, of_date(DateFunction::Months, date.clone()), months, Type::Int64);
            types::converted(day_in_month(date, month), Type::Date)
        }
    };
    if ty == Type::Date {
        return sum(with_months, days, ty);
    }
    let floor = |value: Expr| with_constant(Arithmetic::Floor, value, day, Type::Int64);
    let rest = |value: Expr| with_constant(Arithmetic::Modulo, value, day, Type::Int64);
    let mut date = sum(with_months, sum(days, floor(micros.clone()), Type::Int64), Type::Int64);
    let (more, mut time) = (rest(micros), rest(value));
    if !is_zero(&more) {
        // It can be on the next day.
        time = sum(time, more, Type::Int64);
        date = sum(date, floor(time.clone()), Type::Int64);
        time = rest(time);
    }
    // Counted from noon, because the first timestamp in nanoseconds is after midnight.
    let half_days = with_constant(Arithmetic::Add, with_constant(Arithmetic::Multiply, date, 2, Type::Int64), 1, Type::Int64);
    calculation(Arithmetic::Add, types::from_units(half_days, day / 2, ty), with_constant(Arithmetic::Subtract, time, day / 2, Type::Int64), ty)
}

// ---- Differences ----

/// The one that comes first, and the other one. Both are null, or their difference is, if one of them is.
fn in_order(start: Expr, end: Expr) -> Result<(Expr, [Expr; 2])> {
    let is_forward = types::compare(Comparison::Le, start.clone(), end.clone())?;
    let pick = |then: &Expr, otherwise: &Expr| types::either(is_forward.clone(), then.clone(), otherwise.clone());
    let both = [pick(&start, &end), pick(&end, &start)];
    Ok((is_forward, both))
}

/// The number, or its negative if the condition is false. The number is only in there once, because it can be a lot to plan.
fn signed(is_positive: Expr, number: Expr, ty: Type) -> Expr {
    calculation(Arithmetic::Multiply, number, types::either(is_positive, long(1), long(-1)), ty)
}

fn with_same_unit(start: Expr, end: Expr) -> [Expr; 2] {
    if [start.ty, end.ty] == [Type::Date; 2] { [start, end] } else { [timestamp(start), timestamp(end)] }
}

fn time_of_day(value: Expr) -> Expr {
    if value.ty == Type::Date { long(0) } else { with_constant(Arithmetic::Modulo, value, DAY, Type::Int64) }
}

/// `date_diff`: how often a new year, month, hour and so on starts between the two. If the second one is earlier, it's negative.
fn boundaries_between(name: &str, start: Expr, end: Expr) -> Result<Expr> {
    if start.ty.zone().or(end.ty.zone()).is_some() {
        let [start, end] = zones::alike([start, end]);
        let Some(unit) = zones::part_of_day(name) else { return boundaries_between(name, zones::local(start), zones::local(end)) };
        let [start, end] = [start, end].map(|value| zones::utc(zones::start_of(value, unit)));
        return Ok(with_constant(Arithmetic::Divide, calculation(Arithmetic::Subtract, end, start, Type::Int64), unit, Type::Int64));
    }
    let [start, end] = with_same_unit(start, end);
    if part_name(name) == "week" {
        // Unlike for all other parts, it doesn't matter where one starts, as in DuckDB: these are whole seven days, and the time of day doesn't count.
        let days = calculation(Arithmetic::Subtract, date(end), date(start), Type::Int64);
        return Ok(with_constant(Arithmetic::Divide, days, 7, Type::Int64));
    }
    // A number that grows by 1 whenever another one starts.
    let count: Box<dyn Fn(Expr) -> Expr> = match &part_name(name)[..] {
        "millennium" => Box::new(|value| centuries(of_date(DateFunction::Year, date(value)), 1000)),
        "century" => Box::new(|value| centuries(of_date(DateFunction::Year, date(value)), 100)),
        "decade" => Box::new(|value| with_constant(Arithmetic::Floor, of_date(DateFunction::Year, date(value)), 10, Type::Int64)),
        "year" => Box::new(|value| of_date(DateFunction::Year, date(value))),
        "isoyear" => Box::new(|value| of_date(DateFunction::Year, thursday(date(value)))),
        "quarter" => Box::new(|value| with_constant(Arithmetic::Floor, of_date(DateFunction::Months, date(value)), 3, Type::Int64)),
        "month" => Box::new(|value| of_date(DateFunction::Months, date(value))),
        "day" | "dow" | "isodow" | "doy" => Box::new(date),
        // Each day has the same number of them.
        _ if start.ty == Type::Date => return units_between(name, start, end),
        _ => {
            let unit = dates::Interval::unit(name).and_then(dates::Interval::length);
            let Some(unit) = unit else { return unsupported(format!("the difference in `{name}` of two dates")) };
            Box::new(move |value| with_constant(Arithmetic::Floor, value, unit, Type::Int64))
        }
    };
    Ok(calculation(Arithmetic::Subtract, count(end), count(start), Type::Int64))
}

/// `date_sub`: how many whole years, months, hours and so on there are between the two.
fn units_between(name: &str, start: Expr, end: Expr) -> Result<Expr> {
    if start.ty.zone().or(end.ty.zone()).is_some() {
        let time = if zones::part_of_day(name).is_some() { zones::utc } else { zones::local };
        let [start, end] = zones::alike([start, end]).map(time);
        return units_between(name, start, end);
    }
    let [start, end] = with_same_unit(start, end);
    let Some(unit) = dates::Interval::unit(name) else { return unsupported(format!("the difference in `{name}` of two dates")) };
    if unit.months == 0 {
        let unit = unit.length().expect("it has no months");
        let difference = |ty| calculation(Arithmetic::Subtract, end.clone(), start.clone(), ty);
        return Ok(match start.ty {
            Type::Date if unit < DAY => with_constant(Arithmetic::Multiply, difference(Type::Int64), DAY / unit, Type::Int64),
            Type::Date => with_constant(Arithmetic::Divide, difference(Type::Int64), unit / DAY, Type::Int64),
            _ => with_constant(Arithmetic::Divide, difference(Type::Int64), unit, Type::Int64),
        });
    }
    let (is_forward, [first, last]) = in_order(start, end)?;
    let [first_month, last_month] = [&first, &last].map(|value| of_date(DateFunction::Months, date(value.clone())));
    let months = calculation(Arithmetic::Subtract, last_month.clone(), first_month, Type::Int64);
    // The last one of these is only over if it's the same day by now, or the last one of the month, at the same time.
    let same_day = day_in_month(date(first.clone()), last_month);
    let days = calculation(Arithmetic::Subtract, same_day, date(last.clone()), Type::Int64);
    let missing = sum(product(days, long(DAY), Type::Int64), calculation(Arithmetic::Subtract, time_of_day(first), time_of_day(last), Type::Int64), Type::Int64);
    let is_missing = types::cast(types::against(Comparison::Gt, missing, 0, 0)?, Type::Int64)?;
    let months = calculation(Arithmetic::Subtract, months, is_missing, Type::Int64);
    Ok(signed(is_forward, with_constant(Arithmetic::Divide, months, unit.months, Type::Int64), Type::Int64))
}

/// `age`: whole months, and what's left of the time between the two. As in PostgreSQL and DuckDB, that's counted from the earlier one, whose month says how many days a
/// month has.
pub fn age(end: Expr, start: Expr) -> Interval {
    let [start, end] = with_same_unit(zones::local(start), zones::local(end));
    let (is_forward, [first, last]) = in_order(start, end).expect("both have the same type");
    let of = |function: DateFunction, value: &Expr| of_date(function, date(value.clone()));
    let difference = |function: DateFunction| calculation(Arithmetic::Subtract, of(function, &last), of(function, &first), Type::Int64);
    let time = calculation(Arithmetic::Subtract, time_of_day(last.clone()), time_of_day(first.clone()), Type::Int64);
    let micros = sum(product(difference(DateFunction::Day), long(DAY), Type::Int64), time, Type::Int64);
    let is_missing = types::against(Comparison::Lt, micros.clone(), 0, 0).expect("it's a number");
    let next = first_of_month(with_constant(Arithmetic::Add, of(DateFunction::Months, &first), 1, Type::Int64));
    let days_in_month = calculation(Arithmetic::Subtract, next, of(DateFunction::StartOfMonth, &first), Type::Int64);
    let more = types::either(is_missing.clone(), product(days_in_month, long(DAY), Type::Int64), long(0));
    let one = types::cast(is_missing, Type::Int64).expect("it's a boolean");
    let months = calculation(Arithmetic::Subtract, difference(DateFunction::Months), one, Type::Int64);
    let micros = signed(is_forward.clone(), sum(micros, more, Type::Int64), Type::Int64);
    let [days, rest] = [Arithmetic::Divide, Arithmetic::Remainder].map(|op| with_constant(op, micros.clone(), DAY, Type::Int64));
    Interval::of_same_values(signed(is_forward, months, Type::Int64), days, rest).with_days_and_time(micros)
}

// ---- From parts ----

/// `make_date`. As for `extract`, the year before 1 is 0.
fn from_parts([year, month, day]: [Expr; 3]) -> Result<Expr> {
    if [&year, &month, &day].into_iter().any(types::is_null) {
        return Ok(Expr::null(Type::Date));
    }
    let number = calculation(Arithmetic::Add, with_constant(Arithmetic::Multiply, year, 12, Type::Int64), with_constant(Arithmetic::Subtract, month.clone(), 1, Type::Int64), Type::Int64);
    let first = first_of_month(number.clone());
    let next = first_of_month(with_constant(Arithmetic::Add, number, 1, Type::Int64));
    let count = calculation(Arithmetic::Subtract, next, first.clone(), Type::Int64);
    let is_outside = |value: &Expr, last: Expr| -> Result<Expr> { Ok(types::against(Comparison::Lt, value.clone(), 1, 0)?.or(types::compare(Comparison::Gt, value.clone(), last)?)) };
    let is_wrong = is_outside(&month, long(12))?.or(is_outside(&day, count)?);
    let date = calculation(Arithmetic::Add, first, with_constant(Arithmetic::Subtract, day, 1, Type::Int64), Type::Date);
    types::unless(is_wrong, "there's no such date", date)
}

/// A number of seconds in microseconds, rounded to the closest one.
fn micros_of(seconds: Expr) -> Result<Expr> {
    types::cast(types::arithmetic(Arithmetic::Multiply, seconds, Expr::constant(SECOND, Type::Int32))?, Type::Int64)
}

/// With a time, where the seconds can have digits after the point. As in PostgreSQL and DuckDB, there can be 60 of them, and 24:00 is the start of the next day.
fn with_time(date: Expr, [hour, minute]: [Expr; 2], second: Expr) -> Result<Expr> {
    if [&date, &hour, &minute, &second].into_iter().any(types::is_null) {
        return Ok(Expr::null(Type::Timestamp));
    }
    let micros = match second.ty {
        Type::Int32 | Type::Int64 => with_constant(Arithmetic::Multiply, second, SECOND, Type::Int64),
        _ => micros_of(second)?,
    };
    let is_outside = |value: &Expr, last: i64| -> Result<Expr> { Ok(types::against(Comparison::Lt, value.clone(), 0, 0)?.or(types::against(Comparison::Gt, value.clone(), last as i128, 0)?)) };
    let time = [(&hour, HOUR), (&minute, MINUTE)].into_iter().fold(micros.clone(), |time, (part, unit)| {
        calculation(Arithmetic::Add, time, with_constant(Arithmetic::Multiply, part.clone(), unit, Type::Int64), Type::Int64)
    });
    let is_wrong = is_outside(&hour, 24)?.or(is_outside(&minute, 59)?).or(is_outside(&micros, MINUTE)?).or(types::against(Comparison::Gt, time.clone(), DAY as i128, 0)?);
    types::unless(is_wrong, "there's no such time", calculation(Arithmetic::Add, timestamp(date), time, Type::Timestamp))
}

// ---- Buckets ----

/// The last start that isn't after the value, if there's one at `origin`, and one after each `width`.
pub fn rounded_down(value: Expr, width: i64, origin: Expr, ty: Type) -> Expr {
    // The first one after 0 does as well if it's known, and with that, nothing overflows.
    let origin = constant(&origin).map_or(origin, |origin| long(origin.rem_euclid(width)));
    if is_zero(&origin) {
        return with_constant(Arithmetic::Multiply, with_constant(Arithmetic::Floor, value, width, Type::Int64), width, ty);
    }
    let after = calculation(Arithmetic::Subtract, value, origin.clone(), Type::Int64);
    let start = with_constant(Arithmetic::Multiply, with_constant(Arithmetic::Floor, after, width, Type::Int64), width, Type::Int64);
    calculation(Arithmetic::Add, start, origin, ty)
}

/// `time_bucket`, or `date_bin`: the start of the part of time with this width that a value is in.
fn bucket(expr: &ast::Expr, width: dates::Interval, value: Expr, origin: Option<Timed>, is_bin: bool) -> Result<Expr> {
    /// A Monday, for `time_bucket`. `date_bin` starts with 1970.
    const FIRST_MONDAY: i64 = 10_959;
    const FIRST_MONTH: i64 = 2000 * 12;
    let origin = origin.map(|origin| if let Timed::Value(origin) = origin { Timed::Value(zones::local(origin)) } else { origin });
    let (default, default_month) = if is_bin { (0, 1970 * 12) } else { (FIRST_MONDAY, FIRST_MONTH) };
    if value.ty.zone().is_some() {
        // By the local time in the zone that's asked for.
        let short = width.length().filter(|length| length % DAY != 0);
        // Most of them start with 1970 as well, and then it's like `date_trunc`, also for filters.
        let as_unit = short.filter(|length| (1..=HOUR).contains(length) && default * DAY % length == 0);
        return match as_unit {
            Some(unit) => Ok(zones::start_of(value, unit)),
            None => zones::start_of_bucket(value, short, |value| bucket(expr, width, value, None, is_bin)),
        };
    }
    if width.months != 0 {
        let origin = match origin {
            Some(Timed::Value(origin)) if !is_bin => of_date(DateFunction::Months, date(origin)),
            None => long(default_month),
            _ => return unsupported(format!("`{expr}`, because months can't start in between")),
        };
        if width.months < 0 || width.days != 0 || width.micros != 0 {
            return unsupported(format!("`{expr}`, because the width has to be more than nothing, and either in months or in smaller units"));
        }
        let is_date = value.ty == Type::Date;
        let start = first_of_month(rounded_down(of_date(DateFunction::Months, date(value)), width.months, origin, Type::Int64));
        return Ok(if is_date && !is_bin { start } else { timestamp(start) });
    }
    let Some(length) = width.length().filter(|length| *length > 0) else { return unsupported(format!("`{expr}`, because the width has to be more than nothing")) };
    let origin = match origin {
        Some(Timed::Value(origin)) => origin,
        // It says how much later all of them start.
        Some(Timed::Interval(later)) if !is_bin && !later.has_months() => moved(Expr::constant(default * DAY, Type::Timestamp), later),
        None => Expr::constant(default, Type::Date),
        _ => return unsupported(expr),
    };
    // Dates stay dates if nothing starts within a day.
    let starts_with_day = origin.ty == Type::Date || constant(&origin).is_some_and(|origin| origin % DAY == 0);
    if value.ty == Type::Date && !is_bin && length % DAY == 0 && starts_with_day {
        return Ok(rounded_down(value, length / DAY, date(origin), Type::Date));
    }
    Ok(rounded_down(timestamp(value), length, timestamp(origin), Type::Timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each of its parts is calculated from the others, so it's easy to have everything in there many times. Planning takes longer with every copy.
    #[test]
    fn age_has_few_copies() {
        fn size(expr: &Expr) -> usize {
            1 + expr.parts().into_iter().map(size).sum::<usize>()
        }
        let [end, start] = [0, 1].map(|number| Expr::column(number, Type::Timestamp));
        let size = size(&age(end, start).value().unwrap());
        assert!(size < 500, "it has {size} parts");
    }
}
