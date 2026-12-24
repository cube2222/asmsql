//! Memory for strings that have to outlive the pages that they are from.

use crate::{
    Result,
    limit::{QueryMemory, Reservation},
};
use compiler::{TEXT_SLACK, Text};

/// Copies of strings. They never move.
pub struct Texts<'a> {
    memory: &'a QueryMemory,
    chunks: Vec<Vec<u8>>,
    reservations: Vec<Reservation<'a>>,
}

const FIRST_CHUNK: usize = 4 << 10;
const LARGEST_CHUNK: usize = 1 << 20;

impl<'a> Texts<'a> {
    pub fn new(memory: &'a QueryMemory) -> Self {
        Texts { memory, chunks: vec![], reservations: vec![] }
    }

    /// The same string, with bytes that stay. Short ones don't need any.
    ///
    /// # Safety
    /// There has to be a string at its address.
    pub unsafe fn keep(&mut self, text: Text) -> Result<Text> {
        if !text.has_address() {
            return Ok(text);
        }
        let len = text.len() + TEXT_SLACK;
        if self.chunks.last().is_none_or(|chunk| chunk.capacity() - chunk.len() < len) {
            let next = self.chunks.last().map_or(FIRST_CHUNK, |chunk| (2 * chunk.capacity()).min(LARGEST_CHUNK)).max(len);
            self.reservations.push(self.memory.reserve(next)?);
            self.chunks.push(Vec::with_capacity(next));
        }
        let chunk = self.chunks.last_mut().unwrap();
        let start = chunk.len();
        chunk.extend_from_slice(unsafe { text.bytes() });
        // Something has to be there, but the next string can replace it.
        chunk.extend_from_slice(&[0; TEXT_SLACK]);
        chunk.truncate(start + text.len());
        Ok(Text { rest: chunk[start..].as_ptr() as u64, ..text })
    }

    /// The memory, for as long as someone uses the strings.
    pub fn into_chunks(self) -> Vec<Vec<u8>> {
        self.chunks
    }
}
