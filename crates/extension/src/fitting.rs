//! Types that fit together: which one has the values of two others, and what can be converted.

use crate::{IntervalKind, SmallInt, Type};
use std::iter::successors;

/// The most digits of a decimal.
const MOST_DIGITS: u8 = 38;

/// The type of a value that can come from two places with these types, as in a `UNION`. That goes by DuckDB. `None` if there's none, or if both have structs or maps in them, because the fields of
/// these have to be found by their names.
pub fn common_type(left: Type, right: Type) -> Option<Type> {
    if left == right {
        return Some(left);
    }
    if left.is_float() || right.is_float() {
        let can_be_float = |ty: Type| ty.is_float() || digits(ty).is_some() || ty == Type::UInt64;
        let float = if [left, right].contains(&Type::Float64) { Type::Float64 } else { Type::Float32 };
        return (can_be_float(left) && can_be_float(right)).then_some(float);
    }
    Some(match (left, right) {
        (Type::Small(left), Type::Small(right)) => common_small(left, right),
        (Type::Small(small), other) | (other, Type::Small(small)) => return common_type(small.stored(), other),
        _ if is_moment(left) && is_moment(right) => match (left.zone().or(right.zone()), left.has_nanos() || right.has_nanos()) {
            (Some(zone), true) => Type::TimestampTzNs(zone),
            (Some(zone), false) => Type::TimestampTz(zone),
            (None, true) => Type::TimestampNs,
            // One of them isn't a date, because then they would be the same.
            (None, false) => Type::Timestamp,
        },
        (Type::Int32, Type::Int64) | (Type::Int64, Type::Int32) => Type::Int64,
        _ if left.is_time_of_day() && right.is_time_of_day() => Type::TimeNs,
        (Type::UInt64, other) | (other, Type::UInt64) => return common_type(Type::Decimal { digits: 20, scale: 0 }, other),
        // Any text can stay what it is, but not all of it is JSON.
        (Type::Text, Type::Json) | (Type::Json, Type::Text) => Type::Text,
        (Type::Text, Type::Blob) | (Type::Blob, Type::Text) => Type::Blob,
        // Most texts next to one stand for one.
        (Type::Text, Type::Uuid) | (Type::Uuid, Type::Text) => Type::Uuid,
        (Type::List(left), Type::List(right)) => return common_type(*left, *right).map(Type::list),
        (Type::Array((left, len)), Type::Array((right, other))) if len == other => return common_type(*left, *right).map(|of| Type::array(of, *len)),
        // With different lengths, or next to a list, it can have any. That's as with `vector(768)` in PostgreSQL.
        (Type::Array(_), Type::Array(_) | Type::List(_)) | (Type::List(_), Type::Array(_)) => return common_type(left.without_small(), right.without_small()),
        (Type::Interval(left), Type::Interval(right)) => Type::Interval(if [left, right].contains(&IntervalKind::Large) { IntervalKind::Large } else { IntervalKind::Parts }),
        _ => {
            let (left, right) = (digits(left)?, digits(right)?);
            let scale = left.1.max(right.1);
            Type::Decimal { digits: (scale + (left.0 - left.1).max(right.0 - right.1)).min(MOST_DIGITS), scale }
        }
    })
}

/// The smallest type that has all values of both.
fn common_small(left: SmallInt, right: SmallInt) -> Type {
    let holds = |ty: &SmallInt| [left, right].iter().all(|side| side.limits().min >= ty.limits().min && side.limits().max <= ty.limits().max);
    match [SmallInt::Int8, SmallInt::UInt8, SmallInt::Int16, SmallInt::UInt16, SmallInt::UInt32].into_iter().find(holds) {
        Some(small) => Type::Small(small),
        None if [left, right].contains(&SmallInt::UInt32) => Type::Int64,
        None => Type::Int32,
    }
}

/// How many digits a number needs as a decimal, and how many of them come after the point. [`Type::UInt64`] has none, because calculating with it takes some more.
pub fn digits(ty: Type) -> Option<(u8, u8)> {
    match ty {
        Type::Int32 => Some((10, 0)),
        Type::Int64 => Some((19, 0)),
        Type::Small(small) => digits(small.stored()),
        Type::Decimal { digits, scale } => Some((digits, scale)),
        _ => None,
    }
}

fn is_moment(ty: Type) -> bool {
    ty == Type::Date || ty.is_timestamp()
}

// ---- In files ----

/// The type of a column that has these types in two files. `None` if they are too different, or if they have structs or maps. Mostly that's the one of a `UNION`, but there are more pairs that
/// work: true and false can be next to numbers, and what has nothing else in common becomes text.
pub fn common_in_files(left: Type, right: Type) -> Option<Type> {
    let is_number = |ty: Type| matches!(ty, Type::Int32 | Type::Int64 | Type::UInt64 | Type::Small(_) | Type::Float32 | Type::Float64 | Type::Decimal { .. });
    match (left, right) {
        (Type::List(left), Type::List(right)) => common_in_files(*left, *right).map(Type::list),
        (Type::Text, _) | (_, Type::Text) => Some(Type::Text),
        (Type::Boolean, number) | (number, Type::Boolean) if is_number(number) => Some(number),
        _ => match common_type(left, right) {
            // With all digits, we couldn't read it from both. Hardly any file has numbers that need them, and those are an error.
            Some(Type::Decimal { digits: 19.., scale }) if !left.can_be_large() && !right.can_be_large() => Some(Type::Decimal { digits: 18, scale }),
            Some(ty) => Some(ty),
            None => [left, right].iter().all(|ty| can_convert(*ty, Type::Text)).then_some(Type::Text),
        },
    }
}

/// Whether the values of a column in a file can become those of another type, if they fit. The compiler has a cast for each of these, and a test that there's none for the others.
pub fn can_convert(from: Type, to: Type) -> bool {
    let within = |ty: Type| successors(Some(ty), |ty| match ty {
        Type::List(of) => Some(**of),
        Type::Array((of, _)) => Some(*of),
        _ => None,
    });
    let is_simple = |ty: &Type| !matches!(ty, Type::Struct(_) | Type::Map(_) | Type::Interval(_)) && !ty.can_be_large();
    let last = |ty: Type| within(ty).last().filter(is_simple).map(Type::without_small);
    // No list with one length can have another one.
    let fits = |(from, to): (Type, Type)| !matches!((from, to), (Type::Array((_, from)), Type::Array((_, to))) if from != to);
    within(from).count() == within(to).count() && within(from).zip(within(to)).all(fits) && last(from).zip(last(to)).is_some_and(|(from, to)| can_cast(from, to))
}

/// The same for single values. Small numbers are larger ones here.
fn can_cast(from: Type, to: Type) -> bool {
    use Type::*;
    let is_whole = |ty: Type| matches!(ty, Int32 | Int64);
    let is_number = |ty: Type| ty.is_float() || digits(ty).is_some() || ty == UInt64;
    match (from, to) {
        _ if from == to => true,
        (_, Text) | (Text, _) => true,
        (Blob, Uuid) | (Uuid, Blob) => true,
        (Blob, _) | (_, Blob) | (Uuid, _) | (_, Json) => false,
        // It's parsed.
        (Json, _) => true,
        (_, Uuid) => false,
        (Boolean, _) => is_number(to),
        (_, Boolean) => is_number(from),
        // A date is the number of days since 1970.
        (Date, _) if is_whole(to) => true,
        (_, Date) if is_whole(from) => true,
        (_, Time | TimeNs) => from.is_time_of_day() || from.is_timestamp(),
        _ => is_moment(from) && is_moment(to) || is_number(from) && is_number(to),
    }
}
