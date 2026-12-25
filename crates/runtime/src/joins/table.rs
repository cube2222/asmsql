//! A table that was stored. All threads build it together, from the rows that each of them has collected:
//!
//! 1. `index.rs` finds out which rows have the same key, and numbers the different keys.
//! 2. If keys repeat, rows with the same one are moved next to each other. For that, threads count the rows of each key, and then know
//!    where each of their own goes.
//! 3. The values of all columns are moved to their places.

use super::{
    building::{Building, List, prefix_sums},
    index::{Found, Index},
    store::{Chunk, Kept, Rows, Values},
    too_many_rows,
};
use crate::{
    Options, Result, Type,
    limit::{QueryMemory, Reservation},
    schedule::Cancel,
    sink::BATCH,
    text::Texts,
};
use compiler::{Bounds, Column, ColumnBatch, ColumnType, KeyRows, ROWS_PER_STEP, TEXT_SLACK, float_order};
use std::ptr::null;

pub struct StoredTable<'a> {
    pub rows: usize,
    /// The most rows with the same key.
    pub most_matches: usize,
    /// The columns that are needed later, by their number in the table, and the keys of matches in other tables.
    pub columns: Vec<(usize, StoredColumn)>,
    pub matches: Vec<(usize, StoredColumn)>,
    pub index: Index<'a>,
    /// The smallest and largest value of each number in the keys.
    key_ranges: Vec<Option<(i64, i64)>>,
    /// Where the rows of each key start, and the end of the last ones. Empty if all keys are different.
    starts: Vec<u32>,
    /// What keys and columns have the addresses of.
    _texts: Vec<Texts<'a>>,
    _reservations: Vec<Reservation<'a>>,
}

// Nothing adds texts anymore, and only that uses pointers.
unsafe impl Sync for StoredTable<'_> {}

/// The values of a column in all rows.
pub struct StoredColumn {
    values: Vec<u8>,
    valid: Option<Vec<u8>>,
    /// Those of a [`Column`]. For floats, that's about their order.
    pub bounds: Bounds,
}

impl StoredColumn {
    pub fn all(&self) -> ColumnBatch {
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ref().map_or(null(), |valid| valid.as_ptr()) }
    }
}

/// How many bytes the values of a column take, with room for what kernels read after them.
pub fn size_of_values(rows: usize, ty: ColumnType) -> usize {
    rows.next_multiple_of(ROWS_PER_STEP) * ty.width() + TEXT_SLACK
}

impl<'a> StoredTable<'a> {
    /// Puts together what all threads have.
    pub fn new(parts: Vec<Rows<'a>>, key: &KeyRows, options: &Options, memory: &'a QueryMemory, cancel: &Cancel) -> Result<Self> {
        let building = Building::new(parts.iter().flat_map(|part| &part.chunks), options.threads, memory, cancel);
        let rows = building.rows;
        if rows >= u32::MAX as usize {
            return Err(too_many_rows());
        }
        let key_ranges = (0..key.width).map(|at| building.key_range(at)).collect();
        let (index, numbers) = Index::new(&building, key, &options.joins)?;
        let mut reservations = vec![];
        let (mut starts, mut most_matches, mut places) = (vec![], 1, numbers);
        if index.keys < rows {
            let numbers = places.expect("some rows have the same key");
            let (list, new, most) = sort(&building, &numbers, index.keys)?;
            let (list, reservation) = unsafe { list.finish() };
            reservations.push(reservation);
            (starts, most_matches, places) = (list, most, Some(new));
        }
        let (columns, reservation) = gather(&building, places.as_ref())?;
        reservations.extend(reservation);
        let (mut own, mut matches) = (vec![], vec![]);
        for (kept, values) in columns {
            match kept {
                Kept::Column(number, _) => own.push((number, values)),
                Kept::Match(other) => matches.push((other, values)),
            }
        }
        let texts = parts.into_iter().map(|part| part.texts).collect();
        Ok(StoredTable { rows, most_matches, columns: own, matches, index, key_ranges, starts, _texts: texts, _reservations: reservations })
    }

    /// Calls `found` with the number of each key that some rows have, and the number of the same key in this table. It's for keys that
    /// aren't from a scan, such as those of a sample.
    ///
    /// # Safety
    /// The strings of the keys have to be there.
    #[allow(dead_code)]
    pub unsafe fn look_up(&self, keys: &[i64], mut found: impl FnMut(usize, u32)) {
        let (mut batch, width) = (Found::default(), self.key_ranges.len());
        // Some kernels overwrite what comes after the keys.
        let mut own: Vec<i64> = Vec::with_capacity(BATCH * width + ROWS_PER_STEP);
        for (number, keys) in keys.chunks(BATCH * width).enumerate() {
            own.clear();
            own.extend_from_slice(keys);
            let count = unsafe { self.index.find(&own, keys.len() / width, &mut batch) };
            batch.keys[..count].iter().for_each(|key| found(number * BATCH + *key as usize, batch.matches[*key as usize]));
        }
    }

    /// The smallest and largest number at a place in the keys. For a part of a string, that means nothing.
    #[allow(dead_code)]
    pub fn key_range(&self, at: usize) -> Option<(i64, i64)> {
        self.key_ranges[at]
    }

    pub fn is_unique(&self) -> bool {
        self.starts.is_empty()
    }

    /// Where the rows of each key start, and the end of the last ones. If all keys are different, they have the numbers of their rows.
    pub fn starts(&self) -> Option<&[u32]> {
        (!self.is_unique()).then_some(&self.starts)
    }

    /// How many rows a key has on average.
    pub fn matches_per_key(&self) -> f64 {
        self.rows as f64 / self.index.keys.max(1) as f64
    }

    pub fn column(&self, number: usize) -> &StoredColumn {
        let column = self.columns.iter().find(|(other, _)| *other == number);
        &column.expect("knowing more about the columns never makes the query need others").1
    }

    /// Whether it makes a difference for the rest of the query which rows match, and not only that there are some.
    pub fn is_needed(&self) -> bool {
        !self.columns.is_empty() || !self.matches.is_empty() || !self.is_unique()
    }
}

/// Finds a place for each row, so that those with the same key are next to each other, given the number of the key for each row.
/// Returns where the rows of each key start, the place of each row, and the most rows that a key has.
fn sort<'m>(building: &Building<'_, 'm>, numbers: &List<u32>, keys: usize) -> Result<(List<'m, u32>, List<'m, u32>, usize)> {
    // Each thread counts on its own, unless that takes much more memory than the rows.
    let groups = building.groups(building.threads.min(2 * building.rows / keys).max(1));
    let rows_of = |chunks: &[(usize, &Chunk)]| chunks[0].0..chunks.last().map_or(0, |(first, chunk)| first + chunk.rows);
    let counts = groups.iter().map(|_| building.list::<u32>(keys)).collect::<Result<Vec<_>>>()?;
    building.in_parallel(building.rows, groups.iter().zip(&counts), |(chunks, counts)| {
        let counts = unsafe { counts.part(0..keys) };
        counts.fill(0);
        unsafe { numbers.read(rows_of(chunks)) }.iter().for_each(|number| counts[*number as usize] += 1);
    })?;
    let sum = |key: usize| counts.iter().map(|counts| unsafe { counts.get(key) }).sum::<u32>();
    let sums = building.each_range(keys, |_, keys| keys.fold((0, 0), |(rows, most), key| (rows + sum(key) as usize, sum(key).max(most))))?;
    let most = sums.iter().map(|(_, most)| *most).max().unwrap_or(0) as usize;
    let (before, _) = prefix_sums(&sums.iter().map(|(rows, _)| *rows).collect::<Vec<_>>());

    let starts = building.list::<u32>(keys + 1)?;
    unsafe { starts.set(keys, building.rows as u32) };
    building.each_range(keys, |part, keys| {
        let mut next = before[part] as u32;
        for key in keys {
            unsafe { starts.set(key, next) };
            // From now on, that's where the next row of this thread goes.
            for counts in &counts {
                let count = unsafe { counts.get(key) };
                unsafe { counts.set(key, next) };
                next += count;
            }
        }
    })?;
    let places = building.list::<u32>(building.rows)?;
    building.in_parallel(building.rows, groups.iter().zip(&counts), |(chunks, next)| {
        let next = unsafe { next.part(0..keys) };
        let (numbers, places) = unsafe { (numbers.read(rows_of(chunks)), places.part(rows_of(chunks))) };
        for (number, place) in numbers.iter().zip(places) {
            *place = next[*number as usize];
            next[*number as usize] += 1;
        }
    })?;
    Ok((starts, places, most))
}

/// Puts the values of all chunks together, in their new places if there are any.
#[allow(clippy::type_complexity)]
fn gather<'m>(building: &Building<'_, 'm>, places: Option<&List<u32>>) -> Result<(Vec<(Kept, StoredColumn)>, Vec<Reservation<'m>>)> {
    let Some((_, first)) = building.chunks.first() else { return Ok((vec![], vec![])) };
    let rows = building.rows;
    let (mut columns, mut reservations) = (vec![], vec![]);
    let kept: Vec<Kept> = first.columns.iter().map(|column| column.kept).collect();
    let new = kept.iter().enumerate().map(|(number, kept)| {
        let has_nulls = building.chunks.iter().any(|(_, chunk)| chunk.columns[number].present.contains(&0));
        let present = has_nulls.then(|| building.list::<u8>(rows)).transpose()?;
        Ok((building.list::<u8>(size_of_values(rows, kept.stored()))?, present))
    });
    let new: Vec<(List<u8>, Option<List<u8>>)> = new.collect::<Result<_>>()?;
    let bounds = building.each_chunk(|first, chunk| {
        let places = places.map(|places| unsafe { places.read(first..first + chunk.rows) });
        let bounds = chunk.columns.iter().zip(&new).map(|(column, (values, present))| {
            let ty = column.kept.stored();
            match ty {
                ColumnType::Int32 => scatter::<4>(&column.values, first, places, values),
                ColumnType::Int64 => scatter::<8>(&column.values, first, places, values),
                ColumnType::Text => scatter::<16>(&column.values, first, places, values),
            }
            if let Some(present) = present {
                let all: Vec<u8>;
                let own = if column.present.is_empty() {
                    all = vec![1; chunk.rows];
                    &all
                } else {
                    &column.present
                };
                scatter::<1>(own, first, places, present);
            }
            range(column)
        });
        bounds.collect::<Vec<Option<(i64, i64)>>>()
    })?;
    for (number, (kept, (values, present))) in kept.into_iter().zip(new).enumerate() {
        let size = values.len();
        unsafe { values.part(rows * kept.stored().width()..size) }.fill(0);
        let (values, reservation) = unsafe { values.finish() };
        reservations.push(reservation);
        let valid = present.map(|present| {
            let bits = building.defaults::<u8>(rows.div_ceil(64) * 8)?;
            building.each_range(rows.div_ceil(8), |_, bytes| {
                let present = unsafe { present.read(bytes.start * 8..(bytes.end * 8).min(rows)) };
                for (bits, present) in unsafe { bits.part(bytes) }.iter_mut().zip(present.chunks(8)) {
                    *bits = present.iter().rev().fold(0, |bits, present| bits << 1 | present);
                }
            })?;
            Ok::<_, crate::Error>(unsafe { bits.finish() })
        });
        let (valid, reservation) = valid.transpose()?.unzip();
        reservations.extend(reservation);
        let ranges = bounds.iter().filter_map(|bounds| bounds[number]);
        // Without any values, all bounds are right.
        let (min, max) = ranges.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))).unwrap_or((0, 0));
        columns.push((kept, StoredColumn { values, bounds: Bounds { min, max, nullable: valid.is_some() }, valid }));
    }
    Ok((columns, reservations))
}

/// The smallest and largest value, or `None` if there are only nulls.
fn range(Values { kept, values, present }: &Values) -> Option<(i64, i64)> {
    let ty = match kept {
        Kept::Match(_) => return Some((Bounds::ANY.min, Bounds::ANY.max)),
        Kept::Column(_, Type::Text) => return Some(Column::widest(Type::Text)),
        Kept::Column(_, ty) => ty,
    };
    fn reduce(numbers: impl Iterator<Item = i64>) -> Option<(i64, i64)> {
        numbers.fold(None, |range: Option<(i64, i64)>, number| {
            let (min, max) = range.unwrap_or((number, number));
            Some((min.min(number), max.max(number)))
        })
    }
    let is_present = |row: usize| present.is_empty() || present[row] == 1;
    let order = |number: i64| if ty.is_float() { float_order(number, ty.stored()) } else { number };
    match ty.stored() {
        ColumnType::Int32 => {
            let numbers = values.as_chunks::<4>().0.iter().map(|bytes| i32::from_le_bytes(*bytes));
            if present.is_empty() && !ty.is_float() {
                // With less to look at, this takes several values at once.
                return numbers.clone().next().map(|_| numbers.fold((i32::MAX, i32::MIN), |(min, max), number| (min.min(number), max.max(number)))).map(|(min, max)| (min as i64, max as i64));
            }
            reduce(numbers.enumerate().filter(|(row, _)| is_present(*row)).map(|(_, number)| order(number as i64)))
        }
        _ => {
            let numbers = values.as_chunks::<8>().0.iter().map(|bytes| i64::from_le_bytes(*bytes));
            reduce(numbers.enumerate().filter(|(row, _)| is_present(*row)).map(|(_, number)| order(number)))
        }
    }
}

/// Copies the values of some rows, starting with row `first`, to their places.
fn scatter<const WIDTH: usize>(from: &[u8], first: usize, places: Option<&[u32]>, to: &List<u8>) {
    let Some(places) = places else {
        let at = first * WIDTH;
        return unsafe { to.part(at..at + from.len()) }.copy_from_slice(from);
    };
    for (value, place) in from.as_chunks::<WIDTH>().0.iter().zip(places) {
        unsafe { to.part(*place as usize * WIDTH..(*place as usize + 1) * WIDTH) }.copy_from_slice(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::joins::{JoinOptions, KeyFilters, Tables};
    use compiler::Pipeline;

    /// Looks up more keys than fit into a batch, without a scan.
    #[test]
    fn single_keys_are_found() {
        let memory = QueryMemory::new(1 << 30);
        for width in [1, 2] {
            for (spread, tables) in [(1, Tables::Adaptive), (3, Tables::Adaptive), (1 << 40, Tables::Adaptive), (3, Tables::Hashes)] {
                let key = |i: i64| if width == 1 { vec![i * spread] } else { vec![i % 10, i * spread] };
                // Two rows for each of 10,000 keys.
                let chunks = [0..4000, 0..10_000, 4000..10_000].map(|rows| Chunk::with_keys(rows.flat_map(key).collect(), width, &memory));
                let rows = vec![Rows { chunks: chunks.into(), texts: Texts::new(&memory) }];
                let options = Options { joins: JoinOptions { tables, filters: KeyFilters::Always, ..Default::default() }, ..Default::default() };
                let shape = KeyRows { pipeline: Pipeline::default(), can_be_null: false, width, texts: vec![] };
                let table = StoredTable::new(rows, &shape, &options, &memory, &Cancel::new()).unwrap();
                assert_eq!((table.rows, table.index.keys, table.most_matches), (20_000, 10_000, 2));
                assert_eq!(table.key_range(width - 1), Some((0, 9999 * spread)));
                let keys: Vec<i64> = (5000..15_000).chain(0..5000).flat_map(key).collect();
                let (mut found, mut numbers) = (vec![], vec![]);
                let add = |key, number| {
                    found.push(key);
                    numbers.push(number);
                };
                unsafe { table.look_up(&keys, add) };
                assert_eq!(found, (0..5000).chain(10_000..15_000).collect::<Vec<_>>(), "{width} {spread} {tables:?}");
                // Which number a key has can depend on the thread that was the first one.
                numbers.sort();
                assert_eq!(numbers, (0..10_000).collect::<Vec<_>>(), "{width} {spread} {tables:?}");
            }
        }
    }
}
