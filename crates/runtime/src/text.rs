//! Memory for strings that have to outlive the pages that they are from.

use crate::{
    Result,
    limit::{QueryMemory, Reservation},
    sink::BATCH,
};
use compiler::{GroupState, Layout, TEXT_SLACK, Text};
use std::{cmp::Ordering, ptr::null_mut};

/// Copies of strings. They never move.
pub struct Texts<'a> {
    memory: &'a QueryMemory,
    /// Each one is used up to its length, and has more room than that.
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
        let to = self.allocate(text.len())?;
        unsafe { to.copy_from_nonoverlapping(text.rest as *const u8, text.len()) };
        Ok(Text { rest: to as u64, ..text })
    }

    /// Memory for this many bytes. What comes after them can be read as well.
    fn allocate(&mut self, bytes: usize) -> Result<*mut u8> {
        let needed = bytes + TEXT_SLACK;
        if self.chunks.last().is_none_or(|chunk| chunk.capacity() - chunk.len() < needed) {
            let next = self.chunks.last().map_or(FIRST_CHUNK, |chunk| (2 * chunk.capacity()).min(LARGEST_CHUNK)).max(needed);
            self.reservations.push(self.memory.reserve(next)?);
            self.chunks.push(Vec::with_capacity(next));
        }
        let chunk = self.chunks.last_mut().unwrap();
        let start = chunk.spare_capacity_mut().as_mut_ptr().cast();
        unsafe { chunk.set_len(chunk.len() + bytes) };
        Ok(start)
    }

    /// The memory, for as long as someone uses the strings.
    pub fn into_chunks(self) -> Vec<Vec<u8>> {
        self.chunks
    }
}

/// The strings of a thread's groups. While generated code goes through a batch, some of them still point into it.
pub struct GroupTexts<'a> {
    texts: Texts<'a>,
    /// See [`GroupState::new_texts`] and [`GroupState::better_texts`].
    new: Vec<*mut Text>,
    better: Vec<*mut Text>,
}

// The pointers only mean something during a batch.
unsafe impl Send for GroupTexts<'_> {}

impl<'a> GroupTexts<'a> {
    pub fn new(layout: &Layout, memory: &'a QueryMemory) -> Self {
        // Generated code always writes to the next place, and only sometimes moves on.
        let list = || vec![null_mut(); if layout.texts.is_empty() { 0 } else { layout.texts.len() * BATCH + 1 }];
        GroupTexts { texts: Texts::new(memory), new: list(), better: list() }
    }

    /// Lets generated code add strings.
    pub fn start(&mut self, state: &mut GroupState) {
        (state.new_texts, state.better_texts) = (self.new.as_mut_ptr(), self.better.as_mut_ptr());
        if let Some(chunk) = self.texts.chunks.last_mut() {
            let room = chunk.spare_capacity_mut();
            state.copies = room.as_mut_ptr().cast();
            state.copies_end = unsafe { state.copies.add(room.len() - TEXT_SLACK) };
        }
    }

    /// Copies the strings that generated code has left, so that none of them needs the batch anymore.
    ///
    /// # Safety
    /// Generated code must have run with the state from `start`, and the batch and all groups must still be there.
    pub unsafe fn finish(&mut self, state: &GroupState) -> Result<()> {
        if let Some(chunk) = self.texts.chunks.last_mut() {
            unsafe { chunk.set_len(state.copies.offset_from(chunk.as_ptr()) as usize) };
        }
        for &text in &self.new[..state.new_text_count as usize] {
            unsafe { *text = self.texts.keep(*text)? };
        }
        for i in 0..state.better_text_count as usize {
            unsafe { self.keep_better(self.better[i].cast())? };
        }
        Ok(())
    }

    /// Copies the largest or smallest text of a group to the group's own room, see [`Merge::Text`](compiler::Merge::Text).
    /// If the values are sorted, every row can have a better one, and copies of all of them would take far too much
    /// memory.
    unsafe fn keep_better(&mut self, fields: *mut [u64; 3]) -> Result<()> {
        let [first, rest, mut room] = unsafe { *fields };
        let text = Text { first, rest };
        if !text.has_address() || rest == room {
            // It was replaced again, or it's in the list twice.
            return Ok(());
        }
        // The size of the room comes right before it.
        let size = if room == 1 { 0 } else { unsafe { (room as *const u64).sub(1).read_unaligned() as usize } };
        if text.len() > size {
            let size = text.len().max(2 * size);
            let start = self.texts.allocate(size + 8)?.cast::<u64>();
            unsafe { start.write_unaligned(size as u64) };
            room = start.wrapping_add(1) as u64;
        }
        unsafe {
            (room as *mut u8).copy_from_nonoverlapping(rest as *const u8, text.len());
            *fields = [first, room, room];
        }
        Ok(())
    }

    pub fn into_chunks(self) -> Vec<Vec<u8>> {
        self.texts.into_chunks()
    }
}

/// The order of two texts, given their numbers.
///
/// # Safety
/// There have to be strings at their addresses.
pub unsafe fn compare(a: &[i64], b: &[i64]) -> Ordering {
    let text = |numbers: &[i64]| Text { first: numbers[0] as u64, rest: numbers[1] as u64 };
    unsafe { text(a).bytes().cmp(text(b).bytes()) }
}
