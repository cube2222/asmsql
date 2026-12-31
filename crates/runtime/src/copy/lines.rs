//! Collects the lines that a query returns, and writes them in order.

use super::{Copy, RowWriter, Target, compressed::{self, CompressedFiles, Part}, in_order::{Consumer, InOrder}, jobs::Jobs, partitions::{Clustered, PartitionReader}};
use crate::{Result, limit::Reservation, schedule::{Cancel, Stop}};
use compiler::{Bytes, OutputColumn};
use std::{mem::{replace, take}, ops::Range, sync::Arc};

/// Blocks that are smaller than that are written together.
const SMALL: usize = 1 << 18;

/// The lines of a file while they are written.
pub struct Lines<'a> {
    copy: &'a Copy<'a>,
    blocks: InOrder<Written<'a>>,
    /// If they have to be compressed before they are written.
    parts: Option<Arc<Parts<'a>>>,
}

type Parts<'a> = Jobs<Part, CompressedFiles<'a>>;

/// Several lines, one after the other.
#[derive(Default)]
struct Block {
    bytes: Vec<u8>,
    rows: usize,
    /// Where each line ends, if some of them may be left out, or if they belong to several files.
    ends: Vec<usize>,
    /// Which bytes belong to which file, if there are partitions.
    parts: Vec<(u32, Range<usize>)>,
}

/// What has been written so far.
struct Written<'a> {
    copy: &'a Copy<'a>,
    /// Which of the rows are needed, and how many came so far.
    needed: Range<usize>,
    rows: usize,
    /// For each file, the last lines if they were few, and how many bytes that is in total.
    small: Vec<Option<Vec<u8>>>,
    waiting: usize,
    most_waiting: usize,
    reservation: Reservation<'a>,
    /// See [`Lines::parts`].
    parts: Option<Arc<Parts<'a>>>,
}

impl<'a> Written<'a> {
    fn new(copy: &'a Copy<'a>, parts: Option<Arc<Parts<'a>>>) -> Result<Self> {
        copy.files.lock().unwrap().start_again()?;
        let mut written = Written { copy, needed: 0..usize::MAX, rows: 0, small: vec![], waiting: 0, most_waiting: copy.most_waiting(), reservation: copy.memory.nothing(), parts };
        // A single file is there in any case.
        if !copy.has_partitions() {
            written.add(0, &[])?;
        }
        Ok(written)
    }

    /// Adds lines to a file.
    fn add(&mut self, number: usize, lines: &[u8]) -> Result<()> {
        if self.small.len() <= number {
            self.small.resize(number + 1, None);
        }
        let small = self.small[number].get_or_insert_with(|| {
            let start = self.copy.start.lock().unwrap().clone();
            self.waiting += start.len();
            start
        });
        if lines.len() < SMALL || self.parts.is_some() {
            small.extend_from_slice(lines);
            self.waiting += lines.len();
        }
        if let Some(parts) = &self.parts {
            if small.len() >= self.copy.options.compressed {
                self.waiting -= small.len();
                parts.add(Part { file: number, lines: take(small) });
            }
        } else if small.len() >= SMALL || lines.len() >= SMALL {
            self.copy.write(number, small)?;
            self.waiting -= small.len();
            small.clear();
        }
        if lines.len() >= SMALL && self.parts.is_none() {
            self.copy.write(number, lines)?;
        }
        if self.waiting > self.most_waiting {
            self.write_all()?;
        }
        // There can be as much room again after them.
        self.reservation.grow_to(2 * self.waiting)
    }

    /// Writes what's left of all files.
    fn write_all(&mut self) -> Result<()> {
        for (number, small) in self.small.iter_mut().enumerate() {
            let Some(small) = small.as_mut().filter(|small| !small.is_empty()) else { continue };
            match &self.parts {
                Some(parts) => parts.add(Part { file: number, lines: take(small) }),
                None => self.copy.write(number, &take(small))?,
            }
        }
        self.waiting = 0;
        self.reservation.shrink_to(0);
        Ok(())
    }

    /// Returns how many rows there are.
    fn finish(mut self) -> Result<usize> {
        // An empty file isn't a compressed one, so there's always something to compress.
        if let Some(parts) = &self.parts && self.rows == 0 && !self.copy.has_partitions() {
            parts.add(Part { file: 0, lines: take(self.small[0].as_mut().expect("it's there from the start")) });
        }
        self.write_all()?;
        Ok(self.rows.min(self.needed.end).saturating_sub(self.needed.start))
    }
}

impl<'a> Consumer for Written<'a> {
    type Item = (Block, Reservation<'a>);

    fn take(&mut self, blocks: Vec<Self::Item>) -> Result<()> {
        for (Block { bytes, rows, ends, parts }, _reservation) in blocks {
            // By their numbers in the block.
            let [first, last] = [self.needed.start, self.needed.end].map(|row| row.saturating_sub(self.rows).min(rows));
            self.rows += rows;
            if self.copy.has_partitions() {
                parts.into_iter().try_for_each(|(number, part)| self.add(number as usize, &bytes[part]))?;
                continue;
            }
            let place = |row: usize| if row == 0 { 0 } else if row == rows { bytes.len() } else { ends[row - 1] };
            self.add(0, &bytes[place(first)..place(last)])?;
        }
        Ok(())
    }
}

impl<'a> Lines<'a> {
    /// If there are rows from before in the file, they are gone.
    pub fn new(copy: &'a Copy<'a>) -> Result<Self> {
        let parts = copy.compresses().then(|| Arc::new(Jobs::new(CompressedFiles::new(copy), copy.most_waiting() / 2)));
        Ok(Lines { copy, blocks: InOrder::new(Written::new(copy, parts.clone())?, copy.most_waiting()), parts })
    }
}

impl<'a> Lines<'a> {
    /// Compresses parts for as long as there are some.
    fn compress(&self, stop: &Stop) -> Result<()> {
        self.parts.as_ref().map_or(Ok(()), |parts| parts.work(stop, |part| compressed::compress(self.copy, part)))
    }

    /// Before a thread makes more of a part of the table. Compressing is better than waiting.
    fn wait(&self, part: usize, stop: &Stop) -> Result<()> {
        let has_work = || self.parts.as_ref().is_some_and(|parts| !parts.is_empty());
        loop {
            self.compress(stop)?;
            self.blocks.wait(part, || stop.is_stopped() || has_work());
            if stop.is_stopped() || !has_work() {
                return Ok(());
            }
        }
    }
}

impl Target for Lines<'_> {
    fn start_again(&self) -> Result<()> {
        if let Some(parts) = &self.parts {
            parts.start_again(CompressedFiles::new(self.copy));
        }
        self.blocks.start_again(Written::new(self.copy, self.parts.clone())?);
        Ok(())
    }

    fn can_leave_out(&self) -> bool {
        !self.copy.has_partitions()
    }

    fn only(&self, needed: Range<usize>) {
        self.blocks.change(|written| written.needed = needed);
    }

    fn writer(&self, stop: Stop, are_some: bool) -> Box<dyn RowWriter + Send + '_> {
        let partitions = self.copy.has_partitions().then(|| (PartitionReader::new(&self.copy.partitions), vec![]));
        Box::new(LineWriter { to: self, stop, needs_ends: are_some || partitions.is_some(), partitions, part: 0, block: Block::default(), usual: 0, reservation: self.copy.memory.nothing() })
    }

    fn finish(self: Box<Self>, cancel: &Cancel) -> Result<usize> {
        let Lines { copy, blocks, parts } = *self;
        let rows = blocks.finish()?.finish()?;
        if let Some(parts) = parts {
            let parts = Arc::into_inner(parts).expect("whoever adds something is gone");
            parts.finish(copy.threads, cancel, |part| compressed::compress(copy, part))?.finish()?;
        }
        Ok(rows)
    }
}

/// A thread's end of it.
struct LineWriter<'a, 'b> {
    to: &'a Lines<'b>,
    stop: Stop,
    /// See [`Block::ends`].
    needs_ends: bool,
    /// If there are several files, which one each of the current lines belongs to.
    partitions: Option<(PartitionReader<'a>, Vec<u32>)>,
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
        let mut block = take(&mut self.block);
        if let Some((reader, partitions)) = &mut self.partitions {
            block.sort_by_file(reader.clustered(partitions));
            partitions.clear();
        }
        let size = block.bytes.capacity();
        Some(((block, reservation), size))
    }
}

impl Block {
    /// Puts lines of the same file together.
    fn sort_by_file(&mut self, Clustered { order, parts }: Clustered) {
        let start = |line: usize| if line == 0 { 0 } else { self.ends[line - 1] };
        if let Some(order) = order {
            let mut bytes = Vec::with_capacity(self.bytes.len());
            let line = |line: &u32| {
                let line = *line as usize;
                bytes.extend_from_slice(&self.bytes[start(line)..self.ends[line]]);
                bytes.len()
            };
            let ends = order.iter().map(line).collect();
            (self.bytes, self.ends) = (bytes, ends);
        }
        let start = |line: usize| if line == 0 { 0 } else { self.ends[line - 1] };
        self.parts = parts.into_iter().map(|(number, lines)| (number, start(lines.start)..start(lines.end))).collect();
    }
}

impl RowWriter for LineWriter<'_, '_> {
    fn start_part(&mut self, number: usize) {
        self.part = number;
        self.to.blocks.start(number);
    }

    unsafe fn add(&mut self, rows: &[i64], width: usize, columns: &[OutputColumn], _: bool) -> Result<()> {
        let at = columns[0].value;
        let lines = || rows.chunks_exact(width).map(|row| unsafe { &*row[at..at + 2].as_ptr().cast::<Bytes>() });
        let bytes = &mut self.block.bytes;
        bytes.reserve(lines().map(Bytes::len).sum::<usize>().max(self.usual.saturating_sub(bytes.len())));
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
            if self.needs_ends {
                self.block.ends.push(bytes.len() + run.len());
            }
        }
        bytes.extend_from_slice(run);
        if let Some((reader, partitions)) = &mut self.partitions {
            unsafe { reader.add(rows, width, &columns[1], partitions) };
        }
        if bytes.len() >= self.to.copy.options.block && let Some((block, size)) = self.take_block() {
            self.to.blocks.add(self.part, block, size)?;
            self.to.wait(self.part, &self.stop)?;
        }
        Ok(())
    }

    fn end_part(&mut self) -> Result<()> {
        let last = self.take_block();
        self.to.blocks.end(self.part, last)?;
        self.to.compress(&self.stop)
    }

    fn pass_on_rest(&mut self) -> Result<()> {
        let Some((block, size)) = self.take_block() else { return Ok(()) };
        self.to.blocks.add(self.part, block, size)
    }
}
