//! The Thrift compact protocol, which Parquet's metadata is written in.
//!
//! Structs are read in a single pass, field by field:
//!
//! ```text
//! let mut field = Field::default();
//! while reader.next(&mut field) {
//!     match field.id {
//!         1 => rows = reader.zigzag(),
//!         _ => reader.skip(field.kind),
//!     }
//! }
//! ```
//!
//! Nothing here can be trusted, see [`broken`](crate::broken).

use crate::broken::{broken, require};

/// How deep the values of fields that nobody knows can be nested.
const DEEPEST: usize = 64;

pub struct Reader<'a> {
    pub data: &'a [u8],
    pub pos: usize,
}

#[derive(Clone, Copy, Default)]
pub struct Field {
    pub id: i64,
    pub kind: Kind,
}

/// The type of a value, as a number in the protocol.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct Kind(u8);

impl Kind {
    /// The value of a boolean field, which is part of its type.
    pub fn is_true(self) -> bool {
        self.0 == 1
    }
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data, pos: 0 }
    }

    pub fn is_empty(&self) -> bool {
        self.pos >= self.data.len()
    }

    /// How many bytes come after the current position, which is never after the end.
    fn left(&self) -> usize {
        self.data.len() - self.pos
    }

    #[inline(always)]
    pub fn byte(&mut self) -> u8 {
        let Some(byte) = self.data.get(self.pos) else { too_short() };
        self.pos += 1;
        *byte
    }

    #[inline(always)]
    pub fn bytes(&mut self, n: usize) -> &'a [u8] {
        let Some(bytes) = self.data.get(self.pos..).and_then(|rest| rest.get(..n)) else { too_short() };
        self.pos += n;
        bytes
    }

    /// Most of them have a single byte.
    #[inline(always)]
    pub fn varint(&mut self) -> u64 {
        let first = self.byte() as u64;
        if first < 0x80 { first } else { self.longer_varint(first & 0x7f) }
    }

    fn longer_varint(&mut self, mut value: u64) -> u64 {
        let mut shift = 7;
        loop {
            let b = self.byte();
            value |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return value;
            }
            shift += 7;
            require(shift < 64, "a number has too many bytes");
        }
    }

    pub fn zigzag(&mut self) -> i64 {
        let v = self.varint();
        (v >> 1) as i64 ^ -((v & 1) as i64)
    }

    /// A size or a count, which the format stores as a signed number of 32 bits.
    pub fn size(&mut self) -> usize {
        let size = self.zigzag();
        require((0..=i32::MAX as i64).contains(&size), "a size is negative or too large");
        size as usize
    }

    /// The same for one with 64 bits.
    pub fn large_size(&mut self) -> u64 {
        let size = self.zigzag();
        require(size >= 0, "a size is negative");
        size as u64
    }

    pub fn string(&mut self) -> String {
        let len = self.varint() as usize;
        String::from_utf8_lossy(self.bytes(len)).into_owned()
    }

    /// Moves on to the next field of a struct. Returns false at its end. The value has to be read
    /// or skipped before the next call.
    pub fn next(&mut self, field: &mut Field) -> bool {
        let header = self.byte();
        if header == 0 {
            return false;
        }
        field.kind = Kind(header & 15);
        field.id = if header >> 4 == 0 { self.zigzag() } else { field.id.wrapping_add((header >> 4) as i64) };
        true
    }

    /// Reads the items of a list, one per call.
    pub fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> T) -> Vec<T> {
        let (len, _) = self.list_header();
        (0..len).map(|_| item(self)).collect()
    }

    fn list_header(&mut self) -> (usize, Kind) {
        let header = self.byte();
        let len = if header >> 4 == 15 { self.varint() as usize } else { (header >> 4) as usize };
        // Each item has at least one byte.
        require(len <= self.left(), "a list has more items than there are");
        (len, Kind(header & 15))
    }

    /// Skips the value of a field.
    pub fn skip(&mut self, kind: Kind) {
        self.skip_nested(kind, 0);
    }

    fn skip_nested(&mut self, kind: Kind, depth: usize) {
        // Booleans are part of the type.
        if !matches!(kind.0, 1 | 2) {
            self.skip_item(kind, depth);
        }
    }

    fn skip_item(&mut self, kind: Kind, depth: usize) {
        require(depth < DEEPEST, "the metadata is nested too deeply");
        match kind.0 {
            1..=3 => _ = self.byte(),
            4..=6 => _ = self.varint(),
            7 => _ = self.bytes(8),
            8 => {
                let len = self.varint() as usize;
                self.bytes(len);
            }
            9 | 10 => {
                let (len, kind) = self.list_header();
                (0..len).for_each(|_| self.skip_item(kind, depth + 1));
            }
            12 => {
                let mut field = Field::default();
                while self.next(&mut field) {
                    self.skip_nested(field.kind, depth + 1);
                }
            }
            _ => broken("the metadata has an unknown type"),
        }
    }
}

#[cold]
fn too_short() -> ! {
    broken("something ends too early")
}
