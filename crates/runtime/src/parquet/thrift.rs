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

    pub fn byte(&mut self) -> u8 {
        self.pos += 1;
        self.data[self.pos - 1]
    }

    pub fn bytes(&mut self, n: usize) -> &'a [u8] {
        self.pos += n;
        &self.data[self.pos - n..self.pos]
    }

    pub fn varint(&mut self) -> u64 {
        let (mut value, mut shift) = (0, 0);
        loop {
            let b = self.byte();
            value |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return value;
            }
            shift += 7;
        }
    }

    pub fn zigzag(&mut self) -> i64 {
        let v = self.varint();
        (v >> 1) as i64 ^ -((v & 1) as i64)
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
        field.id = if header >> 4 == 0 { self.zigzag() } else { field.id + (header >> 4) as i64 };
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
        (len, Kind(header & 15))
    }

    /// Skips the value of a field.
    pub fn skip(&mut self, kind: Kind) {
        match kind.0 {
            // Booleans are part of the type.
            1 | 2 => {}
            _ => self.skip_item(kind),
        }
    }

    fn skip_item(&mut self, kind: Kind) {
        match kind.0 {
            1..=3 => self.pos += 1,
            4..=6 => _ = self.varint(),
            7 => self.pos += 8,
            8 => {
                let len = self.varint() as usize;
                self.pos += len;
            }
            9 | 10 => {
                let (len, kind) = self.list_header();
                (0..len).for_each(|_| self.skip_item(kind));
            }
            12 => {
                let mut field = Field::default();
                while self.next(&mut field) {
                    self.skip(field.kind);
                }
            }
            kind => panic!("unknown Thrift type {kind}"),
        }
    }
}
