//! Which of our types a column gets, and how its values come here.

use crate::{
    catalog::{RemoteColumn, RemoteType},
    kernels::{Field, Kind},
};
use extension::{Column, Facts, IntervalKind, Schema, SmallInt, Type, UnsupportedColumn, Zone};

/// If neither the type nor the statistics say how many digits of a `numeric` come after the point.
const USUAL_SCALE: u8 = 10;

/// The most digits that our decimals have.
const DIGITS: i32 = 38;

/// How a column is read.
#[derive(Clone, Debug, PartialEq)]
pub struct Reading {
    pub ty: Type,
    /// What the server makes of it before it sends it, such as `::text`. That's for types that aren't common enough for doing it here.
    pub cast: &'static str,
    /// The number of the type that comes then, and [more](RemoteType::modifier) about it.
    pub from: (u32, i32),
    pub sent: Sent,
}

/// What comes from the server.
#[derive(Clone, Debug, PartialEq)]
pub enum Sent {
    /// The kernel makes the value.
    Value(Kind),
    /// The kernel only finds the bytes, and something else makes the value.
    Other(Conversion),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Conversion {
    /// The time in microseconds, the days and the months.
    Interval,
    /// A `numeric` with more digits than a [`Kind::Decimal`] can have. If it isn't large, it still has to fit in 64 bits.
    Decimal { digits: u8, scale: u8, is_large: bool },
    /// 16 bytes, which become 36 characters.
    Uuid,
    /// An array with values of this type.
    List(Box<Reading>),
}

impl Sent {
    /// For the kernel.
    pub fn kind(&self) -> Kind {
        match self {
            Sent::Value(kind) => *kind,
            Sent::Other(_) => Kind::Bytes,
        }
    }
}

/// How to read a type. An error continues a sentence after the name of the column.
fn reading(ty: &RemoteType, zone: Zone) -> Result<Reading, String> {
    let from = (ty.number, ty.modifier);
    let value = |ty, kind| Ok(Reading { ty, cast: "", from, sent: Sent::Value(kind) });
    let text = |ty| Ok(Reading { ty, cast: "::text", from: (25, -1), sent: Sent::Value(Kind::Bytes) });
    if let Some(of) = &ty.values {
        return list(ty, of, zone);
    }
    match ty.number {
        16 => value(Type::Boolean, Kind::Boolean),
        17 => value(Type::Blob, Kind::Bytes),
        20 => value(Type::Int64, Kind::Number { bytes: 8 }),
        21 => value(Type::Small(SmallInt::Int16), Kind::Number { bytes: 2 }),
        23 => value(Type::Int32, Kind::Number { bytes: 4 }),
        // Numbers of tables and the like have 32 bits without a sign.
        26 => Ok(Reading { ty: Type::Int64, cast: "::int8", from: (20, -1), sent: Sent::Value(Kind::Number { bytes: 8 }) }),
        700 => value(Type::Float32, Kind::Number { bytes: 4 }),
        701 => value(Type::Float64, Kind::Number { bytes: 8 }),
        1082 => value(Type::Date, Kind::Date),
        1083 => value(Type::Time, Kind::Time),
        1114 => value(Type::Timestamp, Kind::Timestamp),
        1184 => value(Type::TimestampTz(zone), Kind::Timestamp),
        1186 => Ok(Reading { ty: Type::Interval(IntervalKind::Parts), cast: "", from, sent: Sent::Other(Conversion::Interval) }),
        1700 => decimal(ty),
        2950 => Ok(Reading { ty: Type::Text, cast: "", from, sent: Sent::Other(Conversion::Uuid) }),
        // `name`, `text` and `varchar`.
        19 | 25 | 1043 => value(Type::Text, Kind::Bytes),
        114 => value(Type::Json, Kind::Bytes),
        // As bytes, there's a number for the version before it.
        3802 => text(Type::Json),
        _ if ty.is_enum => value(Type::Text, Kind::Bytes),
        // Without the spaces after a `char(n)`. All others look as the server shows them.
        _ => text(Type::Text),
    }
}

/// Digits and scale of a `numeric`. In the number that says so, the scale has 11 bits with a sign.
fn decimal(ty: &RemoteType) -> Result<Reading, String> {
    let (digits, scale) = match ty.modifier - 4 {
        modifier @ 0.. => (modifier >> 16 & 0xffff, (modifier & 0x7ff ^ 0x400) - 0x400),
        _ => (DIGITS, ty.seen_scale.unwrap_or(USUAL_SCALE) as i32),
    };
    // `numeric(5, -2)` only has whole hundreds, and `numeric(3, 5)` only what's below 0.01.
    let digits = digits.max(scale) - scale.min(0);
    let scale = scale.max(0);
    if scale > DIGITS {
        return Err(format!("is a `{}`, and our decimals have at most {DIGITS} digits", ty.name));
    }
    // With more digits, a value that's too large is an error while reading.
    let [digits, scale] = [digits.min(DIGITS) as u8, scale as u8];
    let sent = if digits <= 18 { Sent::Value(Kind::Decimal { digits, scale }) } else { Sent::Other(Conversion::Decimal { digits, scale, is_large: false }) };
    Ok(Reading { ty: Type::Decimal { digits, scale }, cast: "", from: (ty.number, ty.modifier), sent })
}

fn list(ty: &RemoteType, of: &RemoteType, zone: Zone) -> Result<Reading, String> {
    let of = reading(of, zone)?;
    if matches!(of.sent, Sent::Other(Conversion::Decimal { .. })) {
        return Err("is a list of decimals with more than 18 digits, which isn't supported".into());
    }
    let (cast, from) = match of.cast {
        "" => ("", (ty.number, ty.modifier)),
        "::int8" => ("::int8[]", (1016, -1)),
        _ => ("::text[]", (1009, -1)),
    };
    Ok(Reading { ty: Type::list(of.ty), cast, from, sent: Sent::Other(Conversion::List(Box::new(of))) })
}

impl Reading {
    /// Of a column in a table, or why it can't be read. That continues a sentence after its name.
    pub fn new(column: &RemoteColumn, zone: Zone) -> Result<Reading, String> {
        if !column.can_read {
            return Err("may not be read by this user. `GRANT SELECT` on the column would allow it".into());
        }
        reading(&column.ty, zone)
    }

    /// The same, but as a [`Type::LargeDecimal`]. The planner decides that late.
    pub fn into_large(mut self) -> Reading {
        if let (Type::Decimal { digits, scale }, Sent::Other(Conversion::Decimal { is_large, .. })) = (self.ty, &mut self.sent) {
            (self.ty, *is_large) = (Type::LargeDecimal { digits, scale }, true);
        }
        self
    }

    pub fn field(&self, nullable: bool) -> Field {
        Field { kind: self.sent.kind(), nullable }
    }
}

/// What queries can use of a table. Columns that can't be read are only an error if a query needs them.
pub fn schema(columns: &[RemoteColumn], most_rows: usize, zone: Zone) -> Schema {
    let (mut names, mut types, mut nullable, mut unsupported) = (vec![], vec![], vec![], vec![]);
    for column in columns {
        match Reading::new(column, zone) {
            Ok(reading) => {
                names.push(column.name.clone());
                types.push(reading.ty);
                nullable.push(!column.is_never_null);
            }
            Err(reason) => unsupported.push(UnsupportedColumn { name: column.name.clone(), reason }),
        }
    }
    // All of these are a single column in a query.
    let facts = types.iter().zip(nullable).map(|(ty, nullable)| Column::any(ty.stored_types()[0], nullable)).collect();
    Schema { unsupported, ..Schema::with_types(names, &types, Facts::exact(most_rows, facts)) }
}

/// A name as it has to be in a query.
pub fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}
