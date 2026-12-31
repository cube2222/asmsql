//! Rows as they come from the server. They stay in one piece, because generated code goes through them later, and knows what it's looking for.

use crate::{Result, error::broken, messages::{Fields, HEADER, header}};
use std::{ops::Range, sync::{Arc, Mutex}};

/// How much is read before rows are passed on. A few buffers of this size fit into the cache of a core, and it's far more than what passing one on costs.
pub const SIZE: usize = 256 << 10;

/// How many bytes can be read after the last row. Generated code reads texts in larger steps than single bytes, also at their end.
pub const SLACK: usize = 64;

/// How many buffers nobody uses right now are kept.
const KEPT: usize = 8;

/// Buffers that are used again and again. Getting new ones from the system for each piece would take longer than filling them.
#[derive(Clone, Default)]
pub struct Buffers(Arc<Mutex<Vec<Vec<u8>>>>);

impl Buffers {
    /// Has room for at least this many bytes, and [`SLACK`] after them.
    pub fn take(&self, len: usize) -> Vec<u8> {
        let size = (len + SLACK).max(SIZE);
        let kept = if size == SIZE { self.0.lock().unwrap().pop() } else { None };
        kept.unwrap_or_else(|| vec![0; size])
    }

    /// One that has grown for a very long row isn't worth keeping.
    pub fn put_back(&self, buffer: Vec<u8>) {
        let mut kept = self.0.lock().unwrap();
        if buffer.len() == SIZE && kept.len() < KEPT {
            kept.push(buffer);
        }
    }
}

/// Some rows of a result, one right after the other. Each is a whole message:
///
/// ```text
/// 'D'   4 bytes: the length, without the first byte   2 bytes: how many values   then for each value: 4 bytes with its length, or -1 for null, and its bytes
/// ```
///
/// The server isn't trusted, and what's checked so far is only that each message is complete, and has the right number of values. Their lengths can still be wrong.
pub struct Rows {
    pub(crate) buffer: Vec<u8>,
    pub(crate) range: Range<usize>,
    pub(crate) count: usize,
    pub(crate) buffers: Buffers,
}

impl Rows {
    /// Rows that didn't come from a [`Connection`](crate::Connection). It's an error if they aren't whole messages.
    pub fn new(messages: &[u8]) -> Result<Rows> {
        let (mut rest, mut count) = (messages, 0);
        while !rest.is_empty() {
            match header(rest)? {
                Some((b'D', len)) if (HEADER + 2..=rest.len()).contains(&len) => rest = &rest[len..],
                _ => return broken("it isn't a row"),
            }
            count += 1;
        }
        let start = SLACK;
        // Whatever is around them has to make no difference.
        let buffer = [&[b'D'; SLACK], messages, &[0xff; SLACK]].concat();
        Ok(Rows { range: start..start + messages.len(), buffer, count, buffers: Buffers::default() })
    }

    /// [`SLACK`] bytes after them can be read as well, but mean nothing.
    pub fn bytes(&self) -> &[u8] {
        &self.buffer[self.range.clone()]
    }

    /// All of the buffer, and where they are in there.
    pub(crate) fn with_slack(&self) -> (&[u8], Range<usize>) {
        (&self.buffer, self.range.clone())
    }

    /// How many there are. It's never 0.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.count
    }

    /// How much memory they take as long as they're there.
    pub fn memory(&self) -> usize {
        self.buffer.len()
    }

    /// Takes rows apart, for small results.
    pub fn iter(&self) -> impl Iterator<Item = Result<Vec<Option<&[u8]>>>> {
        let mut rest = self.bytes();
        (0..self.count).map(move |_| {
            let len = i32::from_be_bytes(rest[1..HEADER].try_into().expect("there are four")) as usize + 1;
            let (row, others) = rest.split_at(len);
            rest = others;
            values(Fields(&row[HEADER..]))
        })
    }
}

fn values(mut fields: Fields<'_>) -> Result<Vec<Option<&[u8]>>> {
    let count = fields.int16()?;
    let values = (0..count).map(|_| match fields.int32()? {
        -1 => Ok(None),
        len => match usize::try_from(len) {
            Ok(len) => fields.bytes(len).map(Some),
            Err(_) => broken("a value has a negative length"),
        },
    });
    let values = values.collect::<Result<_>>()?;
    fields.end()?;
    Ok(values)
}

impl Drop for Rows {
    fn drop(&mut self) {
        self.buffers.put_back(std::mem::take(&mut self.buffer));
    }
}
