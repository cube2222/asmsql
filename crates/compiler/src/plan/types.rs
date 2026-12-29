//! What values mean, and how they are stored.

use super::Bounds;
use crate::{Zone, calendar, unsigned};
use backend::floats::{narrowed, widened};
use std::{fmt, sync::Mutex};

/// How the values of a column are stored. That's all that generated code knows about them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnType {
    Int32,
    Int64,
    /// Two numbers with 64 bits, see [`Text`](crate::Text).
    Text,
}

impl ColumnType {
    /// The size of a value in bytes.
    pub fn width(self) -> usize {
        match self {
            ColumnType::Int32 => 4,
            ColumnType::Int64 => 8,
            ColumnType::Text => 16,
        }
    }

    /// The smallest number, for each of the two if it's text.
    pub fn min(self) -> i64 {
        match self {
            ColumnType::Int32 => i32::MIN as i64,
            ColumnType::Int64 | ColumnType::Text => i64::MIN,
        }
    }

    pub fn max(self) -> i64 {
        match self {
            ColumnType::Int32 => i32::MAX as i64,
            ColumnType::Int64 | ColumnType::Text => i64::MAX,
        }
    }

    /// The bits of a float that is infinite, if it's stored like this.
    pub fn infinity(self) -> i64 {
        match self {
            ColumnType::Int32 => f32::INFINITY.to_bits() as i64,
            ColumnType::Int64 => f64::INFINITY.to_bits() as i64,
            ColumnType::Text => unreachable!("floats aren't text"),
        }
    }
}

/// What a value means. Each one is an integer to generated code, or two of them if it's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    /// 1 for true, and 0 for false.
    Boolean,
    Int32,
    Int64,
    /// A number without a sign, minus 2^63. So the smallest number stands for 0, and they are in the same order. What calculates with them is in `front_end/unsigned.rs`.
    UInt64,
    /// The number of days since 1970-01-01.
    Date,
    /// The number of microseconds since then, without a time zone.
    Timestamp,
    /// The number of nanoseconds, which is only possible from 1677 to 2262.
    TimestampNs,
    /// A moment in UTC, as the number of microseconds. It's shown as the local time in this zone, which is the one of the session. Functions of dates go by that, too.
    TimestampTz(Zone),
    /// The same in nanoseconds.
    TimestampTzNs(Zone),
    /// The time of a day, as the number of microseconds since midnight. As in PostgreSQL and DuckDB, 24:00 is one as well, and comes after all others.
    Time,
    /// The same in nanoseconds.
    TimeNs,
    /// An amount of time. While planning, its months, its days and its time are three expressions, but most values only need a single number.
    Interval(IntervalKind),
    /// The number without its point, which has `scale` digits after it. Columns have at most 18 digits
    /// in total. Results can have up to 38, but we only support those that fit in 64 bits.
    Decimal { digits: u8, scale: u8 },
    /// The bits of a float.
    Float32,
    Float64,
    Text,
    /// Any value in JSON, as text. It's compared, sorted and grouped as that, so `1` and `1.0` are different.
    Json,
    /// A decimal that can need more than 64 bits. See [`large`](crate::large) for how it's stored. To the outside, it's the same type as the other one.
    LargeDecimal { digits: u8, scale: u8 },
    /// Values of another type. See [`text::list`](crate::text::list) for how they are stored. Equal types share the same address.
    List(&'static Type),
}

/// How an interval is stored, and what its numbers mean. Two of different kinds can have the same length, and are equal then.
///
/// The kind only depends on how the value is written in the query, so it's known before anything else, and nothing looks at it while the query runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IntervalKind {
    /// Its length in microseconds, in which all whole days are days, and the rest is time: `t - u`, `n * INTERVAL '1 day'`. So both have the same sign.
    Days,
    /// The same between two moments with a time zone. Next to a moment, it's time that really passes, and not a number of local days, so that `t + (u - t)` is `u`.
    Passed,
    /// Its length in microseconds, which is only time: `n * INTERVAL '1 hour'`, or `26:00:00`.
    Time,
    /// Months, days and time, which is stored [like a text](crate::intervals): `INTERVAL '1 month'`, or `1 day -02:00:00`.
    Parts,
}

impl Type {
    pub fn stored(self) -> ColumnType {
        match self {
            Type::Boolean | Type::Int32 | Type::Date | Type::Float32 => ColumnType::Int32,
            Type::Decimal { digits, .. } if digits <= 9 => ColumnType::Int32,
            Type::Int64 | Type::UInt64 | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) | Type::Time | Type::TimeNs | Type::Decimal { .. } | Type::Float64 => ColumnType::Int64,
            Type::Interval(kind) if kind != IntervalKind::Parts => ColumnType::Int64,
            Type::Text | Type::Json | Type::List(_) | Type::Interval(_) | Type::LargeDecimal { .. } => ColumnType::Text,
        }
    }

    /// Of values with a type.
    pub fn list(of: Type) -> Type {
        // There are only a few different ones, even if a process runs for a long time.
        static KNOWN: Mutex<Vec<&Type>> = Mutex::new(vec![]);
        let mut known = KNOWN.lock().unwrap();
        let of = known.iter().copied().find(|known| **known == of).unwrap_or_else(|| {
            known.push(Box::leak(Box::new(of)));
            known.last().expect("it was just added")
        });
        Type::List(of)
    }

    /// The time zone of a timestamp that has one.
    pub fn zone(self) -> Option<Zone> {
        if let Type::TimestampTz(zone) | Type::TimestampTzNs(zone) = self { Some(zone) } else { None }
    }

    /// A timestamp with the same unit, but without a zone. All others stay as they are.
    pub fn without_zone(self) -> Type {
        match self {
            Type::TimestampTz(_) => Type::Timestamp,
            Type::TimestampTzNs(_) => Type::TimestampNs,
            other => other,
        }
    }

    /// The other way around, also if it has another zone.
    pub fn in_zone(self, zone: Zone) -> Type {
        match self.without_zone() {
            Type::Timestamp => Type::TimestampTz(zone),
            Type::TimestampNs => Type::TimestampTzNs(zone),
            other => other,
        }
    }

    /// With this zone for all timestamps that have one, also in lists.
    pub fn with_other_zone(self, zone: Zone) -> Type {
        match self {
            Type::List(of) => Type::list(of.with_other_zone(zone)),
            _ if self.zone().is_some() => self.in_zone(zone),
            _ => self,
        }
    }

    pub fn has_nanos(self) -> bool {
        matches!(self, Type::TimestampNs | Type::TimestampTzNs(_) | Type::TimeNs)
    }

    pub fn is_time_of_day(self) -> bool {
        matches!(self, Type::Time | Type::TimeNs)
    }

    /// Whether it's text that functions of text are for. Lists are only stored like it.
    pub fn is_string(self) -> bool {
        matches!(self, Type::Text | Type::Json)
    }

    pub fn is_float(self) -> bool {
        matches!(self, Type::Float32 | Type::Float64)
    }

    /// Whether it's stored as text.
    pub fn is_text(self) -> bool {
        self.stored() == ColumnType::Text
    }

    /// How many digits come after the point.
    pub fn scale(self) -> u8 {
        if let Type::Decimal { scale, .. } | Type::LargeDecimal { scale, .. } = self { scale } else { 0 }
    }

    /// Whether the numbers of its values are also in the order of the values.
    pub(super) fn has_order(self) -> bool {
        !self.is_float() && !self.is_text()
    }

    /// The numbers that it can have.
    pub fn limits(self) -> Bounds {
        let symmetric = |max: i64| Bounds::new(-max, max);
        match self {
            Type::Boolean => Bounds::new(0, 1),
            // The two around it stand for infinity in DuckDB.
            Type::Date => symmetric(i32::MAX as i64 - 1),
            // The same goes for these. The smallest one is at midnight, so cutting off the time of day is always possible.
            Type::Timestamp | Type::TimestampTz(_) => Bounds::new(-(i64::MAX / calendar::DAY) * calendar::DAY, i64::MAX - 1),
            Type::TimestampNs | Type::TimestampTzNs(_) => symmetric(i64::MAX - 1),
            Type::Time => Bounds::new(0, calendar::DAY),
            Type::TimeNs => Bounds::new(0, 1000 * calendar::DAY),
            Type::Decimal { digits: digits @ ..=18, .. } => symmetric(10i64.pow(digits as u32) - 1),
            _ => Bounds::new(self.stored().min(), self.stored().max()),
        }
    }
}

impl Type {
    /// What DuckDB calls it.
    pub fn name(self) -> String {
        match self {
            Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } => format!("DECIMAL({digits},{scale})"),
            Type::TimestampTz(_) => "TIMESTAMP WITH TIME ZONE".into(),
            Type::List(of) => format!("{}[]", of.name()),
            _ => self.to_string(),
        }
    }
}

/// As in SQL.
impl fmt::Display for Type {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Type::Boolean => write!(f, "BOOLEAN"),
            Type::Int32 => write!(f, "INTEGER"),
            Type::Int64 => write!(f, "BIGINT"),
            Type::UInt64 => write!(f, "UBIGINT"),
            Type::Date => write!(f, "DATE"),
            Type::Timestamp => write!(f, "TIMESTAMP"),
            Type::TimestampNs => write!(f, "TIMESTAMP_NS"),
            Type::Time => write!(f, "TIME"),
            Type::TimeNs => write!(f, "TIME_NS"),
            Type::TimestampTz(_) => write!(f, "TIMESTAMPTZ"),
            Type::TimestampTzNs(_) => write!(f, "TIMESTAMPTZ_NS"),
            Type::Interval(_) => write!(f, "INTERVAL"),
            Type::Decimal { digits, scale } | Type::LargeDecimal { digits, scale } => write!(f, "DECIMAL({digits}, {scale})"),
            Type::Float32 => write!(f, "FLOAT"),
            Type::Float64 => write!(f, "DOUBLE"),
            Type::Text => write!(f, "VARCHAR"),
            Type::Json => write!(f, "JSON"),
            Type::List(of) => write!(f, "{of}[]"),
        }
    }
}

/// See [`ExprKind::FloatOrder`]. Takes the bits of a float that's stored like this.
pub fn float_order(bits: i64, ty: ColumnType) -> i64 {
    // The first bit is the sign.
    let (size, infinity) = (bits & ty.max(), ty.infinity());
    match size {
        _ if size > infinity => infinity + 1,
        _ if bits < 0 => -size,
        _ => size,
    }
}

/// The closest float to it.
pub fn power_of_ten(exponent: impl Into<u32>) -> f64 {
    format!("1e{}", exponent.into()).parse().unwrap()
}

/// Whether some value of a type has no counterpart in another one, where at least one of the two is a float.
pub fn conversion_can_fail(from: Type, to: Type) -> bool {
    from.is_float() && to != Type::Float64
}

/// The closest value of another type, where at least one of the two is a float. `None` if there is none: a number that's
/// too large, but also NaN if the other type isn't a float.
///
/// If two are equally close, a decimal is the one further away from 0, and a whole number the even one, as in DuckDB.
pub fn converted(value: i64, from: Type, to: Type) -> Option<i64> {
    let bits = match from {
        Type::Float32 => widened(value as u32),
        Type::Float64 => value as u64,
        Type::UInt64 => (unsigned(value) as f64).to_bits(),
        _ => (value as f64 / power_of_ten(from.scale())).to_bits(),
    };
    let float = f64::from_bits(bits);
    match to {
        Type::Float64 => Some(bits as i64),
        Type::Float32 => {
            let result = narrowed(bits) as i32;
            (!f32::from_bits(result as u32).is_infinite() || float.is_infinite()).then_some(result as i64)
        }
        Type::UInt64 => {
            let rounded = float.round_ties_even();
            (0.0..2f64.powi(64)).contains(&rounded).then_some(rounded as u64 as i64 ^ i64::MIN)
        }
        _ => {
            let is_decimal = matches!(to, Type::Decimal { .. });
            let rounded = if is_decimal { (float * power_of_ten(to.scale())).round() } else { float.round_ties_even() };
            (!rounded.is_nan() && to.limits().contains(rounded as i128)).then_some(rounded as i64)
        }
    }
}

/// The bits of the float with this order. See [`ExprKind::FromFloatOrder`].
pub fn from_float_order(order: i64, ty: ColumnType) -> i64 {
    if order < 0 { ty.min() - order } else { order }
}
