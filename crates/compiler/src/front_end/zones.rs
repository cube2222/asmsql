//! Timestamps with a time zone. They are moments in UTC, and their zone is always the one of the session. Everything that's about days goes by the local time there, which is a
//! timestamp without a zone:
//!
//! ```text
//! date_trunc('day', t) → from_local(date_trunc('day', to_local(t)))
//! t + INTERVAL '1 day 2 hours' → from_local(to_local(t) + INTERVAL '1 day') + INTERVAL '2 hours'
//! ```
//!
//! Hours and everything shorter go by the time that really passes, because there can be 23 or 25 of them in a day.

use super::{
    dates,
    days::{self, rounded_down},
    expression::{Scope, string},
    intervals::{Interval, product, sum},
    types::{self, calculation, constant, converted, is_moment, is_null, long, with_constant},
    unsupported,
};
use crate::{
    Arithmetic, Bounds, Comparison, Expr, Result, Type, Zone, ZoneFunction, ZoneKind,
    calendar::{DAY, SECOND},
};
use sqlparser::ast;

/// How many of the units of a timestamp are in a microsecond.
fn units(ty: Type) -> i64 {
    if ty.has_nanos() { 1000 } else { 1 }
}

/// A function of a timestamp. If the offset of the zone never changes, that's plain arithmetic.
fn in_zone(zone: Zone, kind: ZoneKind, value: Expr, ty: Type) -> Expr {
    let function = ZoneFunction { zone, kind, units: units(value.ty) };
    if is_null(&value) {
        return Expr::null(ty);
    }
    if let Some(result) = constant(&value).map(|time| function.apply(time)).filter(|result| ty.limits().contains(*result)) {
        return Expr::constant(result as i64, ty);
    }
    match (zone.only_offset().map(|offset| offset * function.units), kind) {
        (Some(0), ZoneKind::ToLocal | ZoneKind::ToUtc) => converted(value, ty),
        (Some(offset), ZoneKind::ToLocal) => with_constant(Arithmetic::Add, value, offset, ty),
        (Some(offset), ZoneKind::ToUtc) => with_constant(Arithmetic::Subtract, value, offset, ty),
        (Some(offset), ZoneKind::StartOf(unit)) => rounded_down(value, unit, long(-offset), ty),
        _ => Expr::in_zone(function, value, ty),
    }
}

/// The local time in a zone.
pub fn local_in(zone: Zone, moment: Expr) -> Expr {
    let ty = moment.ty.without_zone();
    in_zone(zone, ZoneKind::ToLocal, moment, ty)
}

/// The same in the zone of its type. Without one, it's a local time already.
pub fn local(value: Expr) -> Expr {
    match value.ty.zone() {
        Some(zone) => local_in(zone, value),
        None => value,
    }
}

/// The moment at which it's this time in a zone, for a timestamp without one. `session` is the zone of the result.
pub fn moment_in(zone: Zone, local: Expr, session: Zone) -> Expr {
    let ty = local.ty.in_zone(session);
    in_zone(zone, ZoneKind::ToUtc, local, ty)
}

fn moment(zone: Zone, local: Expr) -> Expr {
    moment_in(zone, local, zone)
}

/// `AT TIME ZONE`: the local time in a zone if it's a moment, and otherwise the other way around. A date is the midnight at its start.
pub fn at_time_zone(expr: &ast::Expr, zone: &str, value: &ast::Expr, scope: &mut dyn Scope) -> Result<Expr> {
    if string(value).is_some() {
        // PostgreSQL takes it as a moment, which is rarely what was meant.
        return unsupported(format!("`{expr}`, because `{value}` could be a local time or a moment. `TIMESTAMP {value}` and `TIMESTAMPTZ {value}` say which one it is"));
    }
    let (zone, value, session) = (named(zone)?, days::day(expr, value, scope)?, scope.around().context.zone);
    match value.ty {
        ty if ty.zone().is_some() => Ok(local_in(zone, value)),
        _ if is_null(&value) => Ok(Expr::null(Type::TimestampTz(session))),
        Type::Date => Ok(moment_in(zone, types::timestamp(value), session)),
        ty if is_moment(ty) => Ok(moment_in(zone, value, session)),
        ty => unsupported(format!("{ty} in a time zone")),
    }
}

pub fn named(zone: &str) -> Result<Zone> {
    Zone::named(zone).or_else(unsupported)
}

/// A function of a moment that goes by the local time in another zone than the one of the session.
pub fn in_other_zone(zone: Zone, value: Expr, session: Zone, calculate: impl FnOnce(Expr) -> Result<Expr>) -> Result<Expr> {
    let value = types::cast(value, Type::TimestampTz(session))?;
    let result = calculate(converted(value, Type::TimestampTz(zone)))?;
    Ok(converted(result, Type::TimestampTz(session)))
}

/// The same number, as a timestamp in UTC without a zone.
pub fn utc(value: Expr) -> Expr {
    let ty = value.ty.without_zone();
    converted(value, ty)
}

/// Between dates and timestamps, at least one of which has a zone. Without one, it's a local time.
pub fn cast(value: Expr, ty: Type) -> Expr {
    let without_zone = ty.without_zone();
    match (value.ty.zone(), ty.zone()) {
        (None, Some(zone)) => moment(zone, types::moment(value, without_zone)),
        (Some(_), None) => types::moment(local(value), ty),
        _ => converted(types::moment(utc(value), without_zone), ty),
    }
}

/// The same for each side of a comparison or a difference, so that both have a zone. Their units stay as they are, unless one is a date.
pub fn alike(sides: [Expr; 2]) -> [Expr; 2] {
    let zone = sides.iter().find_map(|side| side.ty.zone()).expect("one of them has a zone");
    sides.map(|side| {
        let ty = if side.ty.has_nanos() { Type::TimestampTzNs(zone) } else { Type::TimestampTz(zone) };
        types::moment_or_date(side, ty)
    })
}

pub fn arithmetic(op: Arithmetic, left: Expr, right: Expr) -> Result<Expr> {
    match (left.ty, op, right.ty) {
        (l, Arithmetic::Subtract, r) if is_moment(l) && is_moment(r) => {
            let [left, right] = alike([left, right]).map(|side| types::timestamp(utc(side)));
            Ok(calculation(op, left, right, Type::Interval))
        }
        (ty, Arithmetic::Add | Arithmetic::Subtract, Type::Interval) if ty.zone().is_some() => {
            Ok(calculation(op, left, product(right, long(units(ty)), Type::Int64), ty))
        }
        (Type::Interval, Arithmetic::Add, _) => arithmetic(op, right, left),
        (l, _, r) => unsupported(format!("calculating with {l} and {r}")),
    }
}

/// The last moment that isn't after this one, and where a new unit starts, which can be up to an hour long. It's in microseconds.
pub fn start_of(value: Expr, unit: i64) -> Expr {
    let zone = value.ty.zone().expect("it has one");
    let value = cast(value, Type::TimestampTz(zone));
    if unit == 1 { value } else { in_zone(zone, ZoneKind::StartOf(unit), value, Type::TimestampTz(zone)) }
}

/// The length of a part of a day with this name.
pub fn part_of_day(name: &str) -> Option<i64> {
    dates::Interval::unit(name)?.length().filter(|unit| *unit < DAY)
}

/// `extract(timezone FROM t)` and similar ones, about how far local time is ahead of UTC. `None` for any other part.
pub fn part_of_offset(name: &str, value: &Expr) -> Option<Expr> {
    let zone = value.ty.zone()?;
    let of_offset = |unit: i64, count: Option<i64>| {
        let offset = in_zone(zone, ZoneKind::Offset, value.clone(), Type::Int64);
        let units = with_constant(Arithmetic::Divide, offset, unit * self::units(value.ty), Type::Int64);
        count.map_or(units.clone(), |count| with_constant(Arithmetic::Remainder, units, count, Type::Int64))
    };
    Some(match name {
        "timezone" => of_offset(SECOND, None),
        "timezone_hour" => of_offset(3600 * SECOND, None),
        "timezone_minute" => of_offset(60 * SECOND, Some(60)),
        _ => return None,
    })
}

/// A moment some local months and days later, and then some time that really passes.
///
/// The days come after the months: if there's no such time after these, they go on from the later one, as in PostgreSQL and DuckDB.
pub fn moved(value: Expr, later: Interval, micros: Expr) -> Expr {
    let ty = value.ty;
    let only = |months: Expr, days: Expr| Interval { months, days, micros: Expr::constant(0, Type::Interval) };
    let has_both = [&later.months, &later.days].into_iter().all(|count| constant(count) != Some(0));
    let value = if has_both {
        moved_by(moved_by(value, only(later.months, long(0))), only(long(0), later.days))
    } else {
        moved_by(value, later)
    };
    sum(value, product(micros, long(units(ty)), Type::Int64), ty)
}

/// Some local months or days later. Without any, it stays the same, also if its local time comes twice.
fn moved_by(value: Expr, later: Interval) -> Expr {
    let zone = value.ty.zone().expect("it has one");
    let is_same = [&later.months, &later.days].into_iter().map(|count| types::against(Comparison::Eq, count.clone(), 0, 0).expect("it's a number")).reduce(types::and).expect("there are two");
    let is_same = is_same.simplified(&|_| Bounds::UNKNOWN);
    match constant(&is_same) {
        Some(1) => value,
        _ => types::either(is_same, value.clone(), moment(zone, days::moved(local(value), later))),
    }
}

/// The moment at which a part of time starts that a moment is in, given how to find that for a local time, and how long it is. Of parts that are shorter than a day, none of them
/// starts after the moment, even if the clock was set back since the start.
pub fn start_of_bucket(value: Expr, short: Option<i64>, start: impl FnOnce(Expr) -> Result<Expr>) -> Result<Expr> {
    let zone = value.ty.zone().expect("it has one");
    let value = cast(value, Type::TimestampTz(zone));
    let time = local(value.clone());
    let start = start(time.clone())?;
    let since = || calculation(Arithmetic::Subtract, value.clone(), calculation(Arithmetic::Subtract, time.clone(), start.clone(), Type::Int64), value.ty);
    if short.is_some_and(|length| length <= 3600 * SECOND) {
        return Ok(since());
    }
    let first = moment(zone, start.clone());
    if short.is_none() {
        return Ok(first);
    }
    let is_later = types::compare(Comparison::Gt, first.clone(), value.clone())?;
    Ok(types::either(is_later, since(), first))
}
