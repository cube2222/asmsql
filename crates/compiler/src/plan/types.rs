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
    /// Two numbers with 64 bits, see [`Bytes`](crate::Bytes).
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
    /// A smaller whole number. Only the front end and results know about these. Everything else has a larger type in its place, as for a struct with a single field.
    Small(SmallInt),
    /// Several values with names. Nothing is stored like this: a value is an [`ExprKind::Struct`](crate::ExprKind::Struct) while planning, and queries have a column for each part.
    Struct(&'static StructFields),
    /// Different keys with a value for each, given both types. These are also several columns: two lists with the same length.
    Map(&'static (Type, Type)),
}

/// Whole numbers for which 32 bits are more than enough, or with 32 bits and no sign.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SmallInt {
    Int8,
    Int16,
    UInt8,
    UInt16,
    UInt32,
}

impl SmallInt {
    pub fn is_signed(self) -> bool {
        matches!(self, SmallInt::Int8 | SmallInt::Int16)
    }

    /// The type that stands for it.
    pub fn stored(self) -> Type {
        if self == SmallInt::UInt32 { Type::Int64 } else { Type::Int32 }
    }

    pub fn limits(self) -> Bounds {
        match self {
            SmallInt::Int8 => Bounds::new(i8::MIN as i64, i8::MAX as i64),
            SmallInt::Int16 => Bounds::new(i16::MIN as i64, i16::MAX as i64),
            SmallInt::UInt8 => Bounds::new(0, u8::MAX as i64),
            SmallInt::UInt16 => Bounds::new(0, u16::MAX as i64),
            SmallInt::UInt32 => Bounds::new(0, u32::MAX as i64),
        }
    }
}

/// As in SQL.
impl fmt::Display for SmallInt {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            SmallInt::Int8 => "TINYINT",
            SmallInt::Int16 => "SMALLINT",
            SmallInt::UInt8 => "UTINYINT",
            SmallInt::UInt16 => "USMALLINT",
            SmallInt::UInt32 => "UINTEGER",
        })
    }
}

/// What a struct has.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StructFields {
    /// Their names and types. In a row such as `row(1, 'x')`, the names are empty.
    pub fields: Vec<(String, Type)>,
    /// Those of a file that nobody can read, with the reason. Only the names of the others can be used then, and not all of the struct.
    pub unsupported: Vec<(String, String)>,
}

impl StructFields {
    pub fn have_names(&self) -> bool {
        !self.fields[0].0.is_empty()
    }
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
    /// The same if the length may not fit in 64 bits. Only queries that have intervals above 292,000 years [use it](crate::intervals).
    Large,
}

impl IntervalKind {
    /// Whether months, days and time are stored on their own.
    pub fn has_parts(self) -> bool {
        matches!(self, IntervalKind::Parts | IntervalKind::Large)
    }
}

/// Types that are a part of others. There are only a few different ones, even if a process runs for a long time.
type Known<T> = Mutex<Vec<&'static T>>;

/// The same with an address that all equal ones share.
fn shared<T: PartialEq>(known: &Known<T>, of: T) -> &'static T {
    let mut known = known.lock().unwrap();
    known.iter().copied().find(|known| **known == of).unwrap_or_else(|| {
        known.push(Box::leak(Box::new(of)));
        known.last().expect("it was just added")
    })
}

impl Type {
    pub fn stored(self) -> ColumnType {
        match self {
            Type::Boolean | Type::Int32 | Type::Date | Type::Float32 => ColumnType::Int32,
            Type::Decimal { digits, .. } if digits <= 9 => ColumnType::Int32,
            Type::Int64 | Type::UInt64 | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) | Type::Time | Type::TimeNs | Type::Decimal { .. } | Type::Float64 => ColumnType::Int64,
            Type::Interval(kind) if !kind.has_parts() => ColumnType::Int64,
            Type::Text | Type::Json | Type::List(_) | Type::Interval(_) | Type::LargeDecimal { .. } => ColumnType::Text,
            Type::Small(_) => unreachable!("another type stands for it"),
            Type::Struct(_) | Type::Map(_) => unreachable!("a struct is several values, and so is a map"),
        }
    }

    /// Of values with a type.
    pub fn list(of: Type) -> Type {
        static KNOWN: Known<Type> = Mutex::new(vec![]);
        Type::List(shared(&KNOWN, of))
    }

    /// With keys and values of these types.
    pub fn map(key: Type, value: Type) -> Type {
        static KNOWN: Known<(Type, Type)> = Mutex::new(vec![]);
        Type::Map(shared(&KNOWN, (key, value)))
    }

    /// With these fields, of which there's at least one.
    pub fn with_fields(fields: Vec<(String, Type)>) -> Type {
        Type::of_fields(StructFields { fields, unsupported: vec![] })
    }

    pub fn of_fields(fields: StructFields) -> Type {
        static KNOWN: Known<StructFields> = Mutex::new(vec![]);
        Type::Struct(shared(&KNOWN, fields))
    }

    /// The types of the columns that a value has in a query. A struct has one that says whether it's there, which is true or null, and then those of its fields. If
    /// it isn't there, all of them are null. A list of structs is a list for each of these, and all of them have the same length.
    pub fn stored_types(self) -> Vec<Type> {
        match self {
            Type::Struct(fields) => [Type::Boolean].into_iter().chain(fields.fields.iter().flat_map(|(_, ty)| ty.stored_types())).collect(),
            Type::List(of) if of.is_composite() => of.stored_types().into_iter().map(Type::list).collect(),
            Type::Small(small) => vec![small.stored()],
            Type::Map((key, value)) => [Type::list(*key).stored_types(), Type::list(*value).stored_types()].concat(),
            _ => vec![self],
        }
    }

    /// What these columns are called, for a value with this name.
    pub fn stored_names(self, name: &str) -> Vec<String> {
        match self {
            Type::Struct(of) => {
                let fields = of.fields.iter().enumerate().flat_map(|(number, (field, ty))| {
                    let field = if field.is_empty() { (number + 1).to_string() } else { field.clone() };
                    ty.stored_names(&format!("{name}.{field}"))
                });
                [name.to_string()].into_iter().chain(fields).collect()
            }
            Type::List(of) => of.stored_names(name),
            Type::Map((key, value)) => [key.stored_names(name), value.stored_names(&format!("{name}.value"))].concat(),
            _ => vec![name.to_string()],
        }
    }

    /// Whether that's something else than the type itself, because it has a struct, a map or a small number in it.
    pub fn is_composite(self) -> bool {
        match self {
            Type::Struct(_) | Type::Map(_) | Type::Small(_) => true,
            Type::List(of) => of.is_composite(),
            _ => false,
        }
    }

    /// The same with larger types for small numbers, also in lists, structs and maps.
    pub fn without_small(self) -> Type {
        match self {
            Type::Small(small) => small.stored(),
            Type::List(of) => Type::list(of.without_small()),
            Type::Map((key, value)) => Type::map(key.without_small(), value.without_small()),
            Type::Struct(of) => Type::of_fields(StructFields { fields: of.fields.iter().map(|(name, ty)| (name.clone(), ty.without_small())).collect(), unsupported: of.unsupported.clone() }),
            _ => self,
        }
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

    /// With this zone for all timestamps that have one, also in lists and structs.
    pub fn with_other_zone(self, zone: Zone) -> Type {
        match self {
            Type::List(of) => Type::list(of.with_other_zone(zone)),
            Type::Map((key, value)) => Type::map(key.with_other_zone(zone), value.with_other_zone(zone)),
            Type::Struct(of) => Type::of_fields(StructFields { fields: of.fields.iter().map(|(name, ty)| (name.clone(), ty.with_other_zone(zone))).collect(), unsupported: of.unsupported.clone() }),
            _ if self.zone().is_some() => self.in_zone(zone),
            _ => self,
        }
    }

    pub fn is_timestamp(self) -> bool {
        matches!(self.without_zone(), Type::Timestamp | Type::TimestampNs)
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
        !self.is_composite() && self.stored() == ColumnType::Text
    }

    /// How many digits come after the point.
    pub fn scale(self) -> u8 {
        if let Type::Decimal { scale, .. } | Type::LargeDecimal { scale, .. } = self { scale } else { 0 }
    }

    /// Whether the numbers of its values are also in the order of the values.
    pub(super) fn has_order(self) -> bool {
        !self.is_float() && !self.is_text()
    }

    /// The number that stands for infinity, if there's one: `valid_to = 'infinity'`. Its negative is before everything else. DuckDB stores them like this as well, also in Parquet files.
    ///
    /// Something that's infinite stays so if anything is added to it, and also as another date or timestamp. Whatever else is calculated from it is null. As long as the
    /// [bounds](crate::Bounds) of a column rule it out, nothing has to check that.
    pub fn infinity(self) -> Option<i64> {
        match self.without_zone() {
            Type::Date => Some(i32::MAX as i64),
            Type::Timestamp | Type::TimestampNs => Some(i64::MAX),
            _ => None,
        }
    }

    /// Whether a number is one of these two, or beyond that. The smallest number is still before the negative one, and files can have it.
    pub fn is_infinite(self, number: i64) -> bool {
        self.infinity().is_some_and(|infinity| number >= infinity || number <= -infinity)
    }

    /// The numbers that it can have, also infinite ones.
    pub fn values(self) -> Bounds {
        self.infinity().map_or(self.limits(), |infinity| Bounds::new(-infinity, infinity))
    }

    /// The numbers that a calculation can have as its result.
    pub fn limits(self) -> Bounds {
        let symmetric = |max: i64| Bounds::new(-max, max);
        match self {
            Type::Boolean => Bounds::new(0, 1),
            Type::Small(small) => small.limits(),
            // The two around it are infinite.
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
            Type::Map((key, value)) => format!("MAP({}, {})", key.name(), value.name()),
            Type::Struct(fields) => fields.written(&|ty| ty.name()),
            _ => self.to_string(),
        }
    }
}

impl StructFields {
    /// As a type, given the names of the ones in it.
    fn written(&self, name_of: &dyn Fn(Type) -> String) -> String {
        let is_simple = |name: &str| name.chars().all(|char| char.is_ascii_lowercase() || char == '_' || char.is_ascii_digit()) && !name.starts_with(|char: char| char.is_ascii_digit());
        let field = |(name, ty): &(String, Type)| match &name[..] {
            "" => name_of(*ty),
            name if is_simple(name) => format!("{name} {}", name_of(*ty)),
            name => format!("\"{}\" {}", name.replace('"', "\"\""), name_of(*ty)),
        };
        let fields: Vec<String> = self.fields.iter().map(field).collect();
        format!("{}({})", if self.have_names() { "STRUCT" } else { "TUPLE" }, fields.join(", "))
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
            Type::Small(small) => write!(f, "{small}"),
            Type::Map((key, value)) => write!(f, "MAP({key}, {value})"),
            Type::Struct(fields) => f.write_str(&fields.written(&|ty| ty.to_string())),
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
