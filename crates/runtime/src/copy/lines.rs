//! Collects the lines that a query returns, and writes them in order.

use super::{Copy, RowWriter, Target, in_order::{Consumer, InOrder}};
use crate::{Result, limit::Reservation, schedule::{Cancel, Stop}};
use compiler::{OutputColumn, Text};
use std::{mem::{replace, take}, ops::Range};

/// Blocks that are smaller than that are written together.
const SMALL: usize = 1 << 18;

/// The lines of a file while they are written.
pub struct Lines<'a> {
    copy: &'a Copy<'a>,
    blocks: InOrder<Written<'a>>,
}

/// Several lines, one after the other.
#[derive(Default)]
struct Block {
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
        Ok(Lines { copy, blocks: InOrder::new(Written::new(copy)?, copy.most_waiting()) })
    }
}

impl Target for Lines<'_> {
    fn start_again(&self) -> Result<()> {
        self.blocks.start_again(Written::new(self.copy)?);
        Ok(())
    }

    fn only(&self, needed: Range<usize>) {
        self.blocks.change(|written| written.needed = needed);
    }

    fn writer(&self, stop: Stop, are_some: bool) -> Box<dyn RowWriter + Send + '_> {
        Box::new(LineWriter { to: self, stop, are_some, part: 0, block: Block::default(), usual: 0, reservation: self.copy.memory.nothing() })
    }

    fn finish(self: Box<Self>, _: &Cancel) -> Result<usize> {
        self.blocks.finish()?.finish()
    }
}

/// A thread's end of it.
struct LineWriter<'a, 'b> {
    to: &'a Lines<'b>,
    stop: Stop,
    /// Whether some rows may be left out.
    are_some: bool,
    /// The number of the part of the table that the rows are from.
    part: usize,
    /// What it has so far. The next one probably gets as large as the last one.
    block: Block,
    usual: usize,
    reservation: Reservation<'b>,
}

impl<'b> LineWriter<'_, 'b> {
    /// Also returns its size.
    fn take_block(&mut self) -> Option<((Block, Reservation<'b>), usize)> {
        if self.block.rows == 0 {
            return None;
        }
        self.usual = self.block.bytes.len();
        let reservation = replace(&mut self.reservation, self.to.copy.memory.nothing());
        let block = take(&mut self.block);
        let size = block.bytes.capacity();
        Some(((block, reservation), size))
    }
}

impl RowWriter for LineWriter<'_, '_> {
    fn start_part(&mut self, number: usize) {
        self.part = number;
        self.to.blocks.start(number);
    }

    unsafe fn add(&mut self, rows: &[i64], width: usize, columns: &[OutputColumn]) -> Result<()> {
        let at = columns[0].value;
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
        if bytes.len() >= self.to.copy.options.block && let Some((block, size)) = self.take_block() {
            self.to.blocks.add(self.part, block, size)?;
            self.to.blocks.wait(self.part, || self.stop.is_stopped());
        }
        Ok(())
    }

    fn end_part(&mut self) -> Result<()> {
        let last = self.take_block();
        self.to.blocks.end(self.part, last)
    }

    fn pass_on_rest(&mut self) -> Result<()> {
        let Some((block, size)) = self.take_block() else { return Ok(()) };
        self.to.blocks.add(self.part, block, size)
    }
}
