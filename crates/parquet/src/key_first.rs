//! Reads the column that decides about the order first, if only the best rows are needed, as in `SELECT * FROM t WHERE url LIKE '%x%' ORDER BY time LIMIT 10`.
//!
//! That's for files that aren't in memory yet, and don't have an index for this column. Its values say as much as one: the smallest and the largest of each [block](BLOCK) of rows. So all other columns
//! are only fetched where a row can still be good enough:
//!
//! ```text
//! time of a row group → bounds of its blocks → rows before the bound → pages of the other columns with these rows
//! ```
//!
//! **It starts slowly.** At first, there's no bound, or a bad one, and then most of a row group is needed. So only as many of them are on their way as are done, and two more. Each one has a better bound
//! than those before it. If the filter leaves hardly any rows, there may never be one, but after a few row groups, that doesn't hold anything up anymore.

use super::{
    InFile, Morsel, ParquetTable,
    column::{self, ColumnReader},
    index::{self, Bounds, Stretch},
    metadata::{HasLevels, PartOfColumn},
    runs::Definition,
};
use crate::PADDING;
use extension::{BATCH, BestKey, BestRows, ColumnBatch, ColumnType, Counted, Fetch, FileBytes, Hints, Memory, Progress, ReadMemory, Result, Statistics, Type, catch, float_order};
use std::{
    ops::Range,
    sync::{Arc, atomic::{AtomicUsize, Ordering::Relaxed}},
};
use tokio::sync::Notify;

/// How many rows have bounds together. That's far fewer than most pages have.
const BLOCK: usize = BATCH;

/// How many row groups have their key read at the same time, ahead of the others.
pub const AT_ONCE: usize = 16;

/// How many times as large as the key all other columns have to be. What was left out isn't in memory the next time either, so the key is read twice each time. For `SELECT phrase FROM t ORDER BY time
/// LIMIT 10` with short phrases, that took a third longer than without it.
const LEAST_OTHERS: usize = 2;

/// What decompressing and decoding a key can take. It's only there for a moment, so nobody counts it. If that isn't enough, the row group is read as usual.
const MOST_MEMORY: usize = 64 << 20;

/// What's known about each block of a row group.
pub struct Blocks {
    bounds: Vec<Statistics<'static>>,
    rows: usize,
    ty: Type,
}

impl Bounds for Blocks {
    fn count(&self) -> usize {
        self.bounds.len()
    }

    fn rows(&self, block: usize) -> Range<usize> {
        block * BLOCK..self.rows.min((block + 1) * BLOCK)
    }

    fn known(&self, block: usize) -> Statistics<'_> {
        self.bounds[block]
    }

    fn ty(&self) -> Type {
        self.ty
    }
}

/// What's known about the keys of a scan.
pub struct KeyFirst {
    best: BestRows,
    /// See [`LEAST_OTHERS`].
    least_others: usize,
    /// How many row groups were started, and how many are done.
    started: AtomicUsize,
    done: AtomicUsize,
    is_done: Notify,
    /// For the record: how many rows of these row groups there are, and how many were left out before anything else of them was read.
    rows: AtomicUsize,
    left_out: AtomicUsize,
}

impl KeyFirst {
    /// `None` if the order isn't about a single column with numbers, or if nothing else is needed.
    pub fn new(table: &ParquetTable, hints: &Hints, columns: &[usize], always: bool) -> Option<Self> {
        let best = hints.best.clone()?;
        let key = best.keys[0].column;
        let ty = table.columns.get(key)?.ty;
        let is_possible = best.keys.iter().all(|other| other.column == key) && !ty.is_text() && !ty.can_be_large() && columns.iter().any(|column| *column != key);
        is_possible.then(|| KeyFirst { best, least_others: if always { 0 } else { LEAST_OTHERS }, started: AtomicUsize::new(0), done: AtomicUsize::new(0), is_done: Notify::new(), rows: AtomicUsize::new(0), left_out: AtomicUsize::new(0) })
    }

    /// What decides about the order, if that's a single key.
    pub fn only_key(&self) -> Option<&BestKey> {
        if let [key] = &self.best.keys[..] { Some(key) } else { None }
    }

    /// Reads the key of a row group, and finds its bounds. `None` if that isn't worth it, or if it isn't possible. Then, whoever reads all of it finds out what's wrong.
    pub async fn blocks(&self, table: Arc<ParquetTable>, morsel: &Morsel, fetch: &Fetch, progress: &dyn Progress) -> Option<Blocks> {
        let (file, number) = (table.files[morsel.file].storage.clone(), self.best.keys[0].column);
        let InFile::Values { leaf, nesting: None, .. } = table.columns[number].files[morsel.file] else { return None };
        let range = table.files[morsel.file].metadata.row_groups[morsel.row_group].range(leaf);
        let len = (range.end - range.start) as usize;
        let is_worth_it = fetch.bytes() >= (1 + self.least_others) * len;
        let is_in_memory = || fetch.ranges.iter().all(|range| file.cached(range.clone(), PADDING).is_some());
        if morsel.places.is_some() || morsel.is_ruled_out || !is_worth_it || !progress.is_needed(&morsel.least) || is_in_memory() {
            return None;
        }
        let data = match file.cached(range.clone(), PADDING) {
            Some(data) => data,
            None => FileBytes::Buffer(file.read(vec![(range, vec![0; len + PADDING])]).await.ok()?.pop()?, len),
        };
        let (file, row_group) = (morsel.file, morsel.row_group);
        let blocks = tokio::task::spawn_blocking(move || catch(|| blocks_of(&table, number, (file, row_group), &data)).ok());
        blocks.await.expect("a broken file is an error, and nothing else panics")
    }

    /// Waits as long as it's better if others find a bound first. Without a filter, the bounds of the blocks are enough for that.
    pub async fn wait(&self) {
        let before = self.started.fetch_add(1, Relaxed);
        while !self.best.is_certain && before > 2 * self.done.load(Relaxed) {
            self.is_done.notified().await;
        }
    }

    /// Called after each row group.
    pub fn count_done(&self) {
        self.done.fetch_add(1, Relaxed);
        self.is_done.notify_one();
    }

    /// Which rows of a row group can still be needed.
    pub fn select(&self, blocks: &Blocks, progress: &dyn Progress) -> Vec<Stretch> {
        let all = 0..blocks.rows;
        let (selected, _) = index::stretches(&self.best, std::slice::from_ref(&all), blocks, progress);
        self.rows.fetch_add(all.len(), Relaxed);
        self.left_out.fetch_add(all.len() - selected.iter().map(|stretch| stretch.rows.len()).sum::<usize>(), Relaxed);
        selected
    }

    /// For the record of a statement.
    pub fn result(&self) -> Option<String> {
        let (rows, left_out) = (self.rows.load(Relaxed), self.left_out.load(Relaxed));
        (rows > 0).then(|| format!("the keys of {} rows were read first, and ruled out {} of them", extension::grouped(rows), extension::grouped(left_out)))
    }
}

/// The bounds of each block of a row group, given its key.
fn blocks_of(table: &ParquetTable, number: usize, (file, row_group): (usize, usize), data: &FileBytes) -> Result<Blocks> {
    struct AtMost(AtomicUsize);
    impl Memory for AtMost {
        fn take(&self, bytes: usize) -> Result<()> {
            let before = self.0.try_update(Relaxed, Relaxed, |left| left.checked_sub(bytes));
            before.map(|_| ()).map_err(|_| extension::Error::Unreadable("the key takes too much memory".into()))
        }

        fn give_back(&self, bytes: usize) {
            self.0.fetch_add(bytes, Relaxed);
        }
    }
    let (column, row_group) = (&table.columns[number], &table.files[file].metadata.row_groups[row_group]);
    let InFile::Values { leaf, physical, conversion, level, nesting: None } = column.files[file] else { unreachable!("only these are read") };
    let (left, ty) = (AtMost(AtomicUsize::new(MOST_MEMORY)), column.ty);
    let (memory, mut counted, mut buffers) = (ReadMemory::new(&left), Counted::default(), column::Buffers::default());
    let levels = (level > 0).then_some(Definition { present: level, most: level });
    let pages = row_group.pages(leaf, HasLevels { repetition: false, definition: levels.is_some() }, [PartOfColumn::Pages { data, starts: None }], &mut counted, &memory)?;
    let mut reader = ColumnReader::new(ty.stored(), physical, conversion, levels, pages, &mut buffers, &memory);
    let bounds = (0..row_group.rows).step_by(BLOCK).map(|start| {
        let rows = BLOCK.min(row_group.rows - start);
        unsafe { bounds_of(reader.read(rows), rows, ty) }
    });
    Ok(Blocks { bounds: bounds.collect(), rows: row_group.rows, ty })
}

/// What's known about some numbers after looking at all of them.
///
/// # Safety
/// There have to be so many.
unsafe fn bounds_of(ColumnBatch { values, valid }: ColumnBatch, rows: usize, ty: Type) -> Statistics<'static> {
    let stored = ty.stored();
    let value = |row: usize| unsafe {
        let value = match stored {
            ColumnType::Int32 => values.cast::<i32>().add(row).read_unaligned() as i64,
            _ => values.cast::<i64>().add(row).read_unaligned(),
        };
        // That's also an order for NaN, which comes last.
        if ty.is_float() { float_order(value, stored) } else { value }
    };
    let is_there = |row: &usize| valid.is_null() || unsafe { *valid.add(row / 8) } >> (row % 8) & 1 == 1;
    let (mut min, mut max, mut count) = (i64::MAX, i64::MIN, 0);
    for value in (0..rows).filter(is_there).map(value) {
        (min, max, count) = (min.min(value), max.max(value), count + 1);
    }
    let any = count > 0;
    Statistics { min: any.then_some(min), max: any.then_some(max), nulls: Some(rows - count), are_exact: true, ..Statistics::default() }
}
