//! Finds the best match for each row of a stored table by reading the table that the matches are from. So nothing has to be stored of the latter but the best rows, however
//! large it is:
//!
//! ```text
//! trades, stored in the order of time     prices, read in any order
//! 10:00  ← 09:58                          09:58 → belongs to 10:00, the first trade that isn't earlier
//! 10:05  ← 10:03                          10:01 → belongs to 10:05, but only until there's a later one, such as 10:03
//! 10:07  none, so it's 10:03 as well
//! ```
//!
//! Each row of the stored table is a **slot** for one match. Every thread has slots of its own, and in the end, the best ones of all threads are stored as a table. A row with
//! an empty slot has the same match as the one before it.

use super::{
    Stored,
    lookup::KeyKernel,
    store::{Chunk, Kept, Rows, Shared, Values},
    table::StoredTable,
};
use crate::{
    Result,
    batch::{Batch, Columns},
    limit::{QueryMemory, Reservation},
    pieces::prefetch,
    schedule::{Cancel, in_parallel},
    sink::{BATCH, NO_STATE, Sink},
    text::Texts,
};
use compiler::{Best, Bytes, ColumnBatch, ColumnType, JoinTable, PLACES_IN_MORSEL, ROWS_PER_STEP, Scan, StoredStage};
use std::{ops::Range, slice::from_raw_parts, sync::Mutex};

/// What all threads share.
pub struct Slots<'a, 'm> {
    /// Makes the numbers that say which of several rows is the best one.
    key: KeyKernel<'a>,
    /// Whether it's the largest of the first one of them. All others are better if they are smaller.
    is_largest: bool,
    columns: Vec<(usize, Kept)>,
    /// The position of the slots in the scan.
    slots: usize,
    count: usize,
    memory: &'m QueryMemory,
}

/// The place in a slot that has nothing yet. Every real one comes before that.
const EMPTY: i64 = i64::MAX;

/// Texts that nobody needs anymore can take this many bytes in each thread, and as many as the others.
const MOST_UNUSED: usize = 256 << 10;

impl<'a, 'm> Slots<'a, 'm> {
    /// `table` is the one that is read, and `count` how many rows the other one has.
    pub fn new(plan: &'a StoredStage, table: &JoinTable, stored: &Stored, count: usize, memory: &'m QueryMemory) -> Self {
        let Shared { key, columns, .. } = Shared::new(plan, table, stored, vec![]);
        Slots { key, is_largest: plan.best == Some(Best::Last), columns, slots: slots_of(&plan.scan), count, memory }
    }

    /// If several rows are equally good, the last one is taken if it's about the largest number. That's the one next to the end of a range in a sorted table.
    fn rank_of(&self, place: i64) -> i64 {
        if self.is_largest { EMPTY - 1 - place } else { place }
    }

    /// What is needed after all filters, by its position in the scan.
    pub fn reads(&self) -> Vec<usize> {
        self.key.reads().iter().copied().chain(self.columns.iter().map(|(position, _)| *position)).chain([self.slots]).collect()
    }

    /// What's stored for each match.
    pub fn columns(&self) -> impl Iterator<Item = Kept> {
        self.columns.iter().map(|(_, kept)| *kept)
    }
}

/// The last lookup of the scan returns them.
fn slots_of(scan: &Scan) -> usize {
    scan.columns.len() + scan.lookups.len() - 1
}

/// The slots of a thread, and their texts.
struct Found<'m> {
    best: BestRows,
    texts: Texts<'m>,
    /// How many bytes the texts took when none of them was unused.
    used: usize,
    _reservation: Reservation<'m>,
}

struct BestRows {
    /// For each slot, the numbers of the row that's in there, and then its place in the table. They are changed so that the best row has the smallest ones. If two rows have the same
    /// numbers, any of them would do. But with the place, it's the same one each time, whichever thread has read it, and also if the other table is stored. That costs no time, only a bit of
    /// memory.
    ranks: Vec<i64>,
    /// How many of these a slot has.
    width: usize,
    columns: Vec<Values>,
}

impl BestRows {
    fn rank(&self, slot: usize) -> &[i64] {
        &self.ranks[slot * self.width..(slot + 1) * self.width]
    }

    fn place(&self, slot: usize) -> i64 {
        self.ranks[(slot + 1) * self.width - 1]
    }
}

/// How many rows before a slot is needed, it's asked for.
const AHEAD: usize = 16;

/// Reads the table.
pub struct Worker<'a, 'm> {
    shared: &'a Slots<'a, 'm>,
    batch: Batch<'a>,
    /// Only once there's a row.
    found: Option<Found<'m>>,
    /// The place of the next row.
    place: i64,
    keys: Vec<i64>,
    numbers: Vec<u32>,
    /// Slots that have changed, and the rows that are in there now.
    changed: Vec<(u32, u32)>,
}

impl<'m> Found<'m> {
    fn new(shared: &Slots<'_, 'm>) -> Result<Self> {
        let (count, width) = (shared.count, shared.key.rows.width);
        let width = width + 1;
        let of_row = width * 8 + shared.columns().map(|kept| kept.stored().width() + 1).sum::<usize>();
        let _reservation = shared.memory.reserve(count * of_row)?;
        let columns = shared.columns().map(|kept| Values { kept, values: vec![0; count * kept.stored().width()], present: vec![0; count] }).collect();
        Ok(Found { best: BestRows { ranks: vec![EMPTY; count * width], width, columns }, texts: Texts::new(shared.memory), used: 0, _reservation })
    }

    /// Copies all texts that are still needed, once most of them aren't.
    fn drop_unused(&mut self, memory: &'m QueryMemory) -> Result<()> {
        if self.texts.bytes() < 2 * self.used + MOST_UNUSED {
            return Ok(());
        }
        let mut texts = Texts::new(memory);
        for Values { values, present, .. } in self.best.columns.iter_mut().filter(|column| column.kept.stored() == ColumnType::Text) {
            for (value, _) in values.as_chunks_mut::<16>().0.iter_mut().zip(present).filter(|(_, present)| **present == 1) {
                let text: Bytes = unsafe { value.as_ptr().cast::<Bytes>().read_unaligned() };
                unsafe { value.as_mut_ptr().cast::<Bytes>().write_unaligned(texts.keep(text)?) };
            }
        }
        (self.used, self.texts) = (texts.bytes(), texts);
        Ok(())
    }
}

impl<'a, 'm> Worker<'a, 'm> {
    pub fn new(shared: &'a Slots<'a, 'm>, batch: Batch<'a>) -> Self {
        Worker { shared, batch, found: None, place: 0, keys: vec![], numbers: vec![0; BATCH + ROWS_PER_STEP], changed: vec![] }
    }

    fn add(&mut self, source: &mut dyn Columns, count: usize) -> Result<()> {
        let Worker { shared, batch, found, place, keys, numbers, changed } = self;
        let first = *place;
        *place += count as i64;
        let slots = unsafe { from_raw_parts(batch.column(source, shared.slots)?.values.cast::<u32>(), count) };
        batch.with_columns(source, shared.key.reads(), |columns| unsafe { shared.key.run(columns, count, numbers, keys) })?;
        let width = shared.key.rows.width;
        assert_eq!(keys.len(), count * width, "a row with null in there has no slot");
        if shared.is_largest {
            keys.iter_mut().step_by(width).for_each(|number| *number = !*number);
        }
        let found = match found {
            Some(found) => found,
            None => found.insert(Found::new(shared)?),
        };
        let Found { best, texts, .. } = &mut *found;
        changed.clear();
        // Files are often in the order of time. Then the first of these rows for a slot is already the best one.
        let in_order = |row: usize| if shared.is_largest { count - 1 - row } else { row };
        assert!(slots.iter().all(|slot| (*slot as usize) < shared.count));
        for row in (0..count).map(in_order) {
            let (slot, own) = (slots[row], shared.rank_of(first + row as i64));
            // Slots are spread over far more memory than the cache has.
            if let Some(next) = slots.get(if shared.is_largest { row.wrapping_sub(AHEAD) } else { row + AHEAD }) {
                prefetch(best.ranks.as_ptr().wrapping_add(*next as usize * (width + 1)).cast());
            }
            let rank = unsafe { best.ranks.get_unchecked_mut(slot as usize * (width + 1)..(slot as usize + 1) * (width + 1)) };
            if let [number, place] = rank {
                if (keys[row], own) < (*number, *place) {
                    (*number, *place) = (keys[row], own);
                    changed.push((slot, row as u32));
                }
            } else if (&keys[row * width..(row + 1) * width], own) < (&rank[..width], rank[width]) {
                rank[..width].copy_from_slice(&keys[row * width..(row + 1) * width]);
                rank[width] = own;
                changed.push((slot, row as u32));
            }
        }
        // Nothing else is needed of a row if there's a better one for the same slot.
        changed.retain(|(slot, row)| best.place(*slot as usize) == shared.rank_of(first + *row as i64));
        if changed.is_empty() {
            return Ok(());
        }
        for ((position, _), column) in shared.columns.iter().zip(&mut best.columns) {
            let from = batch.column(source, *position)?;
            match column.kept.stored() {
                ColumnType::Int32 => put::<4>(column, from, changed, &mut Ok)?,
                ColumnType::Int64 => put::<8>(column, from, changed, &mut Ok)?,
                ColumnType::Text => put::<16>(column, from, changed, &mut |value| {
                    let text = unsafe { texts.keep(value.as_ptr().cast::<Bytes>().read_unaligned())? };
                    let mut value = [0; 16];
                    unsafe { value.as_mut_ptr().cast::<Bytes>().write_unaligned(text) };
                    Ok(value)
                })?,
            }
        }
        found.drop_unused(shared.memory)
    }
}

/// Copies the values of some rows to their slots, after changing them.
fn put<const WIDTH: usize>(to: &mut Values, from: ColumnBatch, changed: &[(u32, u32)], change: &mut dyn FnMut([u8; WIDTH]) -> Result<[u8; WIDTH]>) -> Result<()> {
    let values = to.values.as_chunks_mut::<WIDTH>().0;
    for (slot, row) in changed {
        let (slot, row) = (*slot as usize, *row as usize);
        let is_present = from.valid.is_null() || unsafe { *from.valid.add(row / 8) } >> (row % 8) & 1 == 1;
        to.present[slot] = is_present as u8;
        // What's in place of a null can have an address without a text.
        values[slot] = if is_present { change(unsafe { from.values.cast::<[u8; WIDTH]>().add(row).read_unaligned() })? } else { [0; WIDTH] };
    }
    Ok(())
}

impl Sink for Worker<'_, '_> {
    fn start_morsel(&mut self, number: usize) {
        self.place = (number as i64) << PLACES_IN_MORSEL;
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            self.add(columns, left)?;
        }
        self.batch.end(left);
        Ok(())
    }
}

/// How many slots a thread puts together at once.
const PART: usize = 1 << 14;

/// The best rows of all threads, as those of a table that is stored by the numbers of their slots.
pub fn best_rows<'m>(shared: &Slots<'_, 'm>, workers: Vec<Worker<'_, 'm>>, threads: usize, cancel: &Cancel) -> Result<Vec<Rows<'m>>> {
    let (mut found, mut texts, mut reservations) = (vec![], vec![], vec![]);
    for Found { best, texts: own, _reservation, .. } in workers.into_iter().filter_map(|worker| worker.found) {
        found.push(best);
        texts.push(own);
        reservations.push(_reservation);
    }
    let parts: Vec<Range<usize>> = (0..shared.count.div_ceil(PART)).map(|part| part * PART..((part + 1) * PART).min(shared.count)).collect();
    let chunks: Vec<Mutex<Option<Chunk>>> = parts.iter().map(|_| Mutex::new(None)).collect();
    if !found.is_empty() {
        let tasks = parts.into_iter().zip(&chunks).enumerate();
        in_parallel(threads.min(chunks.len()), tasks, cancel, || Ok(()), |(), (number, (slots, chunk))| {
            // For each slot with a row, which thread has the best one.
            let best: Vec<(usize, &BestRows)> = slots.filter_map(|slot| {
                let best = found.iter().min_by(|a, b| a.rank(slot).cmp(b.rank(slot))).expect("there's at least one");
                (best.place(slot) != EMPTY).then_some((slot, best))
            }).collect();
            let columns = shared.columns().enumerate().map(|(number, kept)| {
                let (width, mut values) = (kept.stored().width(), Vec::with_capacity(best.len() * kept.stored().width()));
                best.iter().for_each(|(slot, found)| values.extend_from_slice(&found.columns[number].values[slot * width..(slot + 1) * width]));
                Values { kept, values, present: best.iter().map(|(slot, found)| found.columns[number].present[*slot]).collect() }
            });
            *chunk.lock().unwrap() = Some(Chunk::with_columns(best.iter().map(|(slot, _)| *slot as i64).collect(), 1, columns.collect(), number, shared.memory)?);
            Ok(())
        })?;
    }
    let chunks = chunks.into_iter().filter_map(|chunk| chunk.into_inner().unwrap()).filter(|chunk| chunk.rows > 0).collect();
    let of_texts = |texts: Texts<'m>| Rows { chunks: vec![], without_key: vec![], texts };
    let all = [Rows { chunks, ..of_texts(Texts::new(shared.memory)) }];
    Ok(all.into_iter().chain(texts.into_iter().map(of_texts)).collect())
}

/// For each row of the stored table, the number of its match in the table with the best rows, or of the one that stands for none. The row that stands for no match has none, either, and neither do
/// those whose number is `null`.
pub fn matches(stored: &StoredTable, null: Option<i64>, best: &StoredTable, slots: &[i64], is_largest: bool) -> Vec<u32> {
    let none = best.no_match();
    let mut matches = vec![none; stored.rows + 1];
    unsafe { best.look_up(slots, |slot, row| matches[slots[slot] as usize] = row) };
    let (starts, order) = stored.sorted().expect("it was sorted for that");
    // Those without a key come after all others, and have no match.
    for key in starts[..starts.len() - 2].windows(2) {
        let (start, end) = (key[0] as usize, key[1] as usize);
        // Those with null come last. They may not get the match of the row before.
        let end = null.map_or(end, |null| start + order[start..end].partition_point(|number| *number < null));
        let rows = &mut matches[start..end];
        let mut last = none;
        let mut fill = |row: &mut u32| if *row == none { *row = last } else { last = *row };
        if is_largest { rows.iter_mut().for_each(&mut fill) } else { rows.iter_mut().rev().for_each(&mut fill) }
    }
    matches
}
