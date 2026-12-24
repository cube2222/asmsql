//! The strings of a page, however they are stored.

use super::{
    column::{Delta, Values},
    metadata::Encoding,
};
use crate::kernels::decode_text;
use compiler::{ROWS_PER_STEP, TEXT_DECODE_SLACK, TEXT_SLACK, Text, TextDecoder, TextInput};
use std::ptr::{null, null_mut};

/// Memory for the strings of a batch. It's reused for the next one.
#[derive(Default)]
pub struct BatchMemory {
    used: Vec<Vec<u8>>,
    unused: Vec<Vec<u8>>,
}

impl BatchMemory {
    pub fn start_batch(&mut self) {
        self.unused.append(&mut self.used);
    }

    /// Keeps what's in a buffer, which can then be used for something else.
    pub fn keep(&mut self, buffer: &mut Vec<u8>) {
        self.used.push(std::mem::replace(buffer, self.unused.pop().unwrap_or_default()));
    }

    fn take(&mut self, len: usize) -> *mut u8 {
        let mut buffer = self.unused.pop().unwrap_or_default();
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        self.used.push(buffer);
        self.used.last_mut().unwrap().as_mut_ptr()
    }
}

/// Buffers for the numbers that come with strings.
#[derive(Default)]
pub struct LengthBuffers {
    lengths: Vec<u32>,
    shared: Vec<u32>,
}

/// The strings that haven't been read yet.
pub struct Strings<'a> {
    /// The next one, or its length if that comes first.
    next: *const u8,
    stored: Stored<'a>,
}

enum Stored<'a> {
    /// Each string comes after its length.
    Plain,
    /// One comes right after the other. These are their lengths.
    Lengths(Box<Values<'a>>),
    Shared(Box<Shared<'a>>),
}

/// For strings that start with some bytes of the one before, which are left out.
struct Shared<'a> {
    /// How many bytes are left out, and how many aren't.
    shared: Values<'a>,
    lengths: Values<'a>,
    /// The last string that was read, and some bytes after it.
    before: Vec<u8>,
}

impl<'a> Strings<'a> {
    pub fn new(encoding: Encoding, bytes: &'a [u8]) -> Self {
        let (stored, rest) = match encoding {
            Encoding::DeltaLength if !bytes.is_empty() => {
                let (lengths, rest) = Delta::split(bytes);
                (Stored::Lengths(Box::new(lengths)), rest)
            }
            Encoding::DeltaBytes if !bytes.is_empty() => {
                let (shared, rest) = Delta::split(bytes);
                let (lengths, rest) = Delta::split(rest);
                (Stored::Shared(Box::new(Shared { shared, lengths, before: vec![0; TEXT_DECODE_SLACK] })), rest)
            }
            // Pages with only nulls can be empty.
            Encoding::Plain | Encoding::DeltaLength | Encoding::DeltaBytes => (Stored::Plain, bytes),
            _ => unreachable!("these are only for numbers"),
        };
        Strings { next: rest.as_ptr(), stored }
    }

    /// Finds the next strings. They are valid as long as the page is, and until the memory is used for the next batch.
    pub fn read(&mut self, to: &mut [Text], buffers: &mut LengthBuffers, memory: &mut BatchMemory) {
        let count = to.len();
        if count == 0 {
            return;
        }
        let mut input = TextInput { next: self.next, lengths: null(), shared: null(), before: null(), buffer: null_mut() };
        let decoder = match &mut self.stored {
            Stored::Plain => TextDecoder::Plain,
            Stored::Lengths(lengths) => {
                input.lengths = read_numbers(lengths, count, &mut buffers.lengths).as_ptr();
                TextDecoder::Lengths
            }
            Stored::Shared(stored) => {
                let shared = read_numbers(&mut stored.shared, count, &mut buffers.shared);
                let lengths = read_numbers(&mut stored.lengths, count, &mut buffers.lengths);
                let len: usize = shared.iter().chain(lengths).map(|len| *len as usize).sum();
                (input.shared, input.lengths, input.before) = (shared.as_ptr(), lengths.as_ptr(), stored.before.as_ptr());
                input.buffer = memory.take(len + TEXT_SLACK.max(TEXT_DECODE_SLACK));
                TextDecoder::Shared
            }
        };
        unsafe { decode_text(decoder)(&mut input, count, to.as_mut_ptr()) };
        self.next = input.next;
        if let Stored::Shared(stored) = &mut self.stored {
            // The memory may be gone when the next string needs this one.
            stored.before.clear();
            stored.before.extend_from_slice(unsafe { to[count - 1].bytes() });
            stored.before.extend_from_slice(&[0; TEXT_DECODE_SLACK]);
        }
    }
}

fn read_numbers<'a>(values: &mut Values, count: usize, to: &'a mut Vec<u32>) -> &'a [u32] {
    to.resize(count + ROWS_PER_STEP, 0);
    let bytes = unsafe { std::slice::from_raw_parts_mut(to.as_mut_ptr().cast(), size_of_val(&to[..])) };
    values.read(count, bytes, &mut vec![]);
    &to[..count]
}
