//! Writes the Thrift compact protocol, which Parquet's metadata is written in.

/// The numbers of types in the protocol.
const TRUE: u8 = 1;
const FALSE: u8 = 2;
const BYTE: u8 = 3;
const I32: u8 = 5;
const I64: u8 = 6;
const BINARY: u8 = 8;
const LIST: u8 = 9;
const STRUCT: u8 = 12;

/// A struct whose fields are added in the order of their numbers.
#[derive(Clone, Default)]
pub struct Struct {
    bytes: Vec<u8>,
    last: u8,
}

impl Struct {
    fn field(&mut self, number: u8, kind: u8) -> &mut Vec<u8> {
        let distance = number - self.last;
        assert!((1..16).contains(&distance), "fields come in order");
        self.last = number;
        self.bytes.push(distance << 4 | kind);
        &mut self.bytes
    }

    pub fn boolean(mut self, number: u8, value: bool) -> Self {
        self.field(number, if value { TRUE } else { FALSE });
        self
    }

    pub fn byte(mut self, number: u8, value: u8) -> Self {
        self.field(number, BYTE).push(value);
        self
    }

    pub fn int(mut self, number: u8, value: i32) -> Self {
        zigzag(self.field(number, I32), value as i64);
        self
    }

    pub fn long(mut self, number: u8, value: i64) -> Self {
        zigzag(self.field(number, I64), value);
        self
    }

    pub fn binary(mut self, number: u8, value: &[u8]) -> Self {
        let bytes = self.field(number, BINARY);
        varint(bytes, value.len() as u64);
        bytes.extend_from_slice(value);
        self
    }

    pub fn structure(mut self, number: u8, value: Struct) -> Self {
        self.field(number, STRUCT).extend(value.finish());
        self
    }

    pub fn structures(mut self, number: u8, values: Vec<Struct>) -> Self {
        list(self.field(number, LIST), STRUCT, values.len());
        values.into_iter().for_each(|value| self.bytes.extend(value.finish()));
        self
    }

    pub fn ints(mut self, number: u8, values: &[i32]) -> Self {
        list(self.field(number, LIST), I32, values.len());
        values.iter().for_each(|value| zigzag(&mut self.bytes, *value as i64));
        self
    }

    pub fn longs(mut self, number: u8, values: impl ExactSizeIterator<Item = i64>) -> Self {
        list(self.field(number, LIST), I64, values.len());
        values.for_each(|value| zigzag(&mut self.bytes, value));
        self
    }

    pub fn booleans(mut self, number: u8, values: impl ExactSizeIterator<Item = bool>) -> Self {
        list(self.field(number, LIST), TRUE, values.len());
        self.bytes.extend(values.map(|value| if value { TRUE } else { FALSE }));
        self
    }

    pub fn binaries(mut self, number: u8, values: &[impl AsRef<[u8]>]) -> Self {
        list(self.field(number, LIST), BINARY, values.len());
        for value in values.iter().map(AsRef::as_ref) {
            varint(&mut self.bytes, value.len() as u64);
            self.bytes.extend_from_slice(value);
        }
        self
    }

    /// Adds a field if it's there.
    pub fn maybe<T>(self, value: Option<T>, add: impl FnOnce(Self, T) -> Self) -> Self {
        match value {
            Some(value) => add(self, value),
            None => self,
        }
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.bytes.push(0);
        self.bytes
    }
}

fn list(bytes: &mut Vec<u8>, kind: u8, len: usize) {
    if len < 15 {
        bytes.push((len as u8) << 4 | kind);
    } else {
        bytes.push(0xf0 | kind);
        varint(bytes, len as u64);
    }
}

fn zigzag(bytes: &mut Vec<u8>, value: i64) {
    varint(bytes, (value << 1 ^ value >> 63) as u64);
}

pub fn varint(bytes: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        bytes.push(value as u8 | 0x80);
        value >>= 7;
    }
    bytes.push(value as u8);
}
