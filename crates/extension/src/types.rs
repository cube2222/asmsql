//! What values mean, and how they are stored.

use crate::{Bounds, Zone, calendar};
use std::{fmt, sync::Mutex};

/// How the values of a column are stored. That's all that generated code knows about them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ColumnType {
    Int32,
    Int64,
    /// Two numbers with 64 bits: a string, or something that's stored like one.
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

/// How many numbers an array can have, as in DuckDB.
pub const LONGEST_ARRAY: usize = 100_000;

/// How many bytes a [`Type::Uuid`] has.
pub const UUID_LEN: usize = 16;

/// The largest number that a decimal can have, whatever its scale: 38 digits.
pub const LARGEST: i128 = 10i128.pow(38) - 1;

/// What a value means. Each one is an integer to generated code, or two of them if it's text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Type {
    /// 1 for true, and 0 for false.
    Boolean,
    Int32,
    Int64,
    /// A number without a sign, minus 2^63. So the smallest number stands for 0, and they are in the same order.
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
    /// The number without its point, which has `scale` digits after it. It has 64 bits, also if there could be more digits.
    Decimal { digits: u8, scale: u8 },
    /// The bits of a float.
    Float32,
    Float64,
    Text,
    /// Any bytes. They are compared, sorted and grouped like those of texts, but only functions that make sense for bytes take them.
    Blob,
    /// [16 bytes](UUID_LEN), with the most significant one first. So they have the same order as the texts that stand for them, and files have them like this as well.
    Uuid,
    /// Any value in JSON, as text. It's compared, sorted and grouped as that, so `1` and `1.0` are different.
    Json,
    /// A decimal that can need more than 64 bits. To the outside, it's the same type as the other one.
    ///
    /// It's stored like a string whose bytes are in the order of the numbers. Usually, that's the number with 96 bits, with the most significant byte first and the sign flipped. If the first
    /// byte would be 0 or 255 then, there are 17 bytes: 0 for a negative number and 255 for the others, and then 128 bits in the same way.
    LargeDecimal { digits: u8, scale: u8 },
    /// Values of another type. Equal types share the same address.
    ///
    /// Each list is stored like a string, at any address:
    ///
    /// ```text
    /// 0          how many values there are, in 31 bits. The highest one says whether there are nulls
    /// 4          an entry for each value. Numbers: the value itself, with 4 or 8 bytes as in a column
    ///                                     Others:  where its bytes end, with 4 bytes, counted from the start of the list
    /// 4 + n * w  only if there are nulls: a bit for each value, which is set if it isn't null, in whole bytes
    /// after it   the bytes of strings and of lists, one right after the other
    /// ```
    ///
    /// There's only one way to write each list: null is 0 or has no bytes, unused bits are 0, and floats have no sign if they are zero or NaN.
    List(&'static Type),
    /// A smaller whole number. Only the front end and results know about these. Everything else has a larger type in its place, as for a struct with a single field.
    Small(SmallInt),
    /// So many floats, without nulls, such as `FLOAT[768]`. Also only for the front end and results: everything else has a list in its place, and its length was checked when it was made.
    Array(&'static (Type, u32)),
    /// Several values with names. Nothing is stored like this: queries have a column for each part, see [`Type::stored_types`].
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
    /// Months, days and time: `INTERVAL '1 month'`, or `1 day -02:00:00`. That's stored like a string, whose first 8 bytes are the length in microseconds, with the most significant byte
    /// first and the sign flipped. A month counts as 30 days there. Then come the days and the months, with 2 bytes each if both fit, and otherwise with 4.
    Parts,
    /// The same if the length may not fit in 64 bits. Only queries that have intervals above 292,000 years use it. The length has 12 bytes then, and the others always 4.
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
    #[inline]
    pub fn stored(self) -> ColumnType {
        match self {
            Type::Boolean | Type::Int32 | Type::Date | Type::Float32 => ColumnType::Int32,
            Type::Decimal { digits, .. } if digits <= 9 => ColumnType::Int32,
            Type::Int64 | Type::UInt64 | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) | Type::Time | Type::TimeNs | Type::Decimal { .. } | Type::Float64 => ColumnType::Int64,
            Type::Interval(kind) if !kind.has_parts() => ColumnType::Int64,
            Type::Text | Type::Blob | Type::Uuid | Type::Json | Type::List(_) | Type::Interval(_) | Type::LargeDecimal { .. } => ColumnType::Text,
            Type::Small(_) | Type::Array(_) => unreachable!("another type stands for it"),
            Type::Struct(_) | Type::Map(_) => unreachable!("a struct is several values, and so is a map"),
        }
    }

    /// Of values with a type.
    pub fn list(of: Type) -> Type {
        static KNOWN: Known<Type> = Mutex::new(vec![]);
        Type::List(shared(&KNOWN, of))
    }

    /// With this many numbers.
    pub fn array(of: Type, len: u32) -> Type {
        static KNOWN: Known<(Type, u32)> = Mutex::new(vec![]);
        Type::Array(shared(&KNOWN, (of, len)))
    }

    /// A column of a file that says that all lists have the same length. If there's no array like that, it's a normal list. Nobody checks whether that's right, or whether there are nulls in them,
    /// because a distance does that anyway, and all others work with any list.
    pub fn list_of_length(of: Type, len: usize) -> Type {
        if of.is_float() && (1..=LONGEST_ARRAY).contains(&len) { Type::array(of, len as u32) } else { Type::list(of) }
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
            Type::Small(_) | Type::Array(_) => vec![self.without_small()],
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

    /// Whether that's something else than the type itself, because it has a struct, a map, an array or a small number in it.
    #[inline]
    pub fn is_composite(self) -> bool {
        match self {
            Type::Struct(_) | Type::Map(_) | Type::Small(_) | Type::Array(_) => true,
            Type::List(of) => of.is_composite(),
            _ => false,
        }
    }

    /// The same with larger types for small numbers, and lists for arrays, also within others.
    pub fn without_small(self) -> Type {
        match self {
            Type::Small(small) => small.stored(),
            Type::Array((of, _)) => Type::list(*of),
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

    #[inline]
    pub fn is_float(self) -> bool {
        matches!(self, Type::Float32 | Type::Float64)
    }

    /// Whether it's stored as text.
    #[inline]
    pub fn is_text(self) -> bool {
        !self.is_composite() && self.stored() == ColumnType::Text
    }

    /// Whether it's a decimal that can need more than 64 bits.
    pub fn is_large(self) -> bool {
        matches!(self, Type::LargeDecimal { .. })
    }

    /// Whether it's a decimal that isn't one of these, but can still turn out to be. The planner only decides that right before a query runs, so nothing may conclude from this
    /// type that a value fits in 64 bits.
    #[inline]
    pub fn can_be_large(self) -> bool {
        matches!(self, Type::Decimal { digits: 19.., .. })
    }

    /// How many digits come after the point.
    pub fn scale(self) -> u8 {
        if let Type::Decimal { scale, .. } | Type::LargeDecimal { scale, .. } = self { scale } else { 0 }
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
            Type::Array(_) => self.without_small().limits(),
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
            Type::Array((of, len)) => format!("{}[{len}]", of.name()),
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
            Type::Blob => write!(f, "BLOB"),
            Type::Uuid => write!(f, "UUID"),
            Type::List(of) => write!(f, "{of}[]"),
            Type::Small(small) => write!(f, "{small}"),
            Type::Array((of, len)) => write!(f, "{of}[{len}]"),
            Type::Map((key, value)) => write!(f, "MAP({key}, {value})"),
            Type::Struct(fields) => f.write_str(&fields.written(&|ty| ty.to_string())),
        }
    }
}

/// A whole number for a float, so that these are in the same order: NaN is larger than infinity, and -0 is the same as 0. Takes the bits of a float that's stored like this.
pub fn float_order(bits: i64, ty: ColumnType) -> i64 {
    // The first bit is the sign.
    let (size, infinity) = (bits & ty.max(), ty.infinity());
    match size {
        _ if size > infinity => infinity + 1,
        _ if bits < 0 => -size,
        _ => size,
    }
}

/// The bits of the float with this order.
pub fn from_float_order(order: i64, ty: ColumnType) -> i64 {
    if order < 0 { ty.min() - order } else { order }
}
