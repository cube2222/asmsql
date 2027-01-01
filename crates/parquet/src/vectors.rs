//! Reads vectors: lists of floats of which a query only needs the [numbers](ListQuestion::Numbers), such as for how far they are from another one.
//!
//! In a page, the numbers of all rows are right after each other. So a vector is only an address in there, and nothing is copied:
//!
//! ```text
//! page       levels | 0.1 0.2 0.3 | 0.4 0.5 0.6 | ...
//! vectors             ^ 12 bytes    ^ 12 bytes
//! ```
//!
//! That also goes for pages with Snappy, because floats with random digits can't be compressed, and then they are in there as they are. Only what's in two pieces is put together.
//!
//! Where each vector starts is in the levels, two for each number. But nearly all of them are the same, so they are stored as runs, and nobody has to look at each one:
//!
//! ```text
//! repetition    0 1 1 1 1 1 ... 1 0 1 1 1 ...     a vector starts with 0, and then there's a run of 1s
//! definition    3 3 3 3 3 3 ...                   a single run, if nothing is null
//! ```
//!
//! If vectors have the same length, their runs even have the same bytes. So these are only compared with those of the vector before.

use super::{
    column::ColumnReader,
    content::PageBuffer,
    metadata::ListLevels,
    strings::BatchMemory,
    thrift::Reader,
};
use extension::{BATCH, Buffer, Bytes, ColumnBatch, ColumnType, ListQuestion, ROWS_PER_STEP, ReadMemory, Result, SHORT_TEXT, require};
use kernels::pick::{Picked, bits_at};
use std::slice::{from_raw_parts, from_raw_parts_mut};

/// Buffers that are used again for the next row group.
#[derive(Default)]
pub struct VectorBuffers {
    levels: [Buffer<u8>; 2],
    /// Pages of the current batch, without the last one.
    pages: Vec<PageBuffer>,
    vectors: Vec<Bytes>,
    valid: Vec<u8>,
    /// Those that were in several pieces.
    together: BatchMemory,
    pieces: Vec<u8>,
    lengths: Vec<i32>,
    picked: [Picked; 2],
}

pub struct VectorReader<'a> {
    numbers: ColumnReader<'a>,
    /// How many bytes each number has.
    width: usize,
    list: ListLevels,
    /// The definition level of a number.
    value: u8,
    questions: &'a [ListQuestion],
    levels: [Runs<'a>; 2],
    /// How many entries of the page are left. Null and empty lists have one as well.
    left: usize,
    /// So many of the next vectors are known to have this many numbers, and no nulls.
    known: usize,
    len: usize,
    /// How many of the pages are in use.
    used: usize,
    buffers: &'a mut VectorBuffers,
    memory: &'a ReadMemory<'a>,
}

/// Levels, as they're stored: the same one many times, or packed.
struct Runs<'a> {
    reader: Reader<'a>,
    /// How many bits each level has.
    width: usize,
    /// The level of a run, or where the packed ones start.
    run: Run,
    /// Where it starts.
    at: usize,
    /// How many of them are left, and how many there were.
    left: usize,
    count: usize,
}

enum Run {
    Same(u8),
    Packed(usize),
}

impl<'a> Runs<'a> {
    /// There have to be [`PACKED_SLACK`](kernels::generate::levels::PACKED_SLACK) more bytes after the levels.
    fn new(levels: &'a [u8], most: u8) -> Self {
        Runs { reader: Reader::new(levels), width: (u8::BITS - most.leading_zeros()) as usize, run: Run::Same(0), at: 0, left: 0, count: 0 }
    }

    fn next_run(&mut self) {
        require(!self.reader.is_empty(), "there are fewer levels than values");
        self.at = self.reader.pos;
        let header = self.reader.varint() as usize;
        if header & 1 == 0 {
            (self.run, self.count) = (Run::Same(self.reader.byte()), header >> 1);
        } else {
            // Some writers cut the last group short.
            let len = (header >> 1).saturating_mul(self.width).min(self.reader.data.len() - self.reader.pos);
            (self.run, self.count) = (Run::Packed(self.reader.pos), len * 8 / self.width);
            self.reader.bytes(len);
        }
        self.left = self.count;
    }

    /// The next level, and how many times it comes in a row, up to so many. There can be more of them after that.
    fn next(&mut self, most: usize) -> (u8, usize) {
        // A run can be empty.
        while self.left == 0 {
            self.next_run();
        }
        let most = self.left.min(most);
        let (level, count) = match self.run {
            Run::Same(level) => (level, most),
            Run::Packed(start) => {
                let bits = bits_at(&self.reader.data[start..], (self.count - self.left) * self.width);
                let mask = (1 << self.width) - 1;
                let level = bits & mask;
                // At least 56 bits are there.
                let known = (56 / self.width).min(most);
                (level as u8, (1..known).find(|i| bits >> (i * self.width) & mask != level).unwrap_or(known))
            }
        };
        self.left -= count;
        (level, count)
    }

    /// How many of the next levels are this one, if they are in the same run.
    fn same(&self, level: u8, most: usize) -> usize {
        if matches!(self.run, Run::Same(other) if other == level) { self.left.min(most) } else { 0 }
    }

    /// Where the next level is, if it's the first one of a run.
    fn start(&self) -> Option<usize> {
        if self.left == 0 { Some(self.reader.pos) } else { (self.left == self.count).then_some(self.at) }
    }

    /// Moves on for as long as the bytes from this place on come again, up to so many times. Returns how many times that was. The last time doesn't count, because nobody knows yet whether something
    /// else belongs to it.
    fn skip_repeated(&mut self, from: usize, most: usize) -> usize {
        let Some(to) = self.start().filter(|to| *to > from) else { return 0 };
        let (first, rest) = self.reader.data[from..].split_at(to - from);
        let times = rest.chunks_exact(first.len()).take(most).take_while(|next| *next == first).count().saturating_sub(1);
        if times > 0 {
            (self.reader.pos, self.left) = (to + times * first.len(), 0);
        }
        times
    }
}

/// What's known about the vector of a row so far.
#[derive(Default)]
struct Vector {
    /// How many numbers it has, also counting nulls.
    count: usize,
    has_nulls: bool,
    /// Where they are, if they're all in one piece that stays there.
    start: Option<*const u8>,
}

impl<'a> VectorReader<'a> {
    pub fn new(numbers: ColumnReader<'a>, width: usize, list: ListLevels, value: u8, questions: &'a [ListQuestion], buffers: &'a mut VectorBuffers, memory: &'a ReadMemory<'a>) -> Self {
        buffers.valid.resize(BATCH / 8 + 8, 0);
        VectorReader { numbers, width, list, value, questions, levels: [Runs::new(&[], 1), Runs::new(&[], value)], left: 0, known: 0, len: 0, used: 0, buffers, memory }
    }

    /// Finds the vectors of the next rows, or only of some of them. They stay there until the next call. Long ones don't have their first bytes yet.
    pub fn read(&mut self, rows: usize, only: Option<&[u32]>) -> Result<()> {
        self.start();
        let mut only = only.map(|only| only.iter().map(|row| *row as usize).peekable());
        for row in 0..rows {
            let is_wanted = only.as_mut().is_none_or(|only| only.next_if_eq(&row).is_some());
            let vector = self.next(is_wanted)?;
            if let Some(vector) = vector {
                self.buffers.valid[row / 8] |= 1 << (row % 8);
                self.buffers.vectors[row] = vector;
            }
        }
        Ok(())
    }

    /// Moves on without looking at these rows.
    pub fn skip(&mut self, rows: usize) -> Result<()> {
        for start in (0..rows).step_by(BATCH) {
            self.read(BATCH.min(rows - start), Some(&[]))?;
        }
        Ok(())
    }

    /// What [`Self::read`] has found, for all rows or for some of them: the answer to one of the questions.
    pub fn found(&mut self, question: usize, rows: Option<&[u32]>) -> ColumnBatch {
        let VectorBuffers { vectors, valid, lengths, picked: [of_vectors, of_lengths], .. } = &mut *self.buffers;
        let valid = valid.as_ptr();
        if self.questions[question] == ListQuestion::Length {
            lengths.clear();
            lengths.extend(vectors.iter().map(|vector| (vector.len() / self.width) as i32));
            let all = ColumnBatch { values: lengths.as_ptr().cast(), valid };
            return rows.map_or(all, |rows| of_lengths.pick(all, ColumnType::Int32, rows));
        }
        // Their first bytes come last, because that's the first time that somebody looks at their memory. It's only worth it for those that are needed.
        let add_first = |vector: &mut Bytes| if vector.has_address() { vector.first = vector.first as u32 as u64 | (unsafe { (vector.rest as *const u32).read_unaligned() } as u64) << 32 };
        match rows {
            None => vectors.iter_mut().for_each(add_first),
            Some(rows) => rows.iter().for_each(|row| add_first(&mut vectors[*row as usize])),
        }
        let all = ColumnBatch { values: vectors.as_ptr().cast(), valid };
        rows.map_or(all, |rows| of_vectors.pick(all, ColumnType::Text, rows))
    }

    fn start(&mut self) {
        // Nothing of the last batch is needed anymore.
        self.used = 0;
        let VectorBuffers { vectors, valid, together, .. } = &mut *self.buffers;
        together.start_batch();
        vectors.clear();
        vectors.resize(BATCH + ROWS_PER_STEP, Bytes::default());
        valid.fill(0);
    }

    /// The vector of the next row. If nobody wants it, it can be empty.
    fn next(&mut self, is_wanted: bool) -> Result<Option<Bytes>> {
        self.buffers.pieces.clear();
        if self.known > 0 {
            self.known -= 1;
            self.left -= self.len;
            let mut vector = Vector::default();
            self.add(&mut vector, self.len, self.value, is_wanted);
            return Ok(Some(if is_wanted { self.finish(vector) } else { Bytes::default() }));
        }
        // If the vector starts with a run and ends with one, others can have the same runs.
        let (start, before, page) = (self.levels[0].start(), self.left, self.used);
        let vector = self.look(is_wanted)?;
        if let Some(start) = start && before > 0 && page == self.used {
            let [repetition, definition] = &mut self.levels;
            self.len = before - self.left;
            self.known = repetition.skip_repeated(start, definition.same(self.value, self.left) / self.len);
            definition.left -= self.known * self.len;
        }
        Ok(vector)
    }

    /// The same by looking at its levels.
    fn look(&mut self, is_wanted: bool) -> Result<Option<Bytes>> {
        require(self.has_more()?, "a column has fewer rows than its row group");
        let [repetition, definition] = &mut self.levels;
        require(repetition.next(1).0 == 0, "a row in a column starts in the middle of a list");
        let (level, _) = definition.next(1);
        self.left -= 1;
        if level < self.list.filled {
            return Ok((level >= self.list.present).then(Bytes::default));
        }
        let mut vector = Vector::default();
        self.add(&mut vector, 1, level, is_wanted);
        while self.has_more()? {
            let repetition = &mut self.levels[0];
            // Whether the list goes on. If not, this level is looked at again for the next row.
            let (level, mut count) = repetition.next(self.left);
            if level == 0 {
                repetition.left += count;
                break;
            }
            self.left -= count;
            while count > 0 {
                let (level, same) = self.levels[1].next(count);
                count -= same;
                self.add(&mut vector, same, level, is_wanted);
            }
        }
        Ok(Some(if is_wanted { self.finish(vector) } else { Bytes::default() }))
    }

    /// Opens the next page if this one is done. Returns false if there are no more.
    fn has_more(&mut self) -> Result<bool> {
        while self.left == 0 {
            if self.used == self.buffers.pages.len() {
                self.buffers.pages.push(PageBuffer::default());
            }
            let Some(page) = self.numbers.next_vectors(&mut self.buffers.levels, &mut self.buffers.pages[self.used]) else { return Ok(false) };
            self.used += 1;
            self.left = page.values;
            self.levels = [Runs::new(page.levels[0], 1), Runs::new(page.levels[1], self.value)];
        }
        Ok(true)
    }

    /// Adds the next entries of the page, which all have the same definition level.
    fn add(&mut self, vector: &mut Vector, count: usize, level: u8, is_wanted: bool) {
        let before = vector.count * self.width;
        vector.count += count;
        require(vector.count <= MOST, "a list has more than 4 GB");
        if level < self.value {
            vector.has_nulls = true;
            return;
        }
        if !is_wanted || vector.has_nulls {
            return self.numbers.skip_values(count);
        }
        let here = self.numbers.in_place(count);
        match (vector.start, here) {
            (None, Some(_)) if before == 0 => vector.start = here,
            (Some(start), Some(here)) if start.wrapping_add(before) == here => {}
            _ => {
                let pieces = &mut self.buffers.pieces;
                if let Some(start) = vector.start.take() {
                    pieces.extend_from_slice(unsafe { from_raw_parts(start, before) });
                }
                match here {
                    Some(here) => pieces.extend_from_slice(unsafe { from_raw_parts(here, count * self.width) }),
                    None => self.numbers.add_values(count, pieces),
                }
            }
        }
    }

    fn finish(&mut self, vector: Vector) -> Bytes {
        let len = vector.count * self.width + vector.has_nulls as usize;
        if let (Some(start), false) = (vector.start, vector.has_nulls) {
            return if len > SHORT_TEXT { Bytes { first: len as u64, rest: start as u64 } } else { Bytes::new(unsafe { from_raw_parts(start, len) }) };
        }
        let to = unsafe { from_raw_parts_mut(self.buffers.together.take(len, self.memory), len) };
        // Nobody calculates with a vector that has nulls.
        if vector.has_nulls { to.fill(0) } else { to.copy_from_slice(&self.buffers.pieces) }
        Bytes::new(to)
    }
}

/// The most numbers that a vector can have.
const MOST: usize = (u32::MAX as usize - 1) / size_of::<f64>();

#[cfg(test)]
mod tests {
    use super::*;
    use kernels::generate::levels::PACKED_SLACK;

    /// A run of the same level, or some packed ones with a single bit.
    fn run(level: u8, count: u8) -> Vec<u8> {
        assert!(count < 64, "its header is a single byte");
        vec![count << 1, level]
    }

    fn packed(bits: u8) -> Vec<u8> {
        vec![1 << 1 | 1, bits]
    }

    fn with_levels<T>(runs: &[Vec<u8>], then: impl FnOnce(&mut Runs) -> T) -> T {
        let mut levels = runs.concat();
        let len = levels.len();
        levels.resize(len + PACKED_SLACK, 0);
        then(&mut Runs::new(&levels[..len], 1))
    }

    #[test]
    fn levels_in_a_row() {
        with_levels(&[run(0, 1), run(1, 9), run(1, 0), packed(0b1110_0110), run(0, 2)], |runs| {
            let found: Vec<(u8, usize)> = [1, 5, 100, 100, 100, 100, 2, 100, 100].map(|most| runs.next(most)).into();
            assert_eq!(found, [(0, 1), (1, 5), (1, 4), (0, 1), (1, 2), (0, 2), (1, 2), (1, 1), (0, 2)]);
        });
    }

    /// How many vectors after the first one have the same runs, and the levels that come after them.
    fn repeated(runs: &[Vec<u8>], most: usize) -> (usize, Option<(u8, usize)>) {
        with_levels(runs, |runs| {
            let start = runs.start().expect("nothing was read yet");
            assert_eq!(runs.next(1), (0, 1));
            assert_eq!(runs.next(5), (1, 5));
            let times = runs.skip_repeated(start, most);
            (times, (runs.left > 0 || !runs.reader.is_empty()).then(|| runs.next(100)))
        })
    }

    #[test]
    fn vectors_with_the_same_runs() {
        let vectors = |count: usize| vec![[run(0, 1), run(1, 5)].concat(); count];
        // The last one has to be looked at, because its list could go on.
        assert_eq!(repeated(&vectors(4), 100), (2, Some((0, 1))));
        assert_eq!(repeated(&[vectors(4), vec![run(1, 3)]].concat(), 100), (2, Some((0, 1))));
        assert_eq!(repeated(&[vectors(3), vec![run(0, 7)]].concat(), 100), (1, Some((0, 1))));
        assert_eq!(repeated(&vectors(1), 100), (0, None));
        // As many as there are numbers for.
        assert_eq!(repeated(&vectors(9), 3), (2, Some((0, 1))));
        assert_eq!(repeated(&vectors(9), 0), (0, Some((0, 1))));
        // The next vector starts in the same run as this one ends.
        assert_eq!(repeated(&[run(0, 1), packed(0b0001_1111), run(0, 1)], 100), (0, Some((0, 3))));
    }
}
