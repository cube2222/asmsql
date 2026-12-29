//! Collects the lines that a query returns, and writes them in order.

use super::{Copy, in_order::{Consumer, InOrder}};
use crate::{Result, Rows, limit::{QueryMemory, Reservation}, schedule::{Cancel, Stop, in_parallel}};
use compiler::{OutputColumn, Text};
use std::{mem::take, ops::Range};

/// How many rows a thread copies at once, if they are in memory already.
const ROWS_AT_ONCE: usize = 1 << 13;

/// Blocks that are smaller than that are written together.
const SMALL: usize = 1 << 18;

/// The lines of a file while they are written. If the query runs again in another way, this [starts again](Self::start_again).
pub struct Lines<'a> {
    copy: &'a Copy<'a>,
    blocks: InOrder<Written<'a>>,
}

/// What a thread that makes lines needs of it.
pub trait TakesLines: Sync {
    /// Leaves out all other rows. The writers have to know that they are `some`.
    fn only(&self, needed: Range<usize>);

    fn memory(&self) -> &QueryMemory;

    /// How many bytes a block should have.
    fn block_size(&self) -> usize;

    /// Has to be called for each part of the table, with its number.
    fn start_part(&self, number: usize);

    /// Adds lines to a part. Waits if there are too many already, unless the query stops.
    fn add(&self, part: usize, block: Block, stop: &Stop) -> Result<()>;

    /// Adds the last lines of a part.
    fn end_part(&self, number: usize, block: Block) -> Result<()>;
}

/// Several lines, one after the other.
#[derive(Default)]
pub struct Block {
    bytes: Vec<u8>,
    rows: usize,
    /// Where each line ends, if some of them may be left out.
    ends: Vec<usize>,
}

/// What has been written so far.
struct Written<'a> {
    copy: &'a Copy<'a>,
    /// Which of the rows are needed, and how many came so far.
    needed: Range<usize>,
    rows: usize,
    /// The last blocks, if they were small.
    small: Vec<u8>,
}

impl<'a> Written<'a> {
    fn new(copy: &'a Copy<'a>) -> Result<Self> {
        copy.file.lock().unwrap().start_again()?;
        Ok(Written { copy, needed: 0..usize::MAX, rows: 0, small: copy.start.lock().unwrap().clone() })
    }

    fn write_small(&mut self) -> Result<()> {
        self.copy.file.lock().unwrap().write(&self.small)?;
        self.small.clear();
        Ok(())
    }

    /// Returns how many rows there are.
    fn finish(mut self) -> Result<usize> {
        self.write_small()?;
        Ok(self.rows.min(self.needed.end).saturating_sub(self.needed.start))
    }
}

impl<'a> Consumer for Written<'a> {
    type Item = (Block, Reservation<'a>);

    fn take(&mut self, blocks: Vec<Self::Item>) -> Result<()> {
        for (Block { bytes, rows, ends }, _reservation) in blocks {
            // By their numbers in the block.
            let [first, last] = [self.needed.start, self.needed.end].map(|row| row.saturating_sub(self.rows).min(rows));
            self.rows += rows;
            let place = |row: usize| if row == 0 { 0 } else if row == rows { bytes.len() } else { ends[row - 1] };
            let bytes = &bytes[place(first)..place(last)];
            if bytes.len() < SMALL {
                self.small.extend_from_slice(bytes);
            }
            if self.small.len() >= SMALL || bytes.len() >= SMALL {
                self.write_small()?;
            }
            if bytes.len() >= SMALL {
                self.copy.file.lock().unwrap().write(bytes)?;
            }
        }
        Ok(())
    }
}

impl<'a> Lines<'a> {
    /// If there are rows from before in the file, they are gone.
    pub fn new(copy: &'a Copy<'a>) -> Result<Self> {
        let waiting = (copy.options.waiting * copy.threads).min(copy.memory.left() / 4);
        Ok(Lines { copy, blocks: InOrder::new(Written::new(copy)?, waiting) })
    }

    /// Takes back everything that was written.
    pub fn start_again(&self) -> Result<()> {
        self.blocks.start_again(Written::new(self.copy)?);
        Ok(())
    }

    /// Writes the rows of a result.
    pub fn add_rows(&self, rows: &Rows, cancel: &Cancel) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let (width, column) = (rows.width(), &rows.columns()[0]);
        let (mut tasks, mut room): (Vec<Vec<&[i64]>>, usize) = (vec![], 0);
        for piece in rows.pieces().flat_map(|piece| piece.chunks(ROWS_AT_ONCE * width)) {
            if piece.len() > room {
                tasks.push(vec![]);
                room = ROWS_AT_ONCE * width;
            }
            room -= piece.len();
            tasks.last_mut().expect("there's one").push(piece);
        }
        let threads = self.copy.threads.min(tasks.len());
        let start = || Ok(LineWriter::new(self, Stop::new(cancel), false));
        in_parallel(threads, tasks.into_iter().enumerate(), cancel, start, |writer, (number, pieces)| {
            writer.start_part(number);
            // Their strings are in memory for as long as the rows.
            pieces.into_iter().try_for_each(|piece| unsafe { writer.add(piece, width, column) })?;
            writer.end_part()
        })?;
        Ok(())
    }

    /// Returns how many rows there are.
    pub fn finish(self) -> Result<usize> {
        self.blocks.finish()?.finish()
    }
}

impl TakesLines for Lines<'_> {
    fn only(&self, needed: Range<usize>) {
        self.blocks.change(|written| written.needed = needed);
    }

    fn memory(&self) -> &QueryMemory {
        self.copy.memory
    }

    fn block_size(&self) -> usize {
        self.copy.options.block
    }

    fn start_part(&self, number: usize) {
        self.blocks.start(number);
    }

    fn add(&self, part: usize, block: Block, stop: &Stop) -> Result<()> {
        let bytes = block.bytes.capacity();
        self.blocks.add(part, (block, self.copy.memory.reserve(bytes)?), bytes, || stop.is_stopped())
    }

    fn end_part(&self, number: usize, block: Block) -> Result<()> {
        let bytes = block.bytes.capacity();
        let last = if block.rows > 0 { Some(((block, self.copy.memory.reserve(bytes)?), bytes)) } else { None };
        self.blocks.end(number, last)
    }
}

/// A thread's end of it.
pub struct LineWriter<'a> {
    to: &'a dyn TakesLines,
    stop: Stop,
    /// Whether some rows may be left out.
    are_some: bool,
    /// The number of the part of the table that the rows are from.
    part: usize,
    /// What it has so far. The next one probably gets as large as the last one.
    block: Block,
    usual: usize,
    reservation: Reservation<'a>,
}

impl<'a> LineWriter<'a> {
    pub fn new(to: &'a dyn TakesLines, stop: Stop, are_some: bool) -> Self {
        LineWriter { to, stop, are_some, part: 0, block: Block::default(), usual: 0, reservation: to.memory().nothing() }
    }

    pub fn start_part(&mut self, number: usize) {
        self.part = number;
        self.to.start_part(number);
    }

    /// Adds some rows. Each has `width` numbers, and its line is in this column.
    ///
    /// # Safety
    /// The strings of the lines must be there. They aren't needed anymore afterwards.
    pub unsafe fn add(&mut self, rows: &[i64], width: usize, column: &OutputColumn) -> Result<()> {
        let at = column.value;
        let lines = || rows.chunks_exact(width).map(|row| unsafe { &*row[at..at + 2].as_ptr().cast::<Text>() });
        let bytes = &mut self.block.bytes;
        bytes.reserve(lines().map(Text::len).sum::<usize>().max(self.usual.saturating_sub(bytes.len())));
        self.reservation.grow_to(bytes.capacity())?;
        self.block.rows += rows.len() / width;
        // Generated code writes texts one right after the other, so mostly, all of them can be copied at once.
        let mut run: &[u8] = &[];
        for line in lines() {
            let line = unsafe { line.bytes() };
            if run.as_ptr_range().end == line.as_ptr() {
                run = unsafe { std::slice::from_raw_parts(run.as_ptr(), run.len() + line.len()) };
            } else {
                bytes.extend_from_slice(run);
                run = line;
            }
            if self.are_some {
                self.block.ends.push(bytes.len() + run.len());
            }
        }
        bytes.extend_from_slice(run);
        if bytes.len() >= self.to.block_size() {
            let block = self.take_block();
            self.to.add(self.part, block, &self.stop)?;
        }
        Ok(())
    }

    fn take_block(&mut self) -> Block {
        self.usual = self.block.bytes.len();
        self.reservation.shrink_to(0);
        take(&mut self.block)
    }

    pub fn end_part(&mut self) -> Result<()> {
        let block = self.take_block();
        self.to.end_part(self.part, block)
    }

    /// The rest of a part that has no end because nothing more is needed. This is only for after all threads are done.
    pub fn pass_on_rest(&mut self) -> Result<()> {
        if self.block.rows == 0 {
            return Ok(());
        }
        let block = self.take_block();
        self.to.add(self.part, block, &self.stop)
    }
}
