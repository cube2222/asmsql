//! Batches of rows, the way that generated code reads them.
//!
//! It never checks any of this, so whoever makes a batch has to guarantee what's said here. That's the case for files as well that come from somebody that nobody trusts.

/// How many rows the generated code gets at once. A multiple of 64, so that batches start at whole
/// words of a bitmap.
pub const BATCH: usize = 2048;

/// Generated code can go through a batch in steps of so many rows, also at its end.
pub const ROWS_PER_STEP: usize = 8;

/// One column of a batch.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ColumnBatch {
    /// A value for each row, with anything in place of nulls. They don't have to be aligned, and
    /// it must be possible to read up to the next multiple of [`ROWS_PER_STEP`].
    pub values: *const u8,
    /// A bit for each row, set if it isn't null. Only used by the code for batches with nulls. It must
    /// be possible to read up to the next multiple of 64 rows.
    pub valid: *const u8,
}

/// A string the way generated code sees it: its length in 32 bits, and then all of its bytes with zeros after
/// them, or the first 4 bytes and the address of all of them.
///
/// It must be possible to read [`TEXT_SLACK`] bytes after the end of a string.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Bytes {
    pub first: u64,
    pub rest: u64,
}

/// The most bytes that a string can have without an address.
pub const SHORT_TEXT: usize = 12;

/// How many bytes have to be readable after a string that has an address.
pub const TEXT_SLACK: usize = 64;

impl Bytes {
    /// Stands for something that isn't known. No string is as long as that.
    pub const UNKNOWN: Bytes = Bytes { first: u64::MAX, rest: 0 };

    /// It's only valid as long as the bytes are, if there are more than [`SHORT_TEXT`].
    pub fn new(bytes: &[u8]) -> Bytes {
        let number = |from: usize, to: usize| {
            let bytes = &bytes[from.min(bytes.len())..to.min(bytes.len())];
            bytes.iter().rev().fold(0, |number, byte| number << 8 | *byte as u64)
        };
        let len = u32::try_from(bytes.len()).expect("a string has less than 4 GB");
        let rest = if bytes.len() <= SHORT_TEXT { number(4, SHORT_TEXT) } else { bytes.as_ptr() as u64 };
        Bytes { first: number(0, 4) << 32 | len as u64, rest }
    }

    pub fn len(&self) -> usize {
        self.first as u32 as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether the bytes are somewhere else.
    pub fn has_address(&self) -> bool {
        self.len() > SHORT_TEXT
    }

    /// # Safety
    /// If it has an address, there must be a string, for as long as the result is used.
    pub unsafe fn bytes(&self) -> &[u8] {
        let start = if self.has_address() { self.rest as *const u8 } else { (&raw const *self).cast::<u8>().wrapping_add(4) };
        unsafe { std::slice::from_raw_parts(start, self.len()) }
    }
}
