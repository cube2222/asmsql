//! Reads messages of [Protobuf](https://protobuf.dev/programming-guides/encoding/), which is how encodings store their settings, and how single values are stored.

use crate::{flat::array, types::{DType, Kind, Number}};
use extension::{broken, require};

#[derive(Clone, Copy, Debug)]
pub enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

/// The fields of a message with their numbers. If one is there twice, the last one counts, unless it's a list.
pub struct Message<'a>(Vec<(u64, Field<'a>)>);

/// Reads a number with 7 bits in each byte, and moves past it.
pub fn varint(bytes: &mut &[u8]) -> u64 {
    let mut number = 0;
    for shift in (0..64).step_by(7) {
        let Some((byte, rest)) = bytes.split_first() else { broken("a number in it isn't complete") };
        *bytes = rest;
        number |= ((byte & 0x7f) as u64) << shift;
        if *byte < 0x80 {
            return number;
        }
    }
    broken("a number in it is too long")
}

/// Splits off the first bytes.
pub fn split<'a>(bytes: &mut &'a [u8], len: u64) -> &'a [u8] {
    require(len <= bytes.len() as u64, "something in it is shorter than the file says");
    let (start, rest) = bytes.split_at(len as usize);
    *bytes = rest;
    start
}

impl<'a> Message<'a> {
    pub fn parse(mut bytes: &'a [u8]) -> Self {
        let mut fields = vec![];
        while !bytes.is_empty() {
            let key = varint(&mut bytes);
            let field = match key & 7 {
                0 => Field::Number(varint(&mut bytes)),
                1 => Field::Number(u64::from_le_bytes(array(split(&mut bytes, 8), 0))),
                2 => {
                    let len = varint(&mut bytes);
                    Field::Bytes(split(&mut bytes, len))
                }
                5 => Field::Number(u32::from_le_bytes(array(split(&mut bytes, 4), 0)) as u64),
                _ => broken("the settings of an encoding can't be read"),
            };
            fields.push((key >> 3, field));
        }
        Message(fields)
    }

    fn all(&self, number: u64) -> impl DoubleEndedIterator<Item = Field<'a>> {
        self.0.iter().filter(move |(field, _)| *field == number).map(|(_, value)| *value)
    }

    pub fn optional(&self, number: u64) -> Option<u64> {
        self.all(number).rev().find_map(|field| if let Field::Number(value) = field { Some(value) } else { None })
    }

    /// 0 if it isn't there, because writers leave that out.
    pub fn number(&self, number: u64) -> u64 {
        self.optional(number).unwrap_or(0)
    }

    pub fn size(&self, number: u64) -> usize {
        self.number(number) as usize
    }

    /// The type of numbers in a child.
    pub fn number_type(&self, number: u64) -> Number {
        Number::from_file(self.number(number))
    }

    /// All values of a list whose values have bytes of their own.
    pub fn list(&self, number: u64) -> impl Iterator<Item = &'a [u8]> {
        self.all(number).filter_map(|field| if let Field::Bytes(bytes) = field { Some(bytes) } else { None })
    }

    pub fn bytes(&self, number: u64) -> Option<&'a [u8]> {
        self.list(number).last()
    }

    pub fn message(&self, number: u64) -> Option<Message<'a>> {
        self.bytes(number).map(Message::parse)
    }

    /// A list of numbers, which can be packed into a single field.
    pub fn numbers(&self, number: u64) -> Vec<u64> {
        let mut numbers = vec![];
        for field in self.all(number) {
            match field {
                Field::Number(value) => numbers.push(value),
                Field::Bytes(mut bytes) => {
                    while !bytes.is_empty() {
                        numbers.push(varint(&mut bytes));
                    }
                }
            }
        }
        numbers
    }
}

/// A single value: a constant, a bound, or what's added to all others.
#[derive(Clone, Debug, PartialEq)]
pub enum Scalar<'a> {
    Null,
    /// Booleans, whole numbers, the bits of floats, and decimals without their point.
    Number(i128),
    Text(&'a [u8]),
    /// Of a list, or the fields of a struct. A map has a struct with two fields for each entry.
    Several(Vec<Scalar<'a>>),
}

impl<'a> Scalar<'a> {
    pub fn parse(bytes: &'a [u8], ty: &DType) -> Self {
        let message = Message::parse(bytes);
        let Some((kind, value)) = message.0.last() else { broken("a single value in it is missing") };
        let ty = ty.stored();
        match (kind, *value, &ty.kind) {
            // Nobody wants to know what the value of such a type is.
            (1, ..) | (.., Kind::Other(_)) => Scalar::Null,
            (2, Field::Number(value), Kind::Boolean) => Scalar::Number((value != 0) as i128),
            // The sign is the lowest bit.
            (3, Field::Number(value), Kind::Number(number)) if !number.is_float() => Scalar::Number(number.checked(((value >> 1) as i64 ^ -((value & 1) as i64)) as i128)),
            (4, Field::Number(value), Kind::Number(number)) if !number.is_float() => Scalar::Number(number.checked(value as i128)),
            (4 | 10, Field::Number(value), Kind::Number(Number::F16)) => Scalar::Number(Number::F16.checked(value as i128)),
            (5, Field::Number(value), Kind::Number(Number::F32)) | (6, Field::Number(value), Kind::Number(Number::F64)) => Scalar::Number(value as i128),
            (7 | 8, Field::Bytes(bytes), Kind::Text | Kind::Binary) => Scalar::Text(bytes),
            (8, Field::Bytes(bytes), Kind::Decimal { .. }) => Scalar::Number(decimal(bytes)),
            (9, Field::Bytes(bytes), _) => Scalar::Several(Scalar::several(bytes, ty)),
            _ => broken("a single value in it has another type than its column"),
        }
    }

    fn several(bytes: &'a [u8], ty: &DType) -> Vec<Self> {
        let message = Message::parse(bytes);
        let values = message.list(1);
        match &ty.kind {
            Kind::List(of) | Kind::FixedList(of, _) => values.map(|value| Scalar::parse(value, of)).collect(),
            Kind::Map(entry) => values.map(|value| Scalar::parse(value, entry)).collect(),
            Kind::Struct(fields) => {
                let values: Vec<&[u8]> = values.collect();
                require(values.len() == fields.len(), "a single value in it has other fields than its column");
                values.into_iter().zip(&**fields).map(|(value, (_, ty))| Scalar::parse(value, ty)).collect()
            }
            _ => broken("a single value in it has another type than its column"),
        }
    }
}

/// A whole number with 1 to 32 bytes, the least significant one first.
pub fn decimal(bytes: &[u8]) -> i128 {
    require(!bytes.is_empty(), "a decimal in it is empty");
    let fill = if bytes[bytes.len() - 1] >= 0x80 { 0xff } else { 0 };
    // What doesn't fit in 128 bits has more than 38 digits.
    let (start, rest) = bytes.split_at(bytes.len().min(16));
    let mut all = [fill; 16];
    all[..start.len()].copy_from_slice(start);
    let number = i128::from_le_bytes(all);
    require(rest.iter().all(|byte| *byte == fill) && (number < 0) == (fill == 0xff), "a decimal in it has more than 38 digits");
    number
}
