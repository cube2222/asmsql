//! Puts partitions on disk if the groups of a query need too much memory.
//!
//! 1. Once most of the memory limit is in use, some partitions are chosen, which are the same for all threads. Each thread writes what it has of these, and from then on, whatever
//!    comes on top as soon as it's enough for a block. If that doesn't help enough, more partitions follow. So about as much is written as doesn't fit.
//! 2. Partitions that are only in memory are merged first. After that, there's room for reading the others again, one for each thread.
//! 3. If a partition needs more than the share of its thread, its rows are merged block by block, because many of them can belong to the same groups. If even the groups are too many,
//!    they're split by some more bits of their hash and written again, and each part goes through the same steps.

use super::{BATCH, Chunk, Collector, LARGEST_CHUNK, LEAST_CHUNK, Merger, PARTITION_BITS, Part, Partitions, Shared, Table, take_full};
use crate::{
    Options, Result,
    limit::QueryMemory,
    schedule::Cancel,
    spill::{Block, Rows, Spill, TextsAt},
    text::{OldTexts, Texts},
};
use compiler::Layout;
use std::{sync::{Mutex, atomic::{AtomicUsize, Ordering::Relaxed}}, vec::IntoIter};

/// When partitions are chosen, so many percent of the limit are given back. Otherwise, more of them would be needed right after that.
const ENOUGH: usize = 12;

/// With so many percent of the limit in use, threads wait for the disk before they take any more.
const NEARLY_FULL: usize = 88;

/// Each thread keeps up to a block of each partition that's on disk. All of these together can't have more than this part of the limit, so if that's small, there are fewer
/// partitions. But there are always this many bits.
const BLOCKS_SHARE: usize = 8;
const FEWEST_BITS: u32 = 4;

/// Partitions fill up at the same speed, so all of them can need a new chunk at about the same time. This is how much of the limit these can have together.
const CHUNKS_SHARE: usize = 16;

/// After so many bits of the hash, parts aren't split anymore. A table needs some of them as well.
const LAST_BITS: usize = 20;

/// The most bits that a part is split by at once.
const BITS_AT_ONCE: usize = 5;

/// How many times as much memory as its rows a part needs to be merged at once, if these are there already: for splitting them, and for a table.
const COPIES: usize = 2;

/// The same for a table that has to grow a few times: at most a quarter of its slots are in use after that, and the smaller one is still there.
const FOR_TABLE: usize = 6;

/// How large the table of each thread gets, as a part of the limit for all of them together.
const TABLES_SHARE: usize = 16;

/// How large a table for a piece of a part may get, compared with the memory of a thread. The rest is for the rows, twice.
const PIECE_SHARE: usize = 8;
const LEAST_PIECE: usize = 128 << 10;

/// What all threads share for a grouping whose partitions can go to disk.
pub(super) struct OnDisk<'a> {
    spill: &'a Spill<'a>,
    memory: &'a QueryMemory,
    options: &'a Options,
    /// This partition and all after it are on disk.
    first: AtomicUsize,
    /// How many bytes the chunks of each partition have in memory, over all threads.
    pub in_memory: Vec<AtomicUsize>,
    /// How many parts that are only in memory aren't [merged](Unfinished) yet.
    unfinished: AtomicUsize,
    /// How many bytes a thread collects for a partition before it writes them.
    block: usize,
    pub largest_chunk: usize,
    pub largest_table: usize,
    choosing: Mutex<()>,
    /// How many bytes a group has.
    size: usize,
    /// Where texts are in a group, in 64-bit words, and those of them that have a [room](compiler::Merge::has_room) of their own.
    texts: Vec<usize>,
    with_room: Vec<usize>,
}

impl<'a> OnDisk<'a> {
    pub fn new(spill: &'a Spill<'a>, layout: &Layout, options: &'a Options, memory: &'a QueryMemory) -> Self {
        let for_each_thread = memory.limit() / BLOCKS_SHARE / options.threads;
        let bits = (for_each_thread / options.spill.block.start()).max(1).ilog2().clamp(FEWEST_BITS, PARTITION_BITS as u32);
        let words = |field: &usize| layout.fields[*field].offset / 8;
        OnDisk {
            spill,
            memory,
            options,
            first: AtomicUsize::new(1 << bits),
            in_memory: (0..1 << bits).map(|_| AtomicUsize::new(0)).collect(),
            block: (for_each_thread >> bits).clamp(*options.spill.block.start(), *options.spill.block.end()),
            unfinished: AtomicUsize::new(0),
            largest_chunk: (memory.limit() / CHUNKS_SHARE / (options.threads << bits)).clamp(LEAST_CHUNK, LARGEST_CHUNK),
            largest_table: memory.limit() / TABLES_SHARE / options.threads,
            choosing: Mutex::default(),
            size: layout.size,
            texts: layout.texts.iter().map(words).collect(),
            with_room: layout.texts.iter().filter(|field| layout.fields[**field].merge.has_room()).map(words).collect(),
        }
    }

    fn has_texts(&self) -> bool {
        !self.texts.is_empty()
    }

    /// The first partition that's on disk, after choosing some more of them if that's necessary. `weight` says how many bytes there are in memory for each one of the chunks,
    /// because of texts.
    fn choose(&self, weight: impl Fn() -> f64) -> usize {
        let first = self.first.load(Relaxed);
        let from = self.options.spill.from;
        if first == 0 || !self.memory.is_over(from) {
            return first;
        }
        // If another thread is about to, this one gets to know it next time.
        let Ok(_only_one) = self.choosing.try_lock() else { return first };
        let weight = weight();
        let bytes = |partition: usize| (self.in_memory[partition].load(Relaxed) as f64 * weight) as usize;
        let first = self.first.load(Relaxed);
        let goal = self.memory.limit() / 100 * from.saturating_sub(ENOUGH);
        // Others may not have written theirs yet.
        let mut left = self.memory.used().saturating_sub((first..self.in_memory.len()).map(bytes).sum::<usize>() + self.memory.later());
        let chosen = (0..first).rev().take_while(|partition| {
            let is_needed = left > goal || from == 0;
            left = left.saturating_sub(bytes(*partition));
            is_needed
        });
        let first = first - chosen.count();
        self.first.store(first, Relaxed);
        first
    }

    fn texts_at(&self) -> TextsAt<'_> {
        TextsAt { size: self.size, at: &self.texts }
    }

    /// Writes some groups with everything that they need.
    ///
    /// # Safety
    /// Their texts have to be there.
    unsafe fn write(&self, chunks: Vec<Chunk<'a>>) -> Result<Block> {
        let rows = chunks.into_iter().map(|Chunk { memory, used, reservation, .. }| Rows { memory, bytes: used, reservation }).collect();
        let block = unsafe { self.spill.write(rows, self.texts_at())? };
        self.spill.wait_for_memory(NEARLY_FULL)?;
        Ok(block)
    }

    fn read(&self, block: Block) -> Result<Chunk<'a>> {
        let Rows { mut memory, bytes, reservation } = self.spill.read(block, self.texts_at())?;
        if !self.with_room.is_empty() {
            // A text that could be replaced had a room for that, which isn't there anymore. 1 stands for none.
            for group in memory[..bytes / 8].chunks_exact_mut(self.size / 8) {
                self.with_room.iter().for_each(|at| group[at + 2] = group[at + 2].min(1));
            }
        }
        Ok(Chunk { memory, used: bytes, morsels: vec![], has_texts: self.has_texts(), reservation })
    }

    /// How much memory a thread may take for merging a part. A quarter of what's left is for blocks on their way, and for everything else that isn't counted before it's taken.
    pub fn share(&self) -> usize {
        // With less than this, a thread would hardly get anywhere.
        let least = self.options.spill.least.min(self.memory.limit() / 4 / self.options.threads);
        (self.memory.left() / 4 * 3 / self.options.threads).max(least)
    }

    /// Before a part from disk is read that needs so much. Parts that are only in memory come first, and give back a lot. So if there's too little right now, it's worth waiting for the
    /// last of them, because splitting this one would mean writing it again.
    fn wait_for_others(&self, needed: usize) -> Result<()> {
        while needed > self.share() && self.unfinished.load(Relaxed) > 0 {
            self.spill.wait_a_moment()?;
        }
        Ok(())
    }

    pub fn unfinished(&self) -> Unfinished<'_> {
        self.unfinished.fetch_add(1, Relaxed);
        Unfinished(&self.unfinished)
    }

    /// Whether any partition is on disk. Then there's little memory for merging those that aren't, too.
    pub fn is_in_use(&self) -> bool {
        self.first.load(Relaxed) < self.in_memory.len()
    }
}

/// A part that's only in memory, and others [wait](OnDisk::wait_for_others) for it. It ends with the part itself, so also if a thread leaves that alone, because of an error or because a
/// `LIMIT` has enough. Otherwise, they would wait forever.
pub(super) struct Unfinished<'m>(&'m AtomicUsize);

impl Drop for Unfinished<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl<'a> Partitions<'a> {
    /// Writes everything of a partition that's in memory.
    ///
    /// # Safety
    /// See [`OnDisk::write`].
    unsafe fn write(&mut self, partition: usize, on_disk: &OnDisk<'a>) -> Result<()> {
        // One that was just chosen can have far more than a block.
        let (mut next, mut bytes) = (vec![], 0);
        for chunk in self.take(partition) {
            bytes += chunk.used;
            next.push(chunk);
            if bytes >= *on_disk.options.spill.block.end() {
                self.blocks[partition].push(unsafe { on_disk.write(std::mem::take(&mut next))? });
                bytes = 0;
            }
        }
        if bytes > 0 {
            self.blocks[partition].push(unsafe { on_disk.write(next)? });
        }
        Ok(())
    }
}

impl Collector<'_> {
    /// Writes partitions if there's too little memory, and if there's enough for a block of one that's on disk already. All groups have to be in there, and not in the table. If it's only
    /// about a single partition that's full, no other one has changed much.
    pub(super) fn write_if_needed(&mut self, full: Option<usize>) -> Result<()> {
        let Collector { shared: Shared { on_disk: Some(on_disk), .. }, partitions: Some(partitions), texts, on_disk_from, .. } = self else { return Ok(()) };
        let first = on_disk.choose(|| 1.0 + texts.bytes() as f64 / partitions.capacity.max(1) as f64);
        let all = partitions.rooms.len();
        if first == all {
            return Ok(());
        }
        let before = std::mem::replace(on_disk_from, first).min(all);
        (first..before).try_for_each(|partition| self.write(partition, *on_disk.options.spill.block.start()))?;
        match full {
            Some(partition) if partition >= first => self.write(partition, on_disk.block)?,
            Some(_) => {}
            None => (before..all).try_for_each(|partition| self.write(partition, on_disk.block))?,
        }
        on_disk.spill.wait_for_memory(NEARLY_FULL)?;
        // These texts can be for groups of any partition, so there are only fewer of them once those that are left have copied theirs, or are on disk as well.
        if on_disk.has_texts() && self.texts.mixed() > on_disk.share() / 2 {
            if self.can_merge() { self.merge_partitions()? } else { self.write_all()? }
        }
        Ok(())
    }

    /// Whether there's enough memory for merging the partitions: for the table of the largest one, and for all texts, because each of them is there twice until all partitions are done.
    pub(super) fn can_merge(&self) -> bool {
        let Collector { shared: Shared { on_disk: Some(on_disk), .. }, partitions: Some(partitions), texts, .. } = self else { return true };
        let largest = (0..partitions.rooms.len()).map(|partition| partitions.bytes(partition)).max().unwrap_or(0);
        largest * FOR_TABLE + texts.bytes() <= on_disk.share()
    }

    /// Writes a partition with its texts if they have at least so many bytes.
    fn write(&mut self, partition: usize, least: usize) -> Result<()> {
        let Collector { shared: Shared { on_disk: Some(on_disk), .. }, partitions: Some(partitions), texts, window, next, passed_on, .. } = self else { unreachable!("there's a partition") };
        let bytes = partitions.bytes(partition);
        if bytes == 0 || bytes + texts.bytes_of(partition) < least {
            return Ok(());
        }
        window.moved(partition, bytes);
        unsafe { partitions.write(partition, on_disk)? };
        let old = texts.start_partition_again(partition);
        if !next.is_empty() && old.bytes() > 0 {
            // Groups that were passed on have the same addresses.
            passed_on.push(old);
        }
        Ok(())
    }

    /// Writes all partitions, also those that aren't on disk otherwise. After that, nothing needs any of the texts.
    fn write_all(&mut self) -> Result<()> {
        let bits = self.shared.bits;
        (0..1 << bits).try_for_each(|partition| self.write(partition, 1))?;
        let old = self.texts.start_again(bits);
        if !self.next.is_empty() {
            self.passed_on.push(old);
        }
        Ok(())
    }
}

/// What a part has that isn't in a table yet.
struct Rest<'a> {
    on_disk: &'a OnDisk<'a>,
    chunks: IntoIter<Chunk<'a>>,
    blocks: IntoIter<Block>,
}

impl<'a> Rest<'a> {
    fn next(&mut self) -> Result<Option<Chunk<'a>>> {
        let chunk = self.chunks.next();
        if chunk.is_some() { Ok(chunk) } else { self.blocks.next().map(|block| self.on_disk.read(block)).transpose() }
    }

    /// Whether nothing of it is in memory.
    fn are_on_disk(&self) -> bool {
        self.chunks.as_slice().is_empty()
    }

    fn bytes(&self) -> usize {
        self.chunks.as_slice().iter().map(|chunk| chunk.used).sum::<usize>() + self.blocks.as_slice().iter().map(Block::len).sum::<usize>()
    }
}

/// The texts that groups in memory have addresses of, and how many bytes they have without the copies.
struct Kept<'a> {
    /// Those that were on disk.
    chunks: Vec<Chunk<'a>>,
    _others: Vec<OldTexts<'a>>,
    copies: Texts<'a>,
    bytes: usize,
}

impl<'a> Kept<'a> {
    fn new(memory: &'a QueryMemory, texts: Vec<OldTexts<'a>>) -> Self {
        Kept { chunks: vec![], bytes: texts.iter().map(OldTexts::bytes).sum(), _others: texts, copies: Texts::new(memory) }
    }

    /// Call this once all groups of a chunk are somewhere else.
    fn add(&mut self, chunk: Chunk<'a>) {
        if chunk.has_texts {
            self.bytes += chunk.memory.capacity() * 8;
            self.chunks.push(chunk);
        }
    }
}

/// Splits a part whose groups are too many.
struct Splitting<'m, 'a> {
    shared: &'a Shared<'a>,
    on_disk: &'m OnDisk<'a>,
    partitions: Partitions<'a>,
    kept: Kept<'a>,
    /// How many bytes these may have, and each of the partitions.
    most_kept: usize,
    block: usize,
}

impl<'a> Splitting<'_, 'a> {
    /// # Safety
    /// There must be this many groups or slots.
    unsafe fn add(&mut self, groups: *const u8, count: usize) -> Result<()> {
        let mut state = self.partitions.state();
        loop {
            unsafe { self.shared.partition_groups.run(groups, count, &mut state)? };
            let Some(partition) = take_full(&mut state) else { return Ok(()) };
            if self.partitions.bytes(partition) >= self.block {
                unsafe { self.partitions.write(partition, self.on_disk)? };
            }
            self.partitions.make_room(partition, self.shared.layout().size, self.on_disk.memory)?;
        }
    }

    /// Adds the groups of a chunk from this one on. `is_last` says that all others are on disk, so nothing else in memory needs the texts.
    fn add_chunk(&mut self, chunk: Chunk<'a>, from: usize, is_last: bool) -> Result<()> {
        let size = self.shared.layout().size;
        unsafe { self.add(chunk.memory.as_ptr().cast::<u8>().add(from * size), chunk.used / size - from)? };
        self.kept.add(chunk);
        if is_last && self.kept.bytes > self.most_kept { self.write_all() } else { Ok(()) }
    }

    /// After that, nothing needs any texts anymore.
    fn write_all(&mut self) -> Result<()> {
        for partition in 0..self.partitions.rooms.len() {
            if self.partitions.bytes(partition) > 0 {
                unsafe { self.partitions.write(partition, self.on_disk)? };
            }
        }
        self.kept = Kept::new(self.on_disk.memory, vec![]);
        Ok(())
    }
}

/// Takes complete groups.
type Take<'t> = &'t mut dyn FnMut(&Table) -> Result<()>;

impl<'a> Merger<'a> {
    /// Like [`Self::run`], but some of the groups can be on disk, and there may only be enough memory for merging them piece by piece. `texts` are those of the chunks, and of the
    /// tables.
    pub(super) fn run_from_disk(&mut self, part: Part, chunks: Vec<Chunk<'a>>, blocks: Vec<Block>, texts: Vec<OldTexts<'a>>, tables: &[Table], take: Take) -> Result<()> {
        let on_disk = self.shared.on_disk.as_ref().expect("nothing else writes blocks");
        self.has_own_texts = on_disk.has_texts();
        let needed = needed(&chunks, &blocks);
        if !blocks.is_empty() {
            on_disk.wait_for_others(needed)?;
        }
        self.run_in_steps(on_disk, on_disk.share(), part, chunks, blocks, texts, tables, take)
    }

    /// The same for a part of one that has started already.
    #[allow(clippy::too_many_arguments)]
    fn run_in_steps(
        &mut self,
        on_disk: &'a OnDisk<'a>,
        share: usize,
        part: Part,
        mut chunks: Vec<Chunk<'a>>,
        blocks: Vec<Block>,
        texts: Vec<OldTexts<'a>>,
        tables: &[Table],
        take: Take,
    ) -> Result<()> {
        let shared = self.shared;
        let size = shared.layout().size;
        let rows = (chunks.iter().map(|chunk| chunk.used).sum::<usize>() + blocks.iter().map(Block::rows).sum::<usize>()) / size;
        if self.groups == 0 {
            // Nothing is known so far, but there can't be more. For a table that's too small, see below.
            self.groups = rows << part.bits;
        }
        if needed(&chunks, &blocks) <= share {
            for block in blocks {
                chunks.push(on_disk.read(block)?);
            }
            self.piece = shared.options.groups.merge_size.min((share / PIECE_SHARE).max(LEAST_PIECE));
            return self.run(part, chunks, tables, take);
        }

        // Many of these can be parts of the same groups, so there may still be enough memory for all different ones. The table has to be large right away: blocks are pieces of groups
        // that are in the order of their hashes, so in a small one, all of them would go to the same corner.
        let slots = 1 << (share / 2 / size).max(4 * BATCH).ilog2();
        self.start_table(rows.min(slots / 2 - BATCH))?;
        self.add_tables(part, tables)?;
        let mut rest = Rest { on_disk, chunks: chunks.into_iter(), blocks: blocks.into_iter() };
        let mut kept = Kept::new(on_disk.memory, texts);
        // The old table is still there while its groups move to one that's twice as large.
        let are_too_many = |slots: usize, kept: &Kept| 3 * slots * size + kept.bytes + kept.copies.bytes() > share && part.bits < LAST_BITS;
        while let Some(chunk) = rest.next()? {
            let groups = chunk.used / size;
            for start in (0..groups).step_by(BATCH) {
                let count = BATCH.min(groups - start);
                while !self.table.has_room(count) {
                    if are_too_many(self.table.slots, &kept) {
                        return self.split_on_disk(part, share, Some((chunk, start)), rest, kept, take);
                    }
                    shared.grow(&mut self.table, part, &mut self.pieces)?;
                }
                unsafe { shared.merge(chunk.memory.as_ptr().cast::<u8>().add(start * size), count, &mut self.table, part, &mut self.pieces, false)? };
            }
            kept.add(chunk);
            // Groups only have one of each text, so most of these may not be needed anymore, once nothing else has their addresses. While they're copied, everything is there twice.
            if kept.bytes > share / 4 && rest.are_on_disk() {
                let mut copies = Texts::new(on_disk.memory);
                unsafe { keep_texts(&self.table, &mut copies)? };
                kept = Kept { copies, ..Kept::new(on_disk.memory, vec![]) };
                if kept.copies.bytes() > share / 4 && part.bits < LAST_BITS {
                    return self.split_on_disk(part, share, None, rest, kept, take);
                }
            }
        }
        self.finish(part, take)
    }

    /// Goes on with smaller parts. The groups of the table belong to them as well, and `next` is a chunk that isn't in there yet from some group on.
    fn split_on_disk(&mut self, part: Part, share: usize, next: Option<(Chunk<'a>, usize)>, mut rest: Rest<'a>, kept: Kept<'a>, take: Take) -> Result<()> {
        let (shared, size) = (self.shared, self.table.layout.size);
        let left = self.table.used * size + next.as_ref().map_or(0, |(chunk, _)| chunk.used) + rest.bytes();
        let wanted = (left * (1 + COPIES)).div_ceil(share).next_power_of_two().ilog2() as usize;
        let (least, most) = (*rest.on_disk.options.spill.block.start(), *rest.on_disk.options.spill.block.end());
        // The table is still there while its groups are moved.
        let fitting = (share / 4 / least).max(2).ilog2() as usize;
        let bits = wanted.clamp(1, BITS_AT_ONCE.min(fitting));
        let block = (share / 4 >> bits).clamp(least, most);
        let mut splitting = Splitting { shared, on_disk: rest.on_disk, partitions: Partitions::new(part.bits, bits), kept, most_kept: share / 2, block };
        unsafe { splitting.add(self.table.pointer(0), self.table.slots)? };
        next.map_or(Ok(()), |(chunk, start)| splitting.add_chunk(chunk, start, rest.are_on_disk()))?;
        // The others need the memory.
        self.table = shared.table(1)?;
        while let Some(chunk) = rest.next()? {
            splitting.add_chunk(chunk, 0, rest.are_on_disk())?;
        }
        if rest.on_disk.has_texts() {
            splitting.write_all()?;
        }
        let mut partitions = splitting.partitions;
        (0..1 << bits).try_for_each(|number| {
            let (chunks, blocks) = (partitions.take(number), std::mem::take(&mut partitions.blocks[number]));
            self.run_in_steps(rest.on_disk, rest.on_disk.share(), part.split(bits, number), chunks, blocks, vec![], &[], take)
        })
    }
}

/// How much memory it takes to read a part and merge all of it at once.
fn needed(chunks: &[Chunk], blocks: &[Block]) -> usize {
    let to_read = blocks.iter().map(Block::len).sum::<usize>();
    let all = chunks.iter().map(|chunk| chunk.used).sum::<usize>() + to_read;
    to_read + all * COPIES
}

/// Copies the texts of all groups in a table, so that they stay for longer than the partition.
///
/// # Safety
/// Nobody else can use the table at the same time.
pub(super) unsafe fn keep_texts(table: &Table, texts: &mut Texts) -> Result<()> {
    for group in (0..table.slots).filter(|slot| !table.is_empty(*slot)).map(|slot| table.pointer(slot)) {
        for field in &table.layout.texts {
            let text = group.wrapping_add(table.layout.fields[*field].offset).cast::<compiler::Text>().cast_mut();
            unsafe { *text = texts.keep(*text)? };
        }
    }
    Ok(())
}

/// Says how much was written.
pub(super) fn note(stage: &[Shared], cancel: &Cancel) {
    for on_disk in stage.iter().filter_map(|shared| shared.on_disk.as_ref()) {
        let (first, all) = (on_disk.first.load(Relaxed), on_disk.in_memory.len());
        if first < all {
            let megabytes = |bytes: usize| bytes.div_ceil(1 << 20);
            let limit = on_disk.memory.limit();
            let [written, before] = on_disk.spill.written().map(|bytes| megabytes(bytes as usize));
            cancel.note(|| format!(
                "  {} of {all} partitions went to disk, {before} MB so far, and {written} after compressing them, because more than {} of {} MB were in use",
                all - first, megabytes(limit / 100 * on_disk.options.spill.from), megabytes(limit)
            ));
        }
    }
}
