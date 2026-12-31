//! Stored tables that don't fit into memory.
//!
//! 1. Once most of the memory that joins may take is in use, each thread moves its rows to partitions by the hash of their key. Some partitions go to disk, the last ones first, and
//!    the others stay in memory. So only as much is written as doesn't fit.
//! 2. The partitions in memory become a table as usual. For all other keys, a Bloom filter says whether they could be on disk. (`Elsewhere`)
//! 3. Whoever looks up rows in the table goes on right away with those that have a match in memory, and keeps the ones for later whose key could be on disk (`deferred.rs`).
//! 4. Then the partitions on disk are loaded in several rounds. In each one, these are the table, and the rows that were kept for them go on.
//!
//! What's known about the table is about all of its rows, wherever they are. So the plan is the same as without a disk.

use super::{
    packed::RowLayout,
    store::{Chunk, Kept, Rows as StoredRows, Values},
    table::{Carrying, Layout, StoredTable, range},
};
use crate::{
    Options, Result,
    kernels::key_finder,
    limit::{QueryMemory, Reservation},
    schedule::{Cancel, in_parallel},
    sink::BATCH,
    spill::{Block, Spill, parts::{MOST_PARTS, OfPart, PartWriter, Piece, RowsOnDisk, Split, by_part, split_all}},
    text::Texts,
};
use compiler::{Bounds, ColumnType, KeyFindFn, KeyFinder, KeyShape, KeyState, filter_bits};
use std::{
    ops::Range,
    ptr::{null, null_mut},
    sync::{Arc, Mutex, OnceLock, atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed}},
};

/// Building a table from rows takes about so many times their memory, with everything that's only needed meanwhile.
const TO_BUILD: f64 = 2.5;

/// While a table is built, everything may take so many percent of the limit. Once it's there, it's [less](JoinOptions::most_stored). The rest is for groups and sorts, and for writing.
const BUILDING: usize = 75;

/// Each round may take this part of what's left.
const ROUND_SHARE: usize = 3;

/// With more rounds than this, each of them would have to do with too little.
const MOST_ROUNDS: usize = 1 << 10;

/// The Bloom filter of a table can't have more than this part of the limit.
const FILTER_SHARE: usize = 32;
const KEYS_PER_WORD: usize = 8;

/// How many bits of a hash say in which round a row is.
const ROUND_BITS: u32 = 16;

/// Calculates the hashes of keys. All of its other uses only look at a few of the bits, so others are mixed for each of them.
struct KeyHash {
    kernel: KeyFindFn,
    width: usize,
}

impl KeyHash {
    fn new(width: usize, texts: &[usize], hash_mask: u64) -> Self {
        KeyHash { kernel: key_finder(KeyFinder::Hash(KeyShape { width, texts: texts.to_vec(), hash_mask })), width }
    }

    /// Replaces `hashes` by those of some keys, and gets their words of the filter into the cache.
    ///
    /// # Safety
    /// The texts of the keys have to be there.
    unsafe fn run(&self, keys: &[i64], filter: &[AtomicU64], hashes: &mut Vec<u64>) {
        hashes.clear();
        hashes.resize(keys.len() / self.width, 0);
        for (keys, hashes) in keys.chunks(BATCH * self.width).zip(hashes.chunks_mut(BATCH)) {
            let mut state = KeyState {
                keys: keys.as_ptr(), hashes: hashes.as_mut_ptr(), matches: null_mut(), found: null_mut(), min: 0, range: 0, words: null(), slots: filter.as_ptr().cast(),
                mask: filter.len() as u64 - 1, none: 0, stored: null(), passed: 0,
            };
            unsafe { (self.kernel)(&mut state, hashes.len()) };
        }
    }
}

/// The first bits of these say where the rows of a hash are.
fn place(hash: u64) -> usize {
    (hash.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - ROUND_BITS)) as usize
}

/// Others, for counting rows with the same key.
fn counter(hash: u64) -> usize {
    (hash.wrapping_mul(0xd6e8_feb8_6659_fd93) >> 32) as usize
}

/// Which keys of a table are on disk.
pub struct Elsewhere {
    hash: KeyHash,
    filter: Vec<AtomicU64>,
    /// In which round each place is loaded, once that's decided. 0 is for those in memory.
    rounds: OnceLock<Vec<u16>>,
    pub known: Known,
}

impl Elsewhere {
    /// Adds the keys that could be on disk to the ones that were found, as the numbers of some keys in order. All places from `first` on are there. `add` gets the number of each new one,
    /// and the round in which it's loaded, or 0 before that's decided.
    ///
    /// # Safety
    /// The texts of the keys have to be there.
    pub unsafe fn add_possible(&self, first: usize, keys: &[i64], found: &mut Vec<u32>, hashes: &mut Vec<u64>, unused: &mut Vec<u32>, mut add: impl FnMut(u32, u16)) {
        unsafe { self.hash.run(keys, &self.filter, hashes) };
        let rounds = self.rounds.get();
        unused.clear();
        let mut next = found.iter().copied().peekable();
        for (key, hash) in hashes.iter().enumerate() {
            let key = key as u32;
            if next.next_if_eq(&key).is_some() {
                unused.push(key);
                continue;
            }
            let (place, bits) = (place(*hash), filter_bits(*hash));
            if place >= first && self.filter[*hash as usize & (self.filter.len() - 1)].load(Relaxed) & bits == bits {
                unused.push(key);
                add(key, rounds.map_or(0, |rounds| rounds[place]));
            }
        }
        std::mem::swap(found, unused);
    }
}

/// What the rest of the query has to know about all rows of a table.
#[derive(Default)]
pub struct Known {
    pub rows: usize,
    /// No key has more rows than this.
    pub most_matches: usize,
    /// The smallest and largest value of each number in the keys.
    pub keys: Vec<(i64, i64)>,
    /// What each column is, the range of its values, and whether some are null.
    kept: Vec<Kept>,
    columns: Vec<(Option<(i64, i64)>, bool)>,
}

impl Known {
    fn of(chunk: &Chunk) -> Self {
        let columns = chunk.columns.iter().map(|column| (range(column), column.present.contains(&0))).collect();
        let kept = chunk.columns.iter().map(|column| column.kept).collect();
        Known { rows: chunk.rows, most_matches: 0, keys: chunk.ranges.clone(), kept, columns }
    }

    fn add(&mut self, other: Known) {
        if self.rows == 0 {
            *self = other;
            return;
        }
        let wider = |a: (i64, i64), b: (i64, i64)| (a.0.min(b.0), a.1.max(b.1));
        self.rows += other.rows;
        self.keys.iter_mut().zip(other.keys).for_each(|(all, own)| *all = wider(*all, own));
        for ((all, has_nulls), (own, own_nulls)) in self.columns.iter_mut().zip(other.columns) {
            *all = all.zip(own).map(|(all, own)| wider(all, own)).or(*all).or(own);
            *has_nulls |= own_nulls;
        }
    }

    /// About a column, by its number in the table.
    pub fn bounds(&self, number: usize) -> Bounds {
        let column = self.kept.iter().position(|kept| matches!(kept, Kept::Column(other, _) if *other == number));
        // Without any values, all bounds are right.
        let (range, nullable) = column.map_or((None, false), |column| self.columns[column]);
        let (min, max) = range.unwrap_or((0, 0));
        Bounds { min, max, nullable }
    }
}

/// How the table is stored, see [`Layout`].
#[derive(Clone)]
struct OwnLayout {
    width: usize,
    texts: Vec<usize>,
    columns: Vec<(Kept, u32)>,
    can_be_missing: bool,
    only_keys: bool,
}

/// What all threads share while they collect the rows of a table, if these can go to disk.
pub struct Collecting<'a> {
    rows: RowsOnDisk<'a>,
    layout: RowLayout,
    own: OwnLayout,
    hash: KeyHash,
    /// How many bytes its rows may have in memory, and how many they had so far that aren't in partitions.
    most: usize,
    collected: AtomicUsize,
    /// About how many rows the table has.
    estimated: usize,
    /// Once there's too little memory.
    partitions: OnceLock<Partitions>,
    starting: Mutex<()>,
    reservation: Mutex<Reservation<'a>>,
}

struct Partitions {
    split: Split,
    /// How many bits of a place are the number of its partition.
    bits: u32,
    filter: Vec<AtomicU64>,
    /// How many rows there are with some bits of their hash. No key can have more than the largest of them.
    counters: Vec<AtomicU32>,
    known: Mutex<Known>,
}

impl<'a> Collecting<'a> {
    /// `types` says for each column whether it can be null.
    pub fn new(spill: &'a Spill<'a>, options: &'a Options, memory: &'a QueryMemory, layout: &Layout, can_be_null: &[bool], estimated: usize) -> Self {
        let Layout { width, texts, ref columns, can_be_missing, only_keys, .. } = *layout;
        let types: Vec<(ColumnType, bool)> = columns.iter().zip(can_be_null).map(|((kept, _), can_be_null)| (kept.stored(), *can_be_null)).collect();
        let packed = RowLayout::new((width, texts), &types);
        Collecting {
            rows: RowsOnDisk { spill, options, memory, size: packed.size(), texts: packed.texts.clone() },
            layout: packed,
            own: OwnLayout { width, texts: texts.to_vec(), columns: columns.clone(), can_be_missing, only_keys },
            hash: KeyHash::new(width, texts, options.joins.hash_mask),
            most: {
                let (limit, before) = (memory.limit() as f64 / 100.0, memory.used() as f64);
                let once_built = limit * options.joins.most_stored as f64 - before;
                once_built.min((limit * BUILDING as f64 - before) / TO_BUILD).max(0.0) as usize
            },
            collected: AtomicUsize::new(0),
            estimated,
            partitions: OnceLock::new(),
            starting: Mutex::default(),
            reservation: Mutex::new(memory.nothing()),
        }
    }

    /// The most rows of a chunk before they are moved to partitions.
    pub fn most_rows(&self) -> usize {
        self.rows.collected() / self.layout.size()
    }

    /// If the rows have to be in partitions by now, how.
    fn partitions(&self, is_necessary: bool) -> Result<Option<&Partitions>> {
        let from = self.rows.options.spill.from;
        if self.partitions.get().is_none() && (is_necessary || self.is_too_large() || self.rows.memory.is_over(from)) {
            // Others wait, because they would only need more memory.
            let _only_one = self.starting.lock().unwrap();
            if self.partitions.get().is_none() {
                let bits = self.rows.most_parts().ilog2();
                let most = self.rows.memory.limit() / FILTER_SHARE;
                let words = (self.estimated / KEYS_PER_WORD).min(most / 8).max(1 << 10);
                let words = if words.is_power_of_two() { words } else { words.next_power_of_two() / 2 };
                let counters = words;
                self.reservation.lock().unwrap().grow_to(words * 8 + counters * 4)?;
                let partitions = Partitions {
                    split: self.rows.split(1 << bits, from, self.most),
                    bits,
                    filter: (0..words).map(|_| AtomicU64::new(0)).collect(),
                    counters: (0..counters).map(|_| AtomicU32::new(0)).collect(),
                    known: Mutex::default(),
                };
                self.partitions.set(partitions).ok().expect("only one thread does that");
            }
        }
        Ok(self.partitions.get())
    }

    /// Whether some rows are in partitions, or all have to.
    pub fn is_in_use(&self) -> bool {
        self.partitions.get().is_some() || self.rows.options.spill.from == 0
    }

    /// Whether there are more rows than may stay in memory. Then they have to go to partitions.
    pub fn is_too_large(&self) -> bool {
        self.collected.load(Relaxed) > self.most
    }
}

/// A thread's end of it.
pub struct PartitionWriter<'r, 'a> {
    collecting: &'r Collecting<'a>,
    parts: Option<PartWriter<'r, 'a>>,
    /// How many bytes it had the last time, and how many of them were texts.
    collected: usize,
    of_texts: usize,
    hashes: Vec<u64>,
    places: Vec<*mut u64>,
    /// Texts that rows in memory have the addresses of.
    texts: Vec<Texts<'a>>,
}

// The places are only used within a call.
unsafe impl Send for PartitionWriter<'_, '_> {}

impl<'r, 'a> PartitionWriter<'r, 'a> {
    pub fn new(collecting: &'r Collecting<'a>) -> Self {
        PartitionWriter { collecting, parts: None, collected: 0, of_texts: 0, hashes: vec![], places: vec![], texts: vec![] }
    }

    /// Takes all rows of the thread if there's too little memory for them, or if there was before. `texts` are theirs, and are new after that if no row has any of their addresses.
    pub fn take(&mut self, chunks: &mut Vec<Chunk<'a>>, texts: &mut Texts<'a>, is_necessary: bool) -> Result<()> {
        self.count(chunks, texts);
        let Some(partitions) = self.collecting.partitions(is_necessary)? else { return Ok(()) };
        let on_disk = &self.collecting.rows;
        for chunk in std::mem::take(chunks).into_iter().filter(|chunk| chunk.rows > 0) {
            self.move_rows(&chunk, partitions)?;
            drop(chunk);
            self.parts.as_mut().expect("it has rows").write_if_needed(texts)?;
        }
        if let Some(parts) = &mut self.parts
            && !on_disk.texts.is_empty() && partitions.split.chosen.is_in_use() && texts.bytes() > on_disk.share()
        {
            parts.write_all()?;
            *texts = Texts::with_chunks(Some(on_disk.collected()), on_disk.memory);
            self.of_texts = 0;
        }
        Ok(())
    }

    /// Whether there are many new texts since the last time that it took rows. A chunk of short rows can have texts of several MB.
    pub fn has_many(&self, texts: &Texts) -> bool {
        texts.bytes() > self.of_texts + self.collecting.rows.collected()
    }

    /// Tells the others how many bytes these rows have, which aren't in partitions so far.
    pub fn count(&mut self, chunks: &[Chunk<'a>], texts: &Texts<'a>) {
        let bytes = chunks.iter().map(|chunk| chunk.rows).sum::<usize>() * self.collecting.layout.size() + texts.bytes();
        self.collecting.collected.fetch_add(bytes.saturating_sub(self.collected), Relaxed);
        (self.collected, self.of_texts) = (bytes, texts.bytes());
    }

    /// Copies rows to their partitions. They still have the same texts.
    fn move_rows(&mut self, chunk: &Chunk<'a>, partitions: &'r Partitions) -> Result<()> {
        let Collecting { rows: on_disk, layout, hash, .. } = self.collecting;
        let parts = self.parts.get_or_insert_with(|| PartWriter::new(on_disk, &partitions.split));
        partitions.known.lock().unwrap().add(Known::of(chunk));
        unsafe { hash.run(&chunk.keys, &partitions.filter, &mut self.hashes) };
        for hash in &self.hashes {
            partitions.filter[*hash as usize & (partitions.filter.len() - 1)].fetch_or(filter_bits(*hash), Relaxed);
            partitions.counters[counter(*hash) & (partitions.counters.len() - 1)].fetch_add(1, Relaxed);
        }
        let shift = ROUND_BITS - partitions.bits;
        places_of(&self.hashes, 1 << partitions.bits, |hash| place(hash) >> shift, layout, parts, &mut self.places)?;
        unsafe {
            layout.start(&self.places);
            layout.put_keys(&chunk.keys, &self.places);
            for (number, Values { values, present, .. }) in chunk.columns.iter().enumerate() {
                let is_present = |row: usize| present[row] == 1;
                layout.put(number, values.as_ptr(), None, if present.is_empty() { None } else { Some(&is_present) }, &self.places);
            }
        }
        Ok(())
    }
}

/// Finds a place for each row, given the hash of its key, and which part that belongs to.
fn places_of(hashes: &[u64], count: usize, part: impl Fn(u64) -> usize, layout: &RowLayout, parts: &mut PartWriter, places: &mut Vec<*mut u64>) -> Result<()> {
    let mut sizes = vec![0; count];
    hashes.iter().for_each(|hash| sizes[part(*hash)] += layout.size());
    let mut next = parts.places(&sizes)?;
    places.clear();
    places.extend(hashes.iter().map(|hash| {
        let next = &mut next[part(*hash)];
        let place = *next;
        *next = unsafe { place.add(layout.words) };
        place
    }));
    Ok(())
}

/// How to make a table from packed rows.
struct Blueprint<'a> {
    rows: RowsOnDisk<'a>,
    layout: RowLayout,
    own: OwnLayout,
}

impl<'a> Blueprint<'a> {
    /// The table with all of these rows. `texts` are those that rows in memory have the addresses of.
    fn table<'b>(&self, rows: impl Iterator<Item = Source<'b, 'a>>, texts: Vec<Texts<'a>>, cancel: &Cancel) -> Result<StoredTable<'a>>
    where
        'a: 'b,
    {
        let RowsOnDisk { options, memory, .. } = self.rows;
        let pieces: Vec<Source> = rows.collect();
        let threads = options.threads.min(pieces.len()).max(1);
        let made = in_parallel(threads, pieces.into_iter(), cancel, || Ok((vec![], vec![])), |(chunks, kept), piece| {
            let was_on_disk = !matches!(piece, Source::Piece(Ok(_)));
            let rows = match piece {
                Source::Piece(piece) => self.rows.rows_of(piece)?,
                Source::Again(block) => self.rows.read_again(block)?,
            };
            for some in rows.words().chunks(ROWS_IN_CHUNK * self.layout.words) {
                chunks.push(self.chunk(some, memory)?);
            }
            // Then their texts come right after them.
            if was_on_disk && !self.layout.texts.is_empty() {
                kept.push(rows);
            }
            Ok(())
        })?;
        let (chunks, kept): (Vec<_>, Vec<_>) = made.into_iter().unzip();
        let chunks = chunks.into_iter().map(|chunks| StoredRows { chunks, without_key: vec![], texts: Texts::new(memory) });
        let texts = texts.into_iter().map(|texts| StoredRows { chunks: vec![], without_key: vec![], texts });
        let OwnLayout { width, texts: of_key, columns, can_be_missing, only_keys } = &self.own;
        let layout = Layout { width: *width, texts: of_key, columns: columns.clone(), can_be_missing: *can_be_missing, only_keys: *only_keys, orders: &[], best: None, is_sorted: false };
        let mut table = StoredTable::new(chunks.chain(texts).collect(), &layout, options, memory, cancel)?;
        table.keep_rows(kept.into_iter().flatten().collect());
        Ok(table)
    }

    fn chunk(&self, rows: &[u64], memory: &'a QueryMemory) -> Result<Chunk<'a>> {
        let RowLayout { width, words, .. } = self.layout;
        let mut keys = Vec::with_capacity(rows.len() / words * width);
        rows.chunks_exact(words).for_each(|row| keys.extend(row[..width].iter().map(|number| *number as i64)));
        let columns = self.own.columns.iter().enumerate().map(|(number, (kept, _))| {
            let (mut values, mut present) = (vec![], vec![]);
            self.layout.get(number, rows, &mut values, &mut present);
            Values { kept: *kept, values, present }
        });
        Chunk::with_columns(keys, width, columns.collect(), 0, memory)
    }
}

/// How many rows a chunk gets that's made from packed ones.
const ROWS_IN_CHUNK: usize = 1 << 14;

/// Rows of a table that are on disk, and what's needed to load them.
pub struct TableOnDisk<'a> {
    blueprint: Blueprint<'a>,
    elsewhere: Arc<Elsewhere>,
    /// The part of the rows for some range of places, in order.
    units: Vec<Unit<'a>>,
    /// How many bytes each round may load at most, and which units these are.
    most: usize,
    rounds: Vec<Range<usize>>,
    /// See [`StoredTable::is_needed`], for all parts.
    pub is_needed: bool,
    /// What its rows carry of other tables.
    pub carries: Vec<Carrying>,
    _reservation: Reservation<'a>,
}

/// Rows whose places are within a range.
struct Unit<'a> {
    places: Range<usize>,
    rows: OfPart<'a>,
    /// Whether it would hardly get any smaller. Then most of its rows have the same key.
    is_final: bool,
}

impl<'a> Collecting<'a> {
    /// Moves everything to partitions, and decides which of them stay in memory. Then `finish` makes a table of these.
    pub fn partitioned(&self, writers: Vec<(PartitionWriter<'_, 'a>, StoredRows<'a>)>, cancel: &Cancel) -> Result<InPartitions<'a>> {
        let RowsOnDisk { options, memory, .. } = self.rows;
        let partitions = self.partitions(true)?.expect("they are necessary");
        let threads = options.threads.min(writers.len()).max(1);
        let writers = in_parallel(threads, writers.into_iter(), cancel, || Ok(vec![]), |done, (mut writer, mut rows)| {
            assert!(rows.without_key.is_empty(), "nothing needs rows without a key");
            writer.take(&mut rows.chunks, &mut rows.texts, true)?;
            writer.texts.push(rows.texts);
            let sizes = writer.parts.as_ref().map(PartWriter::sizes);
            done.push((writer, sizes));
            Ok(())
        })?;
        let (writers, sizes): (Vec<_>, Vec<_>) = writers.into_iter().flatten().unzip();
        let Split { chosen, .. } = &partitions.split;
        let sizes = sizes.into_iter().flatten().fold(vec![[0; 2]; chosen.parts()], |all, sizes| all.into_iter().zip(sizes).map(|(all, size)| [all[0] + size[0], all[1] + size[1]]).collect());
        // Threads have written some rows of parts that could stay in memory, because they had too many texts. These would be read again right away, so they count as well.
        let of_rows: usize = chosen.in_memory.iter().map(|bytes| bytes.load(Relaxed)).sum();
        let first = chosen.choose(memory, || sizes.iter().map(|size| size[0]).sum::<usize>() as f64 / of_rows.max(1) as f64);
        let mut left = self.most;
        let fits = |[in_memory, on_disk]: &&[usize; 2]| left.checked_sub(in_memory + on_disk).inspect(|less| left = *less).is_some();
        let first = sizes[..first].iter().take_while(fits).count();
        chosen.choose_from(first);
        let done = in_parallel(threads, writers.into_iter(), cancel, || Ok(vec![]), |done, mut writer| {
            let mut texts = std::mem::take(&mut writer.texts);
            if let Some(parts) = &mut writer.parts {
                parts.write_from(first)?;
                if first < chosen.parts() {
                    texts = parts.keep_texts(texts)?;
                }
            }
            done.push((writer.parts, texts));
            Ok(())
        })?;
        let (parts, texts): (Vec<_>, Vec<_>) = done.into_iter().flatten().unzip();
        let parts = by_part(parts.into_iter().flatten(), chosen.parts());
        if first < parts.len() {
            let [written, before] = self.rows.spill.written().map(|bytes| bytes.div_ceil(1 << 20));
            cancel.note(|| format!("  {} of {} partitions of the next table went to disk, {before} MB so far, and {written} after compressing them", parts.len() - first, parts.len()));
        }
        Ok(InPartitions { parts, first, texts: texts.into_iter().flatten().collect() })
    }

    /// Makes a table of what's in memory. If some rows aren't, also returns these.
    pub fn finish(self, InPartitions { mut parts, first, texts }: InPartitions<'a>, cancel: &Cancel) -> Result<(StoredTable<'a>, Option<TableOnDisk<'a>>)> {
        let Collecting { rows, layout, own, hash, partitions, reservation, .. } = self;
        let Partitions { bits, filter, counters, known, .. } = partitions.into_inner().expect("all rows are in partitions");
        let blueprint = Blueprint { rows, layout, own };
        let on_disk = parts.split_off(first);
        let mut table = blueprint.table(parts.into_iter().flat_map(OfPart::pieces).map(Source::Piece), texts, cancel)?;
        if on_disk.iter().all(|part| part.bytes().0 == 0) {
            return Ok((table, None));
        }
        let shift = ROUND_BITS - bits;
        let most_matches = counters.into_iter().map(AtomicU32::into_inner).max().unwrap_or(0) as usize;
        let known = Known { most_matches, ..known.into_inner().unwrap() };
        let elsewhere = Arc::new(Elsewhere { hash, filter, rounds: OnceLock::new(), known });
        table.has_more(elsewhere.clone(), first << shift);
        let unit = |(number, rows): (usize, OfPart<'a>)| Unit { places: (first + number) << shift..(first + number + 1) << shift, rows, is_final: false };
        let units = on_disk.into_iter().enumerate().map(unit).collect();
        Ok((table, Some(TableOnDisk { blueprint, elsewhere, units, most: 0, rounds: vec![], is_needed: false, carries: vec![], _reservation: reservation.into_inner().unwrap() })))
    }
}

/// All rows of a table in partitions, those from the first one on disk, and the texts of those in memory.
pub struct InPartitions<'a> {
    parts: Vec<OfPart<'a>>,
    first: usize,
    texts: Vec<Texts<'a>>,
}

impl<'a> TableOnDisk<'a> {
    /// Splits what would take too much memory at once, now that somebody is about to look up its rows. Together with others, so many tables are looked up at the same time. Returns in how
    /// many rounds this one is loaded.
    pub fn split_large(&mut self, tables: usize, cancel: &Cancel) -> Result<usize> {
        let RowsOnDisk { memory, options, .. } = self.blueprint.rows;
        let most = (memory.left() as f64 / (ROUND_SHARE + tables - 1) as f64 / TO_BUILD) as usize;
        let all = self.units.iter().map(|unit| unit.rows.bytes().1).sum::<usize>();
        let most = most.min(options.joins.largest_round).max(all / MOST_ROUNDS).max(1);
        let mut units = vec![];
        let mut next: Vec<Unit> = std::mem::take(&mut self.units).into_iter().rev().collect();
        while let Some(unit) = next.pop() {
            let bytes = unit.rows.bytes().1;
            if bytes <= most || unit.is_final || unit.places.len() == 1 {
                units.push(unit);
                continue;
            }
            let bits = (2 * bytes / most).max(2).ilog2().min(unit.places.len().ilog2()).min(MOST_PARTS.ilog2());
            next.extend(self.split(unit, bits, cancel)?.into_iter().rev());
        }
        (self.units, self.most) = (units, most);
        Ok(self.count_rounds())
    }

    /// Loads twice as much in each round. Returns how many there are then.
    pub fn load_more_at_once(&mut self) -> usize {
        self.most = self.most.saturating_mul(2);
        self.count_rounds()
    }

    fn count_rounds(&mut self) -> usize {
        self.rounds.clear();
        let mut size = usize::MAX;
        for (number, unit) in self.units.iter().enumerate() {
            let bytes = unit.rows.bytes().1;
            if size.saturating_add(bytes) > self.most {
                self.rounds.push(number..number);
                size = 0;
            }
            size += bytes;
            self.rounds.last_mut().expect("there's one").end = number + 1;
        }
        self.rounds.len()
    }

    /// From now on, everybody who looks up a row gets to know in which round it's loaded.
    pub fn decide(&self) {
        let mut of_places = vec![0u16; 1 << ROUND_BITS];
        for (round, of_round) in self.rounds.iter().enumerate() {
            self.units[of_round.clone()].iter().for_each(|unit| of_places[unit.places.clone()].fill(round as u16 + 1));
        }
        self.elsewhere.rounds.set(of_places).expect("that's only decided once");
    }

    /// Splits a unit by some more bits of the hashes.
    fn split(&self, unit: Unit<'a>, bits: u32, cancel: &Cancel) -> Result<Vec<Unit<'a>>> {
        let Blueprint { rows: on_disk, layout, .. } = &self.blueprint;
        let (all, size) = (unit.rows.bytes().0, unit.places.len() >> bits);
        let split = on_disk.split(1 << bits, 0, usize::MAX);
        let (hash, start) = (&self.elsewhere.hash, unit.places.start);
        let parts = split_all(on_disk, &split, unit.rows.pieces(), cancel, |rows, parts| {
            let (mut keys, mut hashes, mut places) = (vec![], vec![], vec![]);
            for some in rows.words().chunks(BATCH * layout.words) {
                keys.clear();
                some.chunks_exact(layout.words).for_each(|row| keys.extend(row[..layout.width].iter().map(|number| *number as i64)));
                unsafe { hash.run(&keys, &self.elsewhere.filter, &mut hashes) };
                places_of(&hashes, 1 << bits, |hash| (place(hash) - start) / size, layout, parts, &mut places)?;
                for (row, place) in some.chunks_exact(layout.words).zip(&places) {
                    unsafe { place.copy_from_nonoverlapping(row.as_ptr(), layout.words) };
                }
            }
            Ok(())
        })?;
        cancel.note(|| format!("  a partition of {} rows was too large, and got {} smaller ones", all / layout.size(), parts.len()));
        let largest = parts.iter().map(|part| part.bytes().0).max().unwrap_or(0);
        let unit = |(number, rows): (usize, OfPart<'a>)| {
            let first = start + number * size;
            // If that hardly helped, it doesn't the next time, either.
            Unit { is_final: rows.bytes().0 == largest && largest > all / 4 * 3, places: first..first + size, rows }
        };
        Ok(parts.into_iter().enumerate().map(unit).collect())
    }

    /// How many bytes it has on disk, with everything in memory.
    pub fn size(&self) -> usize {
        self.units.iter().map(|unit| unit.rows.bytes().1).sum()
    }

    /// The table for a round, and all others that it [carries](StoredTable::split_carried). If it's the last time, its space on disk is given back.
    #[allow(clippy::type_complexity)]
    pub fn load(&mut self, round: usize, is_last: bool, cancel: &Cancel) -> Result<(StoredTable<'a>, Vec<(usize, StoredTable<'a>)>)> {
        let units = &mut self.units[self.rounds[round].clone()];
        let mut table = if is_last {
            self.blueprint.table(units.iter_mut().flat_map(|unit| std::mem::take(&mut unit.rows).pieces().map(Source::Piece)), vec![], cancel)?
        } else {
            self.blueprint.table(units.iter().flat_map(|unit| &unit.rows.blocks).map(Source::Again), vec![], cancel)?
        };
        table.is_needed = self.is_needed;
        let mut carried = vec![];
        for carrying in &self.carries {
            carried.extend(table.split_carried(carrying, self.blueprint.rows.memory)?);
        }
        Ok((table, carried))
    }
}

/// Where rows are that become a table.
enum Source<'b, 'a> {
    Piece(Piece<'a>),
    /// They are on disk, and stay there.
    Again(&'b Block),
}
