//! Takes rows apart with generated code, for exactly the columns that a query needs.
//!
//! Everything about a column is known before the first row: its type, whether it can be null, and how it's stored. So nobody has to look at any of that for each value, as others do.

mod generate;
mod run;
mod unusual;

pub use run::{Found, Reader, Unusual};
pub use unusual::{Wrong, decimal, number};

/// What the rows have in them, in this order.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Shape {
    pub fields: Vec<Field>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Field {
    pub kind: Kind,
    /// If it can't be, a null is an error.
    pub nullable: bool,
}

/// What the server sends for a value, and what becomes of it. All numbers come with the most significant byte first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A whole number or a float with 2, 4 or 8 bytes. With 2, it's written with 4.
    Number { bytes: usize },
    /// A byte.
    Boolean,
    /// Days since 2000, which become days since 1970.
    Date,
    /// The same with microseconds.
    Timestamp,
    /// Microseconds since midnight.
    Time,
    /// Up to 38 digits, of which `scale` come after the point. The server sends four digits at a time, and leaves out zeros at both ends:
    ///
    /// ```text
    /// how many groups   the place of the first one: 0 is right before the point   0x4000 if it's negative   digits after the point   the groups
    /// ```
    ///
    /// Each of these has 2 bytes. With up to nine digits, the number is written with 4 bytes, and otherwise with 8, where larger ones are an error. With `is_large`, it's written as a
    /// [`Type::LargeDecimal`](extension::Type::LargeDecimal).
    Decimal { digits: u8, scale: u8, is_large: bool },
    /// 16 bytes, which become a text with 36 characters.
    Uuid,
    /// Any number of bytes, which stay where they are.
    Bytes,
}

impl Kind {
    /// How many bytes a value has in its column.
    pub fn width(self) -> usize {
        match self {
            Kind::Bytes | Kind::Uuid | Kind::Decimal { is_large: true, .. } => 16,
            Kind::Number { bytes: 2 | 4 } | Kind::Boolean | Kind::Date | Kind::Decimal { digits: ..=9, .. } => 4,
            Kind::Number { .. } | Kind::Timestamp | Kind::Time | Kind::Decimal { .. } => 8,
        }
    }

    /// How many bytes the server sends, if that's always the same.
    pub fn sent(self) -> Option<usize> {
        match self {
            Kind::Number { bytes } => Some(bytes),
            Kind::Boolean => Some(1),
            Kind::Date => Some(4),
            Kind::Timestamp | Kind::Time => Some(8),
            Kind::Uuid => Some(16),
            Kind::Decimal { .. } | Kind::Bytes => None,
        }
    }
}

/// The number of characters of a UUID, and how far the texts of two rows are apart. They come right after the values of the column.
pub const UUID_TEXT: usize = 36;
pub const UUID_ROOM: usize = 40;

/// From 1970 to 2000, in days and in microseconds.
pub const DAYS: i64 = 10_957;
pub const MICROSECONDS: i64 = DAYS * extension::calendar::DAY;
