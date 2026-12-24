//! The strings of a page, however they are stored.

use super::{
    column::{Delta, Values, gather},
    metadata::Encoding,
};
use crate::kernels::decode_text;
use compiler::{ColumnType, ROWS_PER_STEP, TEXT_DECODE_SLACK, TEXT_SLACK, Text, TextDecoder, TextInput};
use std::ptr::{null, null_mut};

/// Memory for the strings of a batch, which is reused for the next one, and for what it takes to find them.
#[derive(Default)]
pub struct StringBuffers {
    used: Vec<Vec<u8>>,
    unused: Vec<Vec<u8>>,
    lengths: Vec<u32>,
    shared: Vec<u32>,
    addresses: Vec<*const u8>,
    texts: Vec<Text>,
}

// Nobody follows the addresses after a call.
unsafe impl Send for StringBuffers {}

impl StringBuffers {
    pub fn start_batch(&mut self) {
        self.unused.append(&mut self.used);
    }

    /// Keeps what's in a buffer until the next batch. The buffer can then be used for something else.
    pub fn keep(&mut self, buffer: &mut Vec<u8>) {
        self.used.push(std::mem::replace(buffer, self.unused.pop().unwrap_or_default()));
    }
}

/// If at most one in this many strings is needed, only these are read, and the lengths of the others are added up.
const FEW: usize = 16;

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

    /// Finds the next strings. They are valid as long as the page is, and until the buffers are used for the next batch.
    pub fn read(&mut self, to: &mut [Text], buffers: &mut StringBuffers) {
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
                let mut buffer = buffers.unused.pop().unwrap_or_default();
                buffer.resize(buffer.len().max(len + TEXT_SLACK.max(TEXT_DECODE_SLACK)), 0);
                input.buffer = buffer.as_mut_ptr();
                buffers.used.push(buffer);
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

impl Strings<'_> {
    /// Finds some of the next `count` strings, by position and in order, and moves on by all of them. After the positions come
    /// 7 zeros, and `to` needs room for 7 more strings.
    pub fn pick(&mut self, count: usize, positions: &[u32], to: &mut [Text], buffers: &mut StringBuffers) {
        if let Stored::Lengths(lengths) = &mut self.stored
            && positions.len() * FEW <= count
        {
            let StringBuffers { lengths: all, shared: picked, addresses, .. } = buffers;
            let lengths = read_numbers(lengths, count, all);
            let len = |lengths: &[u32]| lengths.iter().sum::<u32>() as usize;
            let mut done = 0;
            addresses.clear();
            picked.clear();
            for &position in positions {
                self.next = self.next.wrapping_add(len(&lengths[done..position as usize]));
                addresses.push(self.next);
                picked.push(lengths[position as usize]);
                done = position as usize;
            }
            self.next = self.next.wrapping_add(len(&lengths[done..]));
            if !positions.is_empty() {
                let mut input = TextInput { next: addresses.as_ptr().cast(), lengths: picked.as_ptr(), shared: null(), before: null(), buffer: null_mut() };
                unsafe { decode_text(TextDecoder::Addresses)(&mut input, positions.len(), to.as_mut_ptr()) };
            }
            return;
        }
        let mut all = std::mem::take(&mut buffers.texts);
        all.resize(all.len().max(count), Text::default());
        self.read(&mut all[..count], buffers);
        assert!(to.len() >= positions.len().next_multiple_of(ROWS_PER_STEP));
        unsafe { gather(ColumnType::Text, all.as_ptr().cast(), positions.as_ptr(), positions.len(), to.as_mut_ptr().cast()) };
        buffers.texts = all;
    }
}

fn read_numbers<'a>(values: &mut Values, count: usize, to: &'a mut Vec<u32>) -> &'a [u32] {
    to.resize(count + ROWS_PER_STEP, 0);
    let bytes = unsafe { std::slice::from_raw_parts_mut(to.as_mut_ptr().cast(), size_of_val(&to[..])) };
    values.read(count, bytes, &mut vec![]);
    &to[..count]
}
