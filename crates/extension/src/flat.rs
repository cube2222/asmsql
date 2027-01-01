//! Reads [FlatBuffers](https://flatbuffers.dev/internals/), which is how Vortex files describe themselves, and the schema that Arrow adds to Parquet files.
//!
//! ```text
//! table    where its description starts (i32, backwards) │ fields, in any order
//! description    its size │ the size of the table │ for each field, where it is in the table, or 0 if it isn't there (u16 each)
//! vector   how many there are (u32) │ values. Other tables, texts and vectors are only references (u32, forwards)
//! ```
//!
//! Nothing about them can be trusted, but every access is checked, so the worst that can happen is an error. References only go forwards, so there are no circles. But many of them can lead to the
//! same place, so whoever follows them has to count how many that are.

use crate::{broken, require};

#[derive(Clone, Copy)]
pub struct Table<'a> {
    bytes: &'a [u8],
    at: usize,
}

#[derive(Clone, Copy)]
pub struct Vector<'a> {
    bytes: &'a [u8],
    /// Of the first value.
    at: usize,
    pub len: usize,
}

/// The bytes of a number that has to be there.
pub fn array<const N: usize>(bytes: &[u8], at: usize) -> [u8; N] {
    match at.checked_add(N).and_then(|end| bytes.get(at..end)) {
        Some(bytes) => bytes.try_into().expect("it has this length"),
        None => broken("something in it is shorter than the file says"),
    }
}

pub fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes(array(bytes, at))
}

pub fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(array(bytes, at))
}

pub fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(array(bytes, at))
}

/// Follows a reference.
fn follow(bytes: &[u8], at: usize) -> usize {
    at + u32_at(bytes, at) as usize
}

impl<'a> Table<'a> {
    /// The one that a buffer is about.
    pub fn root(bytes: &'a [u8]) -> Self {
        Table { bytes, at: follow(bytes, 0) }
    }

    /// Where a field is, if it has one. Without it, a number is 0, and a vector is empty.
    fn field(self, number: usize) -> Option<usize> {
        let back = i32::from_le_bytes(array(self.bytes, self.at));
        let description = usize::try_from(self.at as i64 - back as i64).unwrap_or_else(|_| broken("a part of its description is outside of it"));
        let entry = 4 + 2 * number;
        if entry + 2 > u16_at(self.bytes, description) as usize {
            return None;
        }
        let place = u16_at(self.bytes, description + entry) as usize;
        (place > 0).then(|| self.at + place)
    }

    pub fn has(self, number: usize) -> bool {
        self.field(number).is_some()
    }

    pub fn u8(self, number: usize) -> u8 {
        self.field(number).map_or(0, |at| u8::from_le_bytes(array(self.bytes, at)))
    }

    pub fn bool(self, number: usize) -> bool {
        self.u8(number) != 0
    }

    pub fn u16(self, number: usize) -> u16 {
        self.field(number).map_or(0, |at| u16_at(self.bytes, at))
    }

    pub fn u32(self, number: usize) -> u32 {
        self.field(number).map_or(0, |at| u32_at(self.bytes, at))
    }

    pub fn u64(self, number: usize) -> u64 {
        self.field(number).map_or(0, |at| u64_at(self.bytes, at))
    }

    pub fn table(self, number: usize) -> Option<Table<'a>> {
        self.field(number).map(|at| Table { bytes: self.bytes, at: follow(self.bytes, at) })
    }

    pub fn vector(self, number: usize) -> Vector<'a> {
        self.field(number).map_or(Vector { bytes: self.bytes, at: 0, len: 0 }, |at| Vector::at(self.bytes, follow(self.bytes, at)))
    }

    pub fn bytes(self, number: usize) -> &'a [u8] {
        self.vector(number).as_bytes()
    }

    pub fn text(self, number: usize) -> &'a str {
        text(self.bytes(number))
    }
}

fn text(bytes: &[u8]) -> &str {
    std::str::from_utf8(bytes).unwrap_or_else(|_| broken("a name in it isn't text"))
}

impl<'a> Vector<'a> {
    fn at(bytes: &'a [u8], at: usize) -> Self {
        let len = u32_at(bytes, at) as usize;
        // Every value has at least a byte, so nobody makes room for more than there can be.
        require(len <= bytes.len(), "a list in it is longer than the file");
        Vector { bytes, at: at + 4, len }
    }

    fn as_bytes(self) -> &'a [u8] {
        self.bytes.get(self.at..self.at + self.len).unwrap_or_else(|| broken("something in it is shorter than the file says"))
    }

    /// Where a value of so many bytes is.
    fn place(self, number: usize, size: usize) -> usize {
        require(number < self.len, "it refers to something that isn't there");
        self.at + number * size
    }

    pub fn u16(self, number: usize) -> u16 {
        u16_at(self.bytes, self.place(number, 2))
    }

    pub fn u32(self, number: usize) -> u32 {
        u32_at(self.bytes, self.place(number, 4))
    }

    pub fn table(self, number: usize) -> Table<'a> {
        Table { bytes: self.bytes, at: follow(self.bytes, self.place(number, 4)) }
    }

    pub fn text(self, number: usize) -> &'a str {
        text(Vector::at(self.bytes, follow(self.bytes, self.place(number, 4))).as_bytes())
    }

    /// The bytes of a value that is stored in place.
    pub fn value<const N: usize>(self, number: usize) -> [u8; N] {
        array(self.bytes, self.place(number, N))
    }

    pub fn tables(self) -> impl ExactSizeIterator<Item = Table<'a>> {
        (0..self.len).map(move |number| self.table(number))
    }
}
