//! Memory for strings that have to outlive the pages that they are from.

use crate::{
    Result,
    kernels::sorter,
    limit::{QueryMemory, Reservation},
    sink::BATCH,
    sort::NO_SORT_STATE,
};
use compiler::{Bytes, GroupState, Layout, NewText, SortState, Sorter, TEXT_SLACK, TextRoom, json_values::MISSING};
use std::{cmp::Ordering, ptr::null_mut, sync::Mutex};

/// Copies of strings. They never move.
pub struct Texts<'a> {
    memory: &'a QueryMemory,
    /// Where copies go. Strings that are used together can share a room of their own.
    rooms: Vec<TextRoom>,
    /// How much memory each of them has.
    bytes: Vec<usize>,
    /// The largest size of a chunk, unless a single string needs more.
    largest: usize,
    chunks: Vec<TextChunk<'a>>,
}

/// Some of the strings of a room.
struct TextChunk<'a> {
    room: usize,
    bytes: Vec<u8>,
    reservation: Option<Reservation<'a>>,
}

/// So that tests notice if something still uses the strings.
#[cfg(debug_assertions)]
impl Drop for TextChunk<'_> {
    fn drop(&mut self) {
        unsafe { self.bytes.as_mut_ptr().write_bytes(0xdd, self.bytes.capacity()) };
    }
}

// The pointers are to memory that it owns.
unsafe impl Send for Texts<'_> {}
unsafe impl Sync for Texts<'_> {}

/// Texts that threads have left because others still have their addresses. They count until someone takes them.
pub struct LeftTexts<'a> {
    memory: &'a QueryMemory,
    chunks: Mutex<Vec<Vec<u8>>>,
}

impl<'a> LeftTexts<'a> {
    pub fn new(memory: &'a QueryMemory) -> Self {
        LeftTexts { memory, chunks: Mutex::default() }
    }

    /// Everything that was left so far. It doesn't count anymore.
    pub fn take(&self) -> Vec<Vec<u8>> {
        let chunks = std::mem::take(&mut *self.chunks.lock().unwrap());
        self.memory.give_back_reserved(chunks.iter().map(Vec::capacity).sum());
        chunks
    }
}

impl Drop for LeftTexts<'_> {
    fn drop(&mut self) {
        free(self.take());
    }
}

/// Frees texts that nobody uses anymore. Tests notice if somebody does, as for those of a thread.
pub fn free(texts: Vec<Vec<u8>>) {
    for mut bytes in texts {
        if cfg!(debug_assertions) {
            unsafe { bytes.as_mut_ptr().write_bytes(0xdd, bytes.capacity()) };
        }
    }
}

const FIRST_CHUNK: usize = 4 << 10;
const LARGEST_CHUNK: usize = 1 << 20;

impl<'a> Texts<'a> {
    pub fn new(memory: &'a QueryMemory) -> Self {
        Texts::with_rooms(1, LARGEST_CHUNK, memory)
    }

    /// With another size for the largest chunk.
    pub fn with_chunks(largest: Option<usize>, memory: &'a QueryMemory) -> Self {
        Texts::with_rooms(1, largest.unwrap_or(LARGEST_CHUNK), memory)
    }

    fn with_rooms(rooms: usize, largest: usize, memory: &'a QueryMemory) -> Self {
        let none = TextRoom { next: null_mut(), end: null_mut() };
        Texts { memory, rooms: vec![none; rooms], bytes: vec![0; rooms], largest, chunks: vec![] }
    }

    /// The size of the next chunk of a room. It has half of what's there already, so that at most a third of the memory isn't used.
    fn next_size(&self, room: usize) -> usize {
        (self.bytes[room] / 2).clamp(FIRST_CHUNK, self.largest)
    }

    /// The same string, with bytes that stay. Short ones don't need any.
    ///
    /// # Safety
    /// There has to be a string at its address.
    pub unsafe fn keep(&mut self, text: Bytes) -> Result<Bytes> {
        unsafe { self.keep_in(0, text) }
    }

    /// The same in one of several rooms.
    ///
    /// # Safety
    /// There has to be a string at its address.
    unsafe fn keep_in(&mut self, room: usize, text: Bytes) -> Result<Bytes> {
        if !text.has_address() {
            return Ok(text);
        }
        let to = self.allocate_in(room, text.len())?;
        unsafe { to.copy_from_nonoverlapping(text.rest as *const u8, text.len()) };
        Ok(Bytes { rest: to as u64, ..text })
    }

    /// How much memory it has taken.
    pub fn bytes(&self) -> usize {
        self.bytes.iter().sum()
    }

    /// Memory for this many bytes. What comes after them can be read and written as well.
    pub fn allocate(&mut self, bytes: usize) -> Result<*mut u8> {
        // Even if there are none, something can be written there.
        self.allocate_in(0, bytes.max(1))
    }

    fn allocate_in(&mut self, room: usize, bytes: usize) -> Result<*mut u8> {
        self.make_room(room, bytes, self.next_size(room))?;
        let next = &mut self.rooms[room].next;
        let start = *next;
        *next = unsafe { start.add(bytes) };
        Ok(start)
    }

    /// Memory for generated code, which needs room for at least this many bytes, and says how much it used. It rarely needs all of that, so there's several times as
    /// much. Otherwise, most of it would never be used.
    pub fn room(&mut self, bytes: usize) -> Result<&mut TextRoom> {
        let size = self.bytes[0].clamp(2 * bytes, (8 * bytes).max(LARGEST_CHUNK));
        self.make_room(0, bytes, size)?;
        Ok(&mut self.rooms[0])
    }

    /// Makes sure that this many bytes fit into the last chunk of a room. If there has to be a new one, it has at least this size.
    fn make_room(&mut self, room: usize, bytes: usize, size: usize) -> Result<()> {
        let TextRoom { next, end } = &mut self.rooms[room];
        if (*end as usize - *next as usize) < bytes {
            let size = size.max(bytes + TEXT_SLACK);
            let reservation = self.memory.reserve(size)?;
            let mut bytes: Vec<u8> = Vec::with_capacity(size);
            (*next, *end) = (bytes.as_mut_ptr(), unsafe { bytes.as_mut_ptr().add(size - TEXT_SLACK) });
            self.bytes[room] += size;
            self.chunks.push(TextChunk { room, bytes, reservation: Some(reservation) });
        }
        Ok(())
    }

    /// Replaces a string in each of these rows by a copy that stays. A row has `words` numbers, and its string starts at
    /// one of them.
    ///
    /// # Safety
    /// Like `keep_in`.
    pub unsafe fn keep_all(&mut self, mut rows: &mut [i64], words: usize, at: usize) -> Result<()> {
        let copy = sorter(Sorter::CopyTexts { words });
        while !rows.is_empty() {
            let TextRoom { next, end } = self.rooms[0];
            let mut state = SortState { text: at as u64 * 8, copies: next, copies_end: end, ..NO_SORT_STATE };
            let done = unsafe { copy(rows.as_ptr().cast(), rows.len() / words, &mut state) } as usize;
            self.rooms[0].next = state.copies;
            rows = &mut rows[done * words..];
            if let Some(first) = rows.get(at) {
                self.make_room(0, Bytes { first: *first as u64, rest: 0 }.len(), self.next_size(0))?;
            }
        }
        Ok(())
    }

    /// The same for the errors of texts that couldn't be converted.
    ///
    /// # Safety
    /// There has to be an [error](compiler::error_at) at each address, unless it's 0, or stands for a value in JSON that isn't there.
    pub unsafe fn keep_errors(&mut self, rows: &mut [i64], words: usize, at: usize) -> Result<()> {
        for error in rows.iter_mut().skip(at).step_by(words).filter(|error| !matches!(**error as u64, 0 | MISSING)) {
            let bytes = unsafe { compiler::error_bytes(*error as u64) };
            let to = self.allocate(bytes.len())?;
            unsafe { to.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
            *error = to as i64;
        }
        Ok(())
    }

    /// Leaves the memory to others.
    pub fn leave(mut self, to: &LeftTexts<'a>) {
        let chunks = self.chunks.iter_mut().map(|chunk| {
            chunk.reservation.take().expect("only this takes it").keep();
            std::mem::take(&mut chunk.bytes)
        });
        to.chunks.lock().unwrap().extend(chunks);
    }

    /// The memory, for as long as someone uses the strings.
    pub fn into_chunks(mut self) -> Vec<Vec<u8>> {
        self.chunks.iter_mut().map(|chunk| std::mem::take(&mut chunk.bytes)).collect()
    }
}

/// Strings, or pieces of some, that have newer copies or that few groups need.
pub struct OldTexts<'a>(Vec<TextChunk<'a>>);

impl<'a> From<Texts<'a>> for OldTexts<'a> {
    fn from(texts: Texts<'a>) -> Self {
        OldTexts(texts.chunks)
    }
}

impl OldTexts<'_> {
    pub fn bytes(&self) -> usize {
        self.0.iter().map(|chunk| chunk.bytes.capacity()).sum()
    }

    /// The memory, for as long as someone uses the strings.
    pub fn into_chunks(mut self) -> Vec<Vec<u8>> {
        self.0.iter_mut().map(|chunk| std::mem::take(&mut chunk.bytes)).collect()
    }
}

/// The strings of a thread's groups. While generated code goes through a batch, some of them still point into it.
pub struct GroupTexts<'a> {
    /// In one room, for as long as all groups fit in a table.
    texts: Texts<'a>,
    /// With a room for each partition. When a thread merges one, it needs all of its strings.
    by_partition: Option<Texts<'a>>,
    /// See [`GroupState::new_texts`] and [`GroupState::better_texts`].
    new: Vec<NewText>,
    better: Vec<*mut Bytes>,
}

// The pointers only mean something during a batch.
unsafe impl Send for GroupTexts<'_> {}

impl<'a> GroupTexts<'a> {
    pub fn new(layout: &Layout, largest: Option<usize>, memory: &'a QueryMemory) -> Self {
        // Generated code always writes to the next place, and only sometimes moves on.
        let len = if layout.texts.is_empty() { 0 } else { layout.texts.len() * BATCH + 1 };
        let new = vec![NewText { text: null_mut(), room: null_mut() }; len];
        let texts = Texts::with_chunks(largest, memory);
        GroupTexts { texts, by_partition: None, new, better: vec![null_mut(); len] }
    }

    /// Lets generated code add strings. `bits` says how many of the hash choose a partition, if there are any.
    pub fn start(&mut self, state: &mut GroupState, bits: Option<usize>) {
        if self.new.is_empty() {
            return;
        }
        let texts = match bits {
            None => &mut self.texts,
            Some(bits) => self.by_partition.get_or_insert_with(|| Texts::with_rooms(1 << bits, self.texts.largest, self.texts.memory)),
        };
        (state.text_rooms, state.text_shift) = (texts.rooms.as_mut_ptr(), 32 - bits.unwrap_or(0) as u64);
        (state.new_texts, state.better_texts) = (self.new.as_mut_ptr(), self.better.as_mut_ptr());
    }

    /// Copies the strings that generated code has left, so that none of them needs the batch anymore.
    ///
    /// # Safety
    /// Generated code must have run with the state from `start`, and the batch and all groups must still be there.
    pub unsafe fn finish(&mut self, state: &GroupState) -> Result<()> {
        for &NewText { text, room } in &self.new[..state.new_text_count as usize] {
            let texts = if state.text_shift == 32 { &mut self.texts } else { self.by_partition.as_mut().expect("it was needed for the batch") };
            unsafe {
                let room = room.offset_from(texts.rooms.as_ptr()) as usize;
                *text = texts.keep_in(room, *text)?;
            }
        }
        for i in 0..state.better_text_count as usize {
            unsafe { keep_better(self.better[i].cast(), &mut self.texts, 0)? };
        }
        Ok(())
    }

    /// Starts with new copies. All groups still have the old ones, which this returns, until [`Self::keep_again`] was called for each of
    /// them. The ones of the partitions stay for now. `bits` is the same as in [`Self::start`].
    pub fn start_again(&mut self, bits: usize) -> OldTexts<'a> {
        let new = Texts::with_rooms(1, self.texts.largest, self.texts.memory);
        if !self.texts.chunks.is_empty() {
            self.by_partition.get_or_insert_with(|| Texts::with_rooms(1 << bits, self.texts.largest, self.texts.memory));
        }
        std::mem::replace(&mut self.texts, new).into()
    }

    /// The same for a partition.
    pub fn start_partition_again(&mut self, partition: usize) -> OldTexts<'a> {
        OldTexts(self.by_partition.as_mut().map_or(vec![], |texts| {
            (texts.rooms[partition], texts.bytes[partition]) = (TextRoom { next: null_mut(), end: null_mut() }, 0);
            texts.chunks.extract_if(.., |chunk| chunk.room == partition).collect()
        }))
    }

    /// Takes those that can be for groups of any partition. The others stay here.
    pub fn take_mixed(&mut self) -> Self {
        let new = Texts::with_rooms(1, self.texts.largest, self.texts.memory);
        let texts = std::mem::replace(&mut self.texts, new);
        GroupTexts { texts, by_partition: None, new: vec![], better: vec![] }
    }

    /// How much memory all of them take, those of a partition, and those that can belong to any.
    pub fn bytes(&self) -> usize {
        self.mixed() + self.by_partition.as_ref().map_or(0, Texts::bytes)
    }

    pub fn bytes_of(&self, partition: usize) -> usize {
        self.by_partition.as_ref().map_or(0, |texts| texts.bytes[partition])
    }

    pub fn mixed(&self) -> usize {
        self.texts.bytes()
    }

    /// Copies all strings of a group in a partition again.
    ///
    /// # Safety
    /// There has to be such a group, and its old strings.
    pub unsafe fn keep_again(&mut self, group: *mut u8, layout: &Layout, partition: usize) -> Result<()> {
        // Otherwise, they aren't copies of this thread, but belong to groups that are complete.
        if self.by_partition.is_none() {
            return Ok(());
        }
        for &field in &layout.texts {
            let text = unsafe { group.add(layout.fields[field].offset).cast::<Bytes>() };
            if layout.fields[field].merge.has_room() {
                let fields = text.cast::<[u64; 3]>();
                unsafe {
                    // As if it was just found in a batch. Without any text, or if it's a short one, nothing happens.
                    (*fields)[2] = (*fields)[2].min(1);
                    keep_better(fields, self.by_partition.as_mut().expect("it's there"), partition)?;
                }
            } else {
                let texts = self.by_partition.as_mut().expect("it's there");
                unsafe { *text = texts.keep_in(partition, *text)? };
            }
        }
        Ok(())
    }

    /// All of their memory.
    pub fn into_chunks(self) -> Vec<Vec<u8>> {
        [Some(self.texts), self.by_partition].into_iter().flatten().flat_map(Texts::into_chunks).collect()
    }
}

/// Copies a text of a group that a better one can replace to the group's own room, see [`Merge::Text`](compiler::Merge::Text).
/// If the values are sorted, every row can have a better one, and copies of all of them would take far too much
/// memory.
unsafe fn keep_better(fields: *mut [u64; 3], texts: &mut Texts, number: usize) -> Result<()> {
    let [first, rest, mut room] = unsafe { *fields };
    let text = Bytes { first, rest };
    if !text.has_address() || rest == room {
        // It was replaced again, or it's in the list twice.
        return Ok(());
    }
    // The size of the room comes right before it.
    let size = if room == 1 { 0 } else { unsafe { (room as *const u64).sub(1).read_unaligned() as usize } };
    if text.len() > size {
        let size = text.len().max(2 * size);
        let start = texts.allocate_in(number, size + 8)?.cast::<u64>();
        unsafe { start.write_unaligned(size as u64) };
        room = start.wrapping_add(1) as u64;
    }
    unsafe {
        (room as *mut u8).copy_from_nonoverlapping(rest as *const u8, text.len());
        *fields = [first, room, room];
    }
    Ok(())
}

/// The order of two texts, given their numbers.
///
/// # Safety
/// There have to be strings at their addresses.
pub unsafe fn compare(a: &[i64], b: &[i64]) -> Ordering {
    let text = |numbers: &[i64]| Bytes { first: numbers[0] as u64, rest: numbers[1] as u64 };
    unsafe { text(a).bytes().cmp(text(b).bytes()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// They count for as long as they're there, and go to those who ask the list of their own grouping.
    #[test]
    fn left_by_threads() {
        let memory = QueryMemory::new(1 << 20);
        let (left, other) = (LeftTexts::new(&memory), LeftTexts::new(&memory));
        let mut texts = Texts::new(&memory);
        let start = texts.allocate(5).unwrap();
        unsafe { start.copy_from_nonoverlapping(b"hello".as_ptr(), 5) };
        let used = memory.used();
        texts.leave(&left);
        assert!(used > 0 && memory.used() == used && other.take().is_empty());
        let taken = left.take();
        assert_eq!((memory.used(), taken.len(), unsafe { std::slice::from_raw_parts(start, 5) }), (0, 1, &b"hello"[..]));

        let mut texts = Texts::new(&memory);
        texts.allocate(5).unwrap();
        texts.leave(&left);
        drop(left);
        assert_eq!(memory.used(), 0);
    }
}
