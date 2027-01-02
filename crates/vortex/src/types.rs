//! What types Vortex has, and which of ours these are.

use extension::{SmallInt, StructFields, Type, Zone, broken, flat::Table, require};
use std::sync::Arc;

/// The type of a column, or of an array within a segment.
#[derive(Clone, Debug, PartialEq)]
pub struct DType {
    pub kind: Kind,
    pub nullable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Null,
    Boolean,
    Number(Number),
    Decimal { digits: u8, scale: i8 },
    Text,
    Binary,
    Struct(Arc<Vec<(String, DType)>>),
    List(Arc<DType>),
    /// All lists have this length.
    FixedList(Arc<DType>, usize),
    /// Given the type of its entries, which are structs with a key and a value.
    Map(Arc<DType>),
    /// Another type that means something else.
    Extension(Arc<Extension>),
    /// One that we can't read, with its name.
    Other(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Extension {
    pub name: String,
    pub storage: DType,
    pub meaning: Meaning,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Meaning {
    Date(Unit),
    Time(Unit),
    Timestamp { unit: Unit, has_zone: bool },
    Uuid,
    Unknown,
}

/// What a date or a time counts.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Unit {
    Nanoseconds,
    Microseconds,
    Milliseconds,
    Seconds,
    Days,
}

impl Unit {
    pub fn in_a_second(self) -> i128 {
        match self {
            Unit::Nanoseconds => 1_000_000_000,
            Unit::Microseconds => 1_000_000,
            Unit::Milliseconds => 1000,
            Unit::Seconds => 1,
            Unit::Days => broken("a time in it has days as its unit"),
        }
    }

    fn from_file(metadata: &[u8]) -> Self {
        match metadata.first() {
            Some(0) => Unit::Nanoseconds,
            Some(1) => Unit::Microseconds,
            Some(2) => Unit::Milliseconds,
            Some(3) => Unit::Seconds,
            Some(4) => Unit::Days,
            _ => broken("a date or time in it has an unknown unit"),
        }
    }
}

/// How numbers are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Number {
    U8,
    U16,
    U32,
    U64,
    I8,
    I16,
    I32,
    I64,
    F16,
    F32,
    F64,
}

impl Number {
    pub fn from_file(number: u64) -> Self {
        use Number::*;
        match [U8, U16, U32, U64, I8, I16, I32, I64, F16, F32, F64].get(number as usize) {
            Some(number) => *number,
            None => broken("it has numbers with an unknown type"),
        }
    }

    pub fn bytes(self) -> usize {
        match self {
            Number::U8 | Number::I8 => 1,
            Number::U16 | Number::I16 | Number::F16 => 2,
            Number::U32 | Number::I32 | Number::F32 => 4,
            Number::U64 | Number::I64 | Number::F64 => 8,
        }
    }

    pub fn bits(self) -> usize {
        8 * self.bytes()
    }

    pub fn is_signed(self) -> bool {
        matches!(self, Number::I8 | Number::I16 | Number::I32 | Number::I64)
    }

    pub fn is_float(self) -> bool {
        matches!(self, Number::F16 | Number::F32 | Number::F64)
    }

    /// The number that has the lowest bits of another one. For floats, that's their bits.
    pub fn wrapped(self, value: i128) -> i128 {
        let unused = 128 - self.bits();
        if self.is_signed() { value << unused >> unused } else { ((value as u128) << unused >> unused) as i128 }
    }

    /// The same number, which has to fit.
    pub fn checked(self, value: i128) -> i128 {
        require(self.wrapped(value) == value, "a number in it is too large for its type");
        value
    }

    pub fn ty(self) -> DType {
        DType { kind: Kind::Number(self), nullable: false }
    }
}

/// How deep types can be nested.
const MOST_NESTED: usize = 32;

/// The most types that a file can have. It has to end somewhere, because a small file could use the same one over and over.
const MOST_TYPES: usize = 1 << 18;

impl DType {
    pub fn new(kind: Kind) -> Self {
        DType { kind, nullable: false }
    }

    pub fn parse(bytes: &[u8]) -> Self {
        DType::of(Table::root(bytes), 0, &mut 0)
    }

    fn of(table: Table, depth: usize, count: &mut usize) -> Self {
        *count += 1;
        require(depth < MOST_NESTED, "its types are nested too deep");
        require(*count < MOST_TYPES, "it has too many types");
        let Some(fields) = table.table(1) else { broken("a column has no type") };
        let mut inner = |table: Option<Table>| DType::of(table.unwrap_or_else(|| broken("a column has no type")), depth + 1, count);
        let (kind, nullable) = match table.u8(0) {
            1 => (Kind::Null, true),
            2 => (Kind::Boolean, fields.bool(0)),
            3 => (Kind::Number(Number::from_file(fields.u8(0) as u64)), fields.bool(1)),
            4 => (Kind::Decimal { digits: fields.u8(0), scale: fields.u8(1) as i8 }, fields.bool(2)),
            5 => (Kind::Text, fields.bool(0)),
            6 => (Kind::Binary, fields.bool(0)),
            7 => {
                let (names, types) = (fields.vector(0), fields.vector(1));
                require(names.len == types.len, "a struct in it has more names than types, or fewer");
                (Kind::Struct(Arc::new((0..names.len).map(|i| (names.text(i).to_string(), inner(Some(types.table(i))))).collect())), fields.bool(2))
            }
            8 => (Kind::List(Arc::new(inner(fields.table(0)))), fields.bool(1)),
            9 => {
                let storage = inner(fields.table(1));
                let nullable = storage.nullable;
                (Kind::Extension(Arc::new(Extension::new(fields.text(0), storage, fields.bytes(2)))), nullable)
            }
            10 => (Kind::FixedList(Arc::new(inner(fields.table(0))), fields.u32(1) as usize), fields.bool(2)),
            11 => (Kind::Other("variant"), fields.bool(0)),
            12 => (Kind::Other("union"), fields.bool(3)),
            13 => {
                let entry = vec![("key".to_string(), inner(fields.table(0))), ("value".to_string(), inner(fields.table(1)))];
                (Kind::Map(Arc::new(DType::new(Kind::Struct(Arc::new(entry))))), fields.bool(3))
            }
            14 => (Kind::Other("fixed_size_binary"), fields.bool(1)),
            _ => (Kind::Other("one that's newer than this version"), true),
        };
        DType { kind, nullable }
    }

    /// How many types there are in it.
    pub fn count(&self) -> usize {
        1 + match &self.kind {
            Kind::Struct(fields) => fields.iter().map(|(_, ty)| ty.count()).sum(),
            Kind::List(of) | Kind::FixedList(of, _) | Kind::Map(of) => of.count(),
            Kind::Extension(of) => of.storage.count(),
            _ => 0,
        }
    }

    /// What it's stored as, without what that means.
    pub fn stored(&self) -> &DType {
        if let Kind::Extension(of) = &self.kind { of.storage.stored() } else { self }
    }

    pub fn number(&self) -> Number {
        if let Kind::Number(number) = self.stored().kind { number } else { broken("it has numbers where there should be something else") }
    }

    /// The same if it is one.
    pub fn number_or_none(&self) -> Option<Number> {
        if let Kind::Number(number) = self.stored().kind { Some(number) } else { None }
    }

    /// Which of our types this is, or why it can't be read, as the rest of a sentence after the name of the column.
    pub fn ty(&self, zone: Zone) -> Result<Type, String> {
        let unknown = |name: &str| Err(format!("whose type `{name}` can't be read yet"));
        let list = |of: &DType| -> Result<Type, String> {
            let of = of.ty(zone)?;
            if of.can_be_large() { Err("which has decimals with more than 18 digits in lists".into()) } else { Ok(Type::list(of)) }
        };
        Ok(match &self.kind {
            Kind::Null => Type::Int32,
            Kind::Boolean => Type::Boolean,
            Kind::Number(number) => match number {
                Number::I8 => Type::Small(SmallInt::Int8),
                Number::I16 => Type::Small(SmallInt::Int16),
                Number::I32 => Type::Int32,
                Number::I64 => Type::Int64,
                Number::U8 => Type::Small(SmallInt::UInt8),
                Number::U16 => Type::Small(SmallInt::UInt16),
                Number::U32 => Type::Small(SmallInt::UInt32),
                Number::U64 => Type::UInt64,
                Number::F16 | Number::F32 => Type::Float32,
                Number::F64 => Type::Float64,
            },
            Kind::Decimal { digits: digits @ 1..=38, scale } if (0..=*digits as i8).contains(scale) => Type::Decimal { digits: *digits, scale: *scale as u8 },
            Kind::Decimal { digits, scale } => return unknown(&format!("DECIMAL({digits}, {scale})")),
            Kind::Text => Type::Text,
            Kind::Binary => Type::Blob,
            Kind::List(of) => list(of)?,
            Kind::FixedList(of, len) => match list(of)? {
                Type::List(of) => Type::list_of_length(*of, *len),
                other => other,
            },
            Kind::Map(entry) => {
                let Kind::Struct(fields) = &entry.kind else { unreachable!("an entry has two fields") };
                let [key, value] = [0, 1].map(|field| list(&fields[field].1));
                let (Type::List(key), Type::List(value)) = (key?, value?) else { unreachable!("these are lists") };
                Type::map(*key, *value)
            }
            Kind::Struct(fields) => {
                let mut all = StructFields { fields: vec![], unsupported: vec![] };
                for (name, ty) in &**fields {
                    match ty.ty(zone) {
                        Ok(ty) => all.fields.push((name.clone(), ty)),
                        Err(reason) => all.unsupported.push((name.clone(), reason)),
                    }
                }
                match (&all.fields[..], &all.unsupported[..]) {
                    ([], []) => return Err("which has no fields".into()),
                    ([], [(_, reason), ..]) => return Err(reason.clone()),
                    _ => Type::of_fields(all),
                }
            }
            Kind::Extension(of) => match of.meaning {
                Meaning::Date(_) => Type::Date,
                Meaning::Time(Unit::Nanoseconds) => Type::TimeNs,
                Meaning::Time(_) => Type::Time,
                Meaning::Timestamp { unit: Unit::Nanoseconds, has_zone } => if has_zone { Type::TimestampTzNs(zone) } else { Type::TimestampNs },
                Meaning::Timestamp { has_zone, .. } => if has_zone { Type::TimestampTz(zone) } else { Type::Timestamp },
                Meaning::Uuid => Type::Uuid,
                Meaning::Unknown => return unknown(&of.name),
            },
            Kind::Other(name) => return unknown(name),
        })
    }

    /// The columns that a value of this type is for a query, in the order of [`Type::stored_types`]: how to get to each of them, and its type.
    pub fn parts(&self, zone: Zone) -> Vec<(Path, Type)> {
        let Ok(ty) = self.ty(zone) else { return vec![] };
        let in_list = |of: &DType| of.parts(zone).into_iter().map(|(path, ty)| (path, Type::list(ty))).collect();
        let fields = |fields: &[(String, DType)], as_list: bool| -> Vec<(Path, Type)> {
            let of = |(number, (_, field)): (usize, &(String, DType))| {
                let parts = field.parts(zone).into_iter().map(move |(path, ty)| ([&[Step::Field(number)], &path[..]].concat(), if as_list { Type::list(ty) } else { ty }));
                parts.collect::<Vec<_>>()
            };
            fields.iter().enumerate().flat_map(of).collect()
        };
        match &self.kind {
            Kind::Struct(of) => [vec![(vec![Step::There], Type::Boolean)], fields(of, false)].concat(),
            Kind::List(of) | Kind::FixedList(of, _) => in_list(of),
            Kind::Map(entry) => {
                let Kind::Struct(of) = &entry.kind else { unreachable!("an entry has two fields") };
                fields(of, true)
            }
            _ => ty.stored_types().into_iter().map(|ty| (vec![], ty)).collect(),
        }
    }

    /// What the values at the end of a path are.
    pub fn shape<'t>(&'t self, path: &'t [Step]) -> Shape<'t> {
        match (&self.kind, path) {
            (Kind::Struct(_), [Step::There, ..]) => Shape::There,
            (Kind::Struct(fields), [Step::Field(number), rest @ ..]) => fields[*number].1.shape(rest),
            (Kind::Struct(_), []) => unreachable!("a path goes to a part of a struct"),
            (Kind::List(of) | Kind::FixedList(of, _) | Kind::Map(of), _) => Shape::List(of, path),
            _ => Shape::Single(self),
        }
    }
}

/// See [`DType::shape`].
pub enum Shape<'t> {
    There,
    Single(&'t DType),
    /// Lists with values of a type, and the rest of the path within that.
    List(&'t DType, &'t [Step]),
}

/// How to get from a value with structs in it to one of its [parts](DType::parts). Lists on the way aren't mentioned, because there's only one way on.
pub type Path = Vec<Step>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Whether a struct is there: true, or null.
    There,
    Field(usize),
}

impl Extension {
    fn new(name: &str, storage: DType, metadata: &[u8]) -> Self {
        let meaning = match name {
            "vortex.date" => Meaning::Date(Unit::from_file(metadata)),
            "vortex.time" => Meaning::Time(Unit::from_file(metadata)),
            // After the unit comes the length of the zone's name in 16 bits, and then the name. All of them are stored in UTC.
            "vortex.timestamp" => Meaning::Timestamp { unit: Unit::from_file(metadata), has_zone: metadata.get(1..3).is_some_and(|len| len != [0, 0]) },
            "vortex.uuid" => Meaning::Uuid,
            _ => Meaning::Unknown,
        };
        let is_fine = match (&meaning, &storage.kind) {
            (Meaning::Date(_) | Meaning::Time(_) | Meaning::Timestamp { .. }, Kind::Number(number)) => number.is_signed(),
            (Meaning::Uuid, Kind::FixedList(of, 16)) => of.kind == Kind::Number(Number::U8),
            (Meaning::Unknown, _) => true,
            _ => false,
        };
        require(is_fine, "a date, time or UUID in it is stored as something else");
        Extension { name: name.into(), storage, meaning }
    }
}
