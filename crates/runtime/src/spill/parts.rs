//! Rows that are split into parts, of which some are in memory and all others on disk. For sorts, that's ranges of the key, and for joins partitions by its hash.

use super::{Block, Chosen, Rows, Spill, TextsAt};
use crate::{Error, Options, Result, limit::QueryMemory, schedule::{Cancel, in_parallel}, text::Texts};
use compiler::Bytes;
use std::{mem::{replace, take}, ptr::null_mut, sync::{Arc, atomic::Ordering::Relaxed}};

/// Each thread keeps up to a block of each part that's on disk. All of these together can't have more than this part of the limit, so if that's small, there are fewer parts.
const BLOCKS_SHARE: usize = 8;
const FEWEST_PARTS: usize = 16;
pub const MOST_PARTS: usize = 256;

/// With so many percent of the limit in use, threads wait for the disk before they take any more.
const NEARLY_FULL: usize = 88;

/// The chunks that threads collect before they look how much memory is left can't have more than this part of the limit together. There's one for rows and one for texts.
const CHUNKS_SHARE: usize = 16;
const LEAST_CHUNK: usize = 64 << 10;

/// The size of the first chunk of a part, in bytes, and of the largest one, unless more rows come at once. They grow by half of what's there.
const FIRST_CHUNK: usize = 4 << 10;
const LARGEST_CHUNK: usize = 1 << 20;

/// What all threads share for rows that can go to disk.
#[derive(Clone)]
pub struct RowsOnDisk<'a> {
    pub spill: &'a Spill<'a>,
    pub options: &'a Options,
    pub memory: &'a QueryMemory,
    /// How many bytes a row has, and at which of its words texts start.
    pub size: usize,
    pub texts: Vec<usize>,
}

/// How rows are split.
pub struct Split {
    pub chosen: Chosen,
    /// How many bytes a thread collects for a part before it writes them.
    block: usize,
}

/// Some rows in memory, or on disk.
pub type Piece<'a> = std::result::Result<Rows<'a>, Block>;

/// What there is of a part.
#[derive(Default)]
pub struct OfPart<'a> {
    pub rows: Vec<Rows<'a>>,
    pub blocks: Vec<Block>,
}

impl<'a> RowsOnDisk<'a> {
    /// How many parts there can be.
    pub fn most_parts(&self) -> usize {
        (self.for_each_thread() / self.options.spill.block.start()).clamp(FEWEST_PARTS, MOST_PARTS)
    }

    /// Splits rows into so many parts. They go to disk once so many percent of the limit are in use, or if they have more than `most` bytes.
    pub fn split(&self, parts: usize, from: usize, most: usize) -> Split {
        let block = (self.for_each_thread() / parts).clamp(*self.options.spill.block.start(), *self.options.spill.block.end());
        Split { chosen: Chosen::new(from, most, parts), block }
    }

    fn for_each_thread(&self) -> usize {
        self.memory.limit() / BLOCKS_SHARE / self.options.threads
    }

    /// The most bytes that a chunk of rows or texts has before they are moved to parts.
    pub fn collected(&self) -> usize {
        (self.memory.limit() / CHUNKS_SHARE / 2 / self.options.threads).clamp(LEAST_CHUNK, LARGEST_CHUNK)
    }

    /// How much memory a thread may take for texts that it only keeps for some rows.
    pub fn share(&self) -> usize {
        let least = self.options.spill.least.min(self.memory.limit() / 8 / self.options.threads);
        (self.memory.left() / 2 / self.options.threads).max(least)
    }

    /// Reads them if they aren't in memory.
    pub fn rows_of(&self, piece: Piece<'a>) -> Result<Rows<'a>> {
        piece.or_else(|block| self.spill.read(block, self.texts_at()))
    }

    /// The same for a block that somebody needs another time.
    pub fn read_again(&self, block: &Block) -> Result<Rows<'a>> {
        self.spill.read_again(block, self.texts_at())
    }

    fn texts_at(&self) -> TextsAt<'_> {
        TextsAt { size: self.size, at: &self.texts }
    }
}

impl<'a> OfPart<'a> {
    /// How many bytes the rows have, and everything together after reading it.
    pub fn bytes(&self) -> (usize, usize) {
        let (in_memory, of_rows) = (self.rows.iter().map(|rows| rows.bytes).sum::<usize>(), self.blocks.iter().map(Block::rows).sum::<usize>());
        (in_memory + of_rows, in_memory + self.blocks.iter().map(Block::len).sum::<usize>())
    }

    pub fn pieces(self) -> impl Iterator<Item = Piece<'a>> {
        self.rows.into_iter().map(Ok).chain(self.blocks.into_iter().map(Err))
    }
}

/// A thread's end of it.
pub struct PartWriter<'r, 'a> {
    on_disk: &'r RowsOnDisk<'a>,
    split: &'r Split,
    /// What's in memory of each part, how many bytes these rows have, and what's on disk.
    rows: Vec<Vec<Rows<'a>>>,
    bytes: Vec<usize>,
    blocks: Vec<Vec<Block>>,
    /// The first part that this thread knows to be on disk.
    first: usize,
}

impl<'r, 'a> PartWriter<'r, 'a> {
    pub fn new(on_disk: &'r RowsOnDisk<'a>, split: &'r Split) -> Self {
        let parts = split.chosen.parts();
        PartWriter { on_disk, split, rows: (0..parts).map(|_| vec![]).collect(), bytes: vec![0; parts], blocks: (0..parts).map(|_| vec![]).collect(), first: usize::MAX }
    }

    /// Returns where the next rows of each part go, which have so many bytes. All of them have to be written there. If there's too little memory for that, everything that's there already
    /// goes to disk first, so all of its texts still have to be there.
    pub fn places(&mut self, new: &[usize]) -> Result<Vec<*mut u64>> {
        if self.make_room(new, false).is_err() {
            // Others can have what's left. But whatever this thread has can go to disk, and there's always some memory for that.
            self.write_all()?;
            self.make_room(new, true)?;
        }
        let place = |(part, bytes): (usize, &usize)| {
            let Some(last) = self.rows[part].last_mut().filter(|_| *bytes > 0) else { return null_mut() };
            let start = unsafe { last.memory.as_mut_ptr().add(last.bytes / 8) };
            last.bytes += bytes;
            self.bytes[part] += bytes;
            start
        };
        Ok(new.iter().enumerate().map(place).collect())
    }

    /// How many bytes each part has in memory with its long texts, and how many more there would be with what's on disk.
    pub fn sizes(&self) -> Vec<[usize; 2]> {
        let RowsOnDisk { size, texts, .. } = self.on_disk;
        let of_texts = |rows: &Rows, at: usize| rows.words().iter().skip(at).step_by(size / 8).map(|first| Bytes { first: *first, rest: 0 }).filter(Bytes::has_address).map(|text| text.len()).sum::<usize>();
        let of_rows = |rows: &Rows| rows.bytes + texts.iter().map(|at| of_texts(rows, *at)).sum::<usize>();
        self.rows.iter().zip(&self.blocks).map(|(rows, blocks)| [rows.iter().map(of_rows).sum(), blocks.iter().map(Block::len).sum()]).collect()
    }

    /// Rows that were written don't need their texts anymore. So those in memory get copies of theirs, and all others are gone. If there's no memory for that, these rows are written as well, and
    /// come back together with their texts.
    pub fn keep_texts(&mut self, texts: Vec<Texts<'a>>) -> Result<Vec<Texts<'a>>> {
        if texts.iter().all(|texts| texts.bytes() == 0) {
            return Ok(texts);
        }
        let mut own = Texts::with_chunks(Some(self.on_disk.collected()), self.on_disk.memory);
        let words = self.on_disk.size / 8;
        let copied = self.rows.iter_mut().flatten().try_for_each(|rows| {
            let all = unsafe { std::slice::from_raw_parts_mut(rows.memory.as_mut_ptr().cast(), rows.bytes / 8) };
            self.on_disk.texts.iter().try_for_each(|at| unsafe { own.keep_all(all, words, *at) })
        });
        match copied {
            Err(Error::QueryMemory(_)) => self.write_all()?,
            result => result?,
        }
        drop(texts);
        Ok(vec![own])
    }

    /// All rows in memory have the addresses of these texts, which are gone together with the last one of them.
    pub fn with_texts(&mut self, texts: Texts<'a>) {
        let texts = Arc::new(texts);
        self.rows.iter_mut().flatten().for_each(|rows| rows.texts = Some(texts.clone()));
    }

    /// Makes sure that so many more bytes fit into the last chunk of each part. `is_last_way` says whether that may also take the memory that's only for writing, because these rows are written soon.
    fn make_room(&mut self, new: &[usize], is_last_way: bool) -> Result<()> {
        for (part, bytes) in new.iter().enumerate().filter(|(_, bytes)| **bytes > 0) {
            let all = &mut self.rows[part];
            if all.last().is_none_or(|last| last.memory.capacity() * 8 - last.bytes < *bytes) {
                let capacity = (self.bytes[part] / 2).clamp(FIRST_CHUNK, LARGEST_CHUNK).max(*bytes).div_ceil(8);
                let memory = self.on_disk.memory;
                let reservation = if is_last_way { memory.reserve_for_writing(capacity * 8)? } else { memory.reserve(capacity * 8)? };
                let memory = Vec::with_capacity(capacity);
                self.split.chosen.in_memory[part].fetch_add(memory.capacity() * 8, Relaxed);
                all.push(Rows { memory, bytes: 0, reservation, texts: None });
            }
        }
        Ok(())
    }

    /// Writes parts that are on disk, if there's enough of them for a block. More parts go there if there's too little memory. `texts` are those of all rows.
    pub fn write_if_needed(&mut self, texts: &Texts) -> Result<()> {
        let of_rows = self.bytes.iter().sum::<usize>().max(1);
        let first = self.split.chosen.choose(self.on_disk.memory, || 1.0 + texts.bytes() as f64 / of_rows as f64);
        let before = replace(&mut self.first, first);
        let writing = self.on_disk.memory.writing();
        for part in first..self.bytes.len() {
            // Those that were just chosen can have far more than a block.
            let least = if part < before { *self.on_disk.options.spill.block.start() } else { self.split.block };
            if self.bytes[part] >= least {
                self.write(part)?;
            }
        }
        drop(writing);
        self.on_disk.spill.wait_for_memory(NEARLY_FULL)
    }

    /// Writes everything from some part on.
    pub fn write_from(&mut self, first: usize) -> Result<()> {
        let _writing = self.on_disk.memory.writing();
        (first..self.bytes.len()).filter(|part| self.bytes[*part] > 0).collect::<Vec<_>>().into_iter().try_for_each(|part| self.write(part))
    }

    /// Writes everything, also of parts that aren't on disk otherwise. After that, nothing needs any of the texts.
    pub fn write_all(&mut self) -> Result<()> {
        self.write_from(0)
    }

    /// Writes everything of a part that's in memory. The texts have to be there.
    fn write(&mut self, part: usize) -> Result<()> {
        let (all, RowsOnDisk { spill, options, .. }) = (take(&mut self.rows[part]), self.on_disk);
        self.split.chosen.in_memory[part].fetch_sub(all.iter().map(|rows| rows.memory.capacity() * 8).sum(), Relaxed);
        self.bytes[part] = 0;
        let (mut next, mut bytes) = (vec![], 0);
        for rows in all.into_iter().filter(|rows| rows.bytes > 0) {
            bytes += rows.bytes;
            next.push(rows);
            if bytes >= *options.spill.block.end() {
                self.blocks[part].push(unsafe { spill.write(take(&mut next), self.on_disk.texts_at())? });
                spill.wait_for_memory(NEARLY_FULL)?;
                bytes = 0;
            }
        }
        if bytes > 0 {
            self.blocks[part].push(unsafe { spill.write(next, self.on_disk.texts_at())? });
        }
        Ok(())
    }
}

/// Moves rows to parts, all of which go to disk. `move_rows` gives a writer some of the rows.
pub fn split_all<'a>(
    on_disk: &RowsOnDisk<'a>,
    split: &Split,
    pieces: impl Iterator<Item = Piece<'a>>,
    cancel: &Cancel,
    move_rows: impl Fn(&Rows<'a>, &mut PartWriter<'_, 'a>) -> Result<()> + Sync,
) -> Result<Vec<OfPart<'a>>> {
    let begin = || Ok((PartWriter::new(on_disk, split), vec![], 0));
    let done = in_parallel(on_disk.options.threads, pieces, cancel, begin, |(writer, kept, of_kept), piece| {
        let rows = on_disk.rows_of(piece)?;
        move_rows(&rows, writer)?;
        if on_disk.texts.is_empty() {
            drop(rows);
            for part in 0..writer.bytes.len() {
                if writer.bytes[part] >= split.block {
                    writer.write(part)?;
                }
            }
            return on_disk.spill.wait_for_memory(NEARLY_FULL);
        }
        // Texts are right after their rows, so they have to stay until these are written.
        *of_kept += rows.memory.capacity() * 8;
        kept.push(rows);
        if *of_kept > on_disk.share() {
            writer.write_all()?;
            kept.clear();
            *of_kept = 0;
        }
        Ok(())
    })?;
    let mut writers = vec![];
    for (mut writer, kept, _) in done {
        writer.write_all()?;
        drop(kept);
        writers.push(writer);
    }
    Ok(by_part(writers, split.chosen.parts()))
}

/// What all threads have of each part.
pub fn by_part<'r, 'a: 'r>(writers: impl IntoIterator<Item = PartWriter<'r, 'a>>, parts: usize) -> Vec<OfPart<'a>> {
    let mut all: Vec<OfPart> = (0..parts).map(|_| OfPart::default()).collect();
    for writer in writers {
        for (part, (rows, blocks)) in all.iter_mut().zip(writer.rows.into_iter().zip(writer.blocks)) {
            part.rows.extend(rows);
            part.blocks.extend(blocks);
        }
    }
    all
}
