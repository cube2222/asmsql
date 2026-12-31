//! A table that was stored. All threads build it together, from the rows that each of them has collected:
//!
//! 1. `index.rs` finds out which rows have the same key, and numbers the different keys.
//! 2. `places.rs` finds a place for each row, so that those with the same key are next to each other.
//! 3. The values of all columns are moved to these places.

use super::{
    Stored,
    building::{Building, List},
    deferred::match_in_round,
    ends::{self, Ends},
    find,
    index::{Found, Index},
    on_disk::Elsewhere,
    places::Places,
    store::{Carried, Kept, Rows, Values},
    texts,
    too_many_rows,
};
use crate::{
    Options, Result,
    limit::{QueryMemory, Reservation},
    schedule::Cancel,
    sink::BATCH,
    spill,
    text::Texts,
};
use compiler::{Best, Bounds, Bytes, Column, ColumnBatch, ColumnType, KeyValues, ROWS_PER_STEP, StoredOrder, TEXT_SLACK, TextEnd, TextNumbers, TextRange, Type, float_order};
use std::{collections::BTreeSet, ptr::null, sync::Arc};

pub struct StoredTable<'a> {
    /// Without the one after the last, which stands for no match. Its columns are null, and it has no matches in other tables.
    pub rows: usize,
    /// The most rows with the same key, of those that are here.
    most_matches: usize,
    /// Whether it makes a difference for the rest of the query which rows match, and not only whether there are some.
    pub is_needed: bool,
    /// See [`Places::has_ties`].
    pub has_ties: bool,
    /// See [`Building::best`]. Then whoever looks something up gets the number of a row, and not the one of a key.
    best: Option<Best>,
    /// The columns that are needed later, by their number in the table, the keys of matches in other tables, and whether links have a
    /// match.
    pub columns: Vec<(usize, StoredColumn)>,
    pub matches: Vec<(usize, StoredColumn)>,
    pub marks: Vec<(usize, StoredColumn)>,
    /// What each row has of the matching one in another table, by the number of that table. See [`Kept::Carried`].
    carried: Vec<(usize, Carried, StoredColumn)>,
    /// The tables that were made from that. Their rows have the same numbers as here.
    with: Vec<usize>,
    pub index: Index<'a>,
    /// If more of its rows are on disk, which ones these are, and the first place there. All others are here.
    pub elsewhere: Option<(Arc<Elsewhere>, usize)>,
    /// The number of each row, in the order in which they came. `None` if they are still in that order. Only if somebody [asked for that](Layout::keeps_places).
    pub places: Option<Vec<u32>>,
    /// What's known about the values at each place in the keys.
    key_values: Vec<Option<KeyValues>>,
    /// See [`Places::starts`] and [`Places::order`].
    starts: Option<Vec<u32>>,
    order: Option<Vec<i64>>,
    /// Which one of [`Layout::orders`] that is, and the ends if there's another one that's useful.
    pub order_number: usize,
    pub ends: Option<Ends<'a>>,
    /// The smallest and largest of the latter, if others are going to find the best matches for its rows.
    pub order_range: Option<(i64, i64)>,
    /// If some of these are text, the numbers of that.
    pub numbers: Option<Arc<TextNumbers>>,
    /// What keys and columns have the addresses of. Tables that were made from what its rows carry have them as well.
    texts: Arc<AllTexts<'a>>,
    /// If some rows count as the same, the number of one of them for each row.
    pub same_rows: Option<StoredColumn>,
    _reservations: Vec<Reservation<'a>>,
}

// Nothing adds texts anymore, and only that uses pointers.
unsafe impl Sync for StoredTable<'_> {}

struct AllTexts<'a>(#[allow(dead_code)] Vec<Texts<'a>>, #[allow(dead_code)] Vec<spill::Rows<'a>>);

// Nothing adds any of them anymore.
unsafe impl Send for AllTexts<'_> {}
unsafe impl Sync for AllTexts<'_> {}

/// The values of a column in all rows.
pub struct StoredColumn {
    values: Vec<u8>,
    valid: Option<Vec<u8>>,
    /// Those of a [`Column`], for all rows but the one that stands for no match. For floats, that's about their order.
    pub bounds: Bounds,
}

impl StoredColumn {
    /// A number for each row, such as whether it has been marked.
    pub fn of_numbers(numbers: &[u32], bounds: Bounds) -> Self {
        let mut values: Vec<u8> = Vec::with_capacity(size_of_values(numbers.len(), ColumnType::Int32));
        values.extend_from_slice(unsafe { std::slice::from_raw_parts(numbers.as_ptr().cast(), size_of_val(numbers)) });
        values.resize(values.capacity(), 0);
        StoredColumn::without_null(values, bounds)
    }

    /// The bytes have [as many as such a column needs](size_of_values).
    pub fn without_null(values: Vec<u8>, bounds: Bounds) -> Self {
        StoredColumn { values, valid: None, bounds }
    }

    pub fn all(&self) -> ColumnBatch {
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ref().map_or(null(), |valid| valid.as_ptr()) }
    }
}

/// How many bytes the values of a column take, with room for what kernels read after them.
pub fn size_of_values(rows: usize, ty: ColumnType) -> usize {
    rows.next_multiple_of(ROWS_PER_STEP) * ty.width() + TEXT_SLACK
}

/// How many bytes each key can have on average if they are texts.
const LONGEST_KEYS: usize = 100;

/// If there are only a few rows, others get to know all keys, to find out what they need.
fn key_values(building: &Building, key: &Layout, at: usize) -> Option<KeyValues> {
    let keys = || building.chunks.iter().flat_map(|(_, chunk)| chunk.keys.chunks_exact(key.width));
    let are_few = building.rows <= key.most_keys;
    if key.texts.contains(&at) {
        // The strings stay for as long as the table.
        let bytes = |key: &[i64]| -> Arc<[u8]> {
            let text = Bytes { first: key[at] as u64, rest: key[at + 1] as u64 };
            unsafe { text.bytes() }.into()
        };
        if !are_few {
            return None;
        }
        let (min, max) = (keys().map(bytes).min()?, keys().map(bytes).max()?);
        // Unlike numbers, they can be long.
        let len: usize = keys().map(|key| Bytes { first: key[at] as u64, rest: 0 }.len()).sum();
        let all = (len <= LONGEST_KEYS * key.most_keys).then(|| keys().map(bytes).collect::<BTreeSet<_>>().into_iter().collect());
        return Some(KeyValues::Texts { range: TextRange { from: Some(TextEnd::new(&min, true)), to: Some(TextEnd::new(&max, true)) }, all });
    }
    let (min, max) = building.key_range(at)?;
    let all = are_few.then(|| {
        let mut all: Vec<i64> = keys().map(|key| key[at]).collect();
        all.sort_unstable();
        all.dedup();
        all.into()
    });
    Some(KeyValues::Numbers { min, max, all })
}

/// How a table is stored, apart from its rows.
pub struct Layout<'k> {
    /// How many numbers a key has, and which of them start a string.
    pub width: usize,
    pub texts: &'k [usize],
    /// What each column of the chunks is, with the value for the row that stands for no match, if that's a number.
    pub columns: Vec<(Kept, u32)>,
    /// Whether some rows may have no match in this table, and still be needed.
    pub can_be_missing: bool,
    pub only_keys: bool,
    /// See [`StoredStage::orders`](compiler::StoredStage::orders).
    pub orders: &'k [StoredOrder],
    /// See [`Building::best`] and [`Building::is_sorted`].
    pub best: Option<Best>,
    pub is_sorted: bool,
    /// Whether somebody wants to know [where each row went](StoredTable::places).
    pub keeps_places: bool,
    /// With up to so many rows, another table wants to know [all keys](extension::Table::most_keys).
    pub most_keys: usize,
}

impl<'a> StoredTable<'a> {
    /// Puts together what all threads have.
    pub fn new(mut parts: Vec<Rows<'a>>, layout: &Layout, options: &Options, memory: &'a QueryMemory, cancel: &Cancel) -> Result<Self> {
        let Layout { width, only_keys, best, orders, .. } = *layout;
        let (numbers, of_numbers) = texts::number(&mut parts, options.threads, memory, cancel)?.unzip();
        let (order_number, end_number) = ends::choose(&mut parts, orders);
        // If the rows are sorted, it helps to start in the order of the table. Otherwise, a chunk can have rows of several morsels, and the order makes no difference.
        let mut chunks: Vec<_> = parts.iter().flat_map(|part| &part.chunks).collect();
        chunks.sort_by_key(|chunk| chunk.morsel);
        let mut building = Building::new(chunks.iter().copied(), options.threads, memory, cancel);
        let chunks = chunks.iter().copied().chain(parts.iter().flat_map(|part| &part.without_key));
        let all = Building::new(chunks, options.threads, memory, cancel);
        (building.without_key, building.only_keys, building.always_sorts, building.best) = (all.rows - building.rows, only_keys, options.joins.always_sorts, best);
        (building.most_for_thread, building.is_sorted) = (options.joins.most_for_thread, layout.is_sorted);
        let of_chunks = building.chunks.iter().filter(|_| layout.is_sorted && best.is_none()).filter_map(|(_, chunk)| Some((*chunk.order.iter().min()?, *chunk.order.iter().max()?)));
        let order_range = of_chunks.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)));
        if all.rows >= u32::MAX as usize {
            return Err(too_many_rows());
        }
        // Each number, and for a text its address as well.
        let listed = if building.rows <= layout.most_keys { memory.reserve(building.rows * width * size_of::<i64>())? } else { memory.reserve(0)? };
        let key_values = (0..width).map(|at| key_values(&building, layout, at)).collect();
        let (index, Places { of_rows, starts, most_matches, order, has_ties }) = Index::new(&building, width, layout.texts, &options.joins)?;
        let of_ends = starts.as_ref().zip(order.as_ref()).zip(end_number.filter(|_| building.rows > 0));
        let ends = of_ends.map(|((starts, order), end)| Ends::new(&building, of_rows.as_ref(), starts, order, orders, (order_number, end))).transpose()?;
        let (columns, mut reservations) = gather(&all, of_rows.as_ref(), layout)?;
        let places = of_rows.as_ref().filter(|_| layout.keeps_places).map(|places| unsafe { places.read(0..places.len()) }.to_vec());
        reservations.extend(of_numbers);
        reservations.push(listed);
        let starts = starts.map(|starts| {
            let (starts, reservation) = unsafe { starts.finish() };
            reservations.push(reservation);
            starts
        });
        let order = order.map(|order| {
            let (order, reservation) = unsafe { order.finish() };
            reservations.push(reservation);
            order
        });
        let (mut own, mut matches, mut marks, mut carried) = (vec![], vec![], vec![], vec![]);
        for (kept, values) in columns {
            match kept {
                Kept::Column(number, _) => own.push((number, values)),
                Kept::Match(other) => matches.push((other, values)),
                Kept::Mark(link) => marks.push((link, values)),
                Kept::Carried(table, what) => carried.push((table, what, values)),
            }
        }
        let rows = if only_keys { index.keys } else { all.rows };
        let is_needed = !only_keys && (!own.is_empty() || !matches.is_empty() || !marks.is_empty() || !carried.is_empty() || starts.is_some());
        let texts = parts.into_iter().map(|part| part.texts).collect();
        let most_matches = if best.is_some() { 1 } else { most_matches };
        Ok(StoredTable { rows, most_matches, has_ties, best, is_needed, columns: own, matches, marks, carried, with: vec![], index, elsewhere: None, places, key_values, starts, order, order_number, order_range, numbers, ends, texts: Arc::new(AllTexts(texts, vec![])), same_rows: None, _reservations: reservations })
    }

    /// The most rows with the same key, wherever they are. That can also be a bit too much.
    pub fn most_matches(&self) -> usize {
        self.elsewhere.as_ref().map_or(self.most_matches, |(elsewhere, _)| elsewhere.known.most_matches.max(self.most_matches))
    }

    /// Rows that keys and columns have the addresses of.
    pub fn keep_rows(&mut self, rows: Vec<spill::Rows<'a>>) {
        Arc::get_mut(&mut self.texts).expect("nobody else has them yet").1 = rows;
    }

    /// Its other rows are on disk, in all places from this one on.
    pub fn has_more(&mut self, elsewhere: Arc<Elsewhere>, first: usize) {
        for (at, known) in self.key_values.iter_mut().enumerate() {
            let (min, max) = elsewhere.known.keys[at];
            // For texts, it isn't known.
            *known = known.take().filter(|known| matches!(known, KeyValues::Numbers { .. })).map(|_| KeyValues::Numbers { min, max, all: None });
        }
        self.elsewhere = Some((elsewhere, first));
    }

    /// What its rows carry becomes tables of their own again, where each row has the same number as here. Nobody can look up their rows, but it's still known which keys they had.
    pub fn split_carried(&mut self, Carrying { tables, matches: between, .. }: &Carrying, memory: &'a QueryMemory) -> Result<Vec<(usize, StoredTable<'a>)>> {
        // The one that stands for no match has none there, either. That's also what others have that had no match.
        let same_number = |present: Option<StoredColumn>| {
            let is_present = |row: u32| present.as_ref().is_none_or(|present| unsafe { *present.values.as_ptr().cast::<u32>().add(row as usize) } == 1);
            let rows = self.rows as u32;
            let numbers: Vec<u32> = (0..rows).map(|row| if is_present(row) { row } else { rows }).chain([rows]).collect();
            StoredColumn::of_numbers(&numbers, Bounds::new(0, rows as i64))
        };
        let mut carried = vec![];
        let mut has_match = None;
        let all: Vec<_> = self.carried.extract_if(.., |(other, ..)| tables.iter().any(|(table, _)| table == other)).collect();
        let mut of_tables: Vec<Vec<(Carried, StoredColumn)>> = tables.iter().map(|_| vec![]).collect();
        for (other, what, values) in all {
            of_tables[tables.iter().position(|(table, _)| *table == other).expect("it's one of these")].push((what, values));
        }
        for ((table, elsewhere), of_table) in tables.iter().zip(of_tables) {
            let (mut columns, mut matches, mut marks) = (vec![], vec![], vec![]);
            let mut are_there: Vec<(usize, StoredColumn)> = vec![];
            for (what, values) in of_table {
                match what {
                    Carried::Column(number, _) => columns.push((number, values)),
                    Carried::Match(other) => matches.push((other, values)),
                    Carried::Mark(link) => marks.push((link, values)),
                    Carried::HasRow => has_match = Some(values),
                    Carried::HasMatch(other) => are_there.push((other, values)),
                }
            }
            for (_, to) in between.iter().filter(|(from, _)| from == table) {
                let present = are_there.iter().position(|(other, _)| other == to).map(|at| are_there.swap_remove(at).1);
                matches.push((*to, same_number(present)));
            }
            carried.push((*table, StoredTable {
                rows: self.rows, most_matches: 1, is_needed: true, has_ties: false, best: None, columns, matches, marks, carried: vec![], with: vec![], index: Index::nothing(),
                key_values: vec![None; elsewhere.known.keys.len()], elsewhere: Some((elsewhere.clone(), 0)), places: None,
                starts: None, order: None, order_number: 0, ends: None, order_range: None, numbers: None, texts: self.texts.clone(), same_rows: None, _reservations: vec![],
            }));
        }
        let numbers = same_number(has_match);
        self.matches.push((tables[0].0, numbers));
        self._reservations.push(memory.reserve((1 + between.len()) * size_of_values(self.rows + 1, ColumnType::Int32))?);
        self.with.extend(tables.iter().map(|(table, _)| *table));
        Ok(carried)
    }

    /// Calls `found` with the number of each key that some rows have, and the number of the same key in this table. It's for keys that
    /// aren't from a scan, such as those of a sample. If a key could be on disk, that counts as well.
    ///
    /// # Safety
    /// The strings of the keys have to be there.
    pub unsafe fn look_up(&self, keys: &[i64], mut found: impl FnMut(usize, u32)) {
        let (mut batch, width) = (Found::default(), self.key_values.len());
        // Some kernels overwrite what comes after the keys.
        let mut own: Vec<i64> = Vec::with_capacity(BATCH * width + ROWS_PER_STEP);
        for (number, keys) in keys.chunks(BATCH * width).enumerate() {
            own.clear();
            own.extend_from_slice(keys);
            let count = unsafe { self.find(&own, keys.len() / width, &mut batch) };
            batch.keys[..count].iter().for_each(|key| found(number * BATCH + *key as usize, batch.matches[*key as usize]));
            batch.possible.iter().for_each(|(key, round)| found(number * BATCH + *key as usize, match_in_round(*round)));
        }
    }

    /// Looks up the first keys, but not more than a batch. Returns how many of them were found. Those that could be on disk are in [`Found::possible`].
    ///
    /// # Safety
    /// The strings of the keys have to be there.
    pub unsafe fn find(&self, keys: &[i64], count: usize, found: &mut Found) -> usize {
        let kept = unsafe { self.index.find(keys, count, found) };
        let Found { keys: found, other_hashes, possible, .. } = found;
        possible.clear();
        if let Some((elsewhere, first)) = &self.elsewhere {
            let width = keys.len() / count.max(1);
            unsafe { elsewhere.find_possible(*first, &keys[..count * width], &found[..kept], other_hashes, possible) };
        }
        kept
    }

    /// What's known about the values at a place in the keys, where either a number or a string starts.
    pub fn key_values(&self, at: usize) -> Option<KeyValues> {
        self.key_values[at].clone()
    }

    /// Adds whether a link has a match, for each row.
    pub fn add_marks(&mut self, link: usize, marks: StoredColumn, reservation: Reservation<'a>) {
        self.marks.push((link, marks));
        self._reservations.push(reservation);
    }

    /// Adds which rows count as the same, one of them for each row.
    pub fn add_same_rows(&mut self, rows: StoredColumn, reservation: Reservation<'a>) {
        self.same_rows = Some(rows);
        self._reservations.push(reservation);
    }

    /// See [`Places::starts`]. `None` as well if lookups find a row instead of a key.
    pub fn starts(&self) -> Option<&[u32]> {
        self.starts.as_deref().filter(|_| self.best.is_none())
    }

    /// If the rows with the same key are sorted, where those of each key start, and what they are sorted by, by the number of the row. After them come a few more numbers, see
    /// [`SLACK`](super::pyramid::SLACK).
    pub fn sorted(&self) -> Option<(&[u32], &[i64])> {
        self.starts.as_deref().zip(self.order.as_deref())
    }

    /// How many of its rows can be found, because they have a key.
    pub fn found_rows(&self) -> usize {
        self.starts.as_ref().map_or(self.rows, |starts| starts[starts.len() - 3] as usize)
    }

    /// In place of the number of a key if there's no match.
    pub fn no_match(&self) -> u32 {
        self.starts().map_or(self.rows, |starts| starts.len() - 2) as u32
    }

    /// How many rows a key has on average.
    pub fn matches_per_key(&self) -> f64 {
        if self.best.is_some() { 1.0 } else { self.rows as f64 / self.index.keys.max(1) as f64 }
    }

    pub fn column(&self, number: usize) -> &StoredColumn {
        let column = self.columns.iter().find(|(other, _)| *other == number);
        &column.expect("the last stage only needs columns that are stored").1
    }
}

/// What rows carry of the ones that they match in a table which isn't in memory for long. That includes tables whose rows have the same numbers there, because they are from the
/// time when that table was stored itself.
#[derive(Clone)]
pub struct Carrying {
    /// That table comes first. All of them with what's known about them.
    tables: Vec<(usize, Arc<Elsewhere>)>,
    /// Which one has the matches in which other one.
    matches: Vec<(usize, usize)>,
    pub kept: Vec<Kept>,
    /// Whether several matches are an error.
    pub is_single: bool,
}

impl Carrying {
    /// The table that has the matches.
    pub fn table(&self) -> usize {
        self.tables[0].0
    }

    /// `ty` is the type of a column, given the number of its table. `can_be_missing` says of which tables some rows can have none.
    pub fn new(table: usize, stored: &Stored, ty: impl Fn(usize, usize) -> Type, can_be_missing: impl Fn(usize) -> bool, is_single: bool) -> Self {
        let all: Vec<usize> = [table].into_iter().chain(find(stored, table).with.iter().copied()).collect();
        let mut carrying = Carrying { tables: vec![], matches: vec![], kept: vec![], is_single };
        for table in &all {
            let StoredTable { columns, matches, marks, elsewhere, .. } = find(stored, *table);
            carrying.tables.push((*table, elsewhere.as_ref().expect("it isn't in memory for long").0.clone()));
            let (same, others): (Vec<usize>, Vec<usize>) = matches.iter().map(|(other, _)| *other).partition(|other| all.contains(other));
            let has_row = (*table == all[0] && can_be_missing(*table)).then_some(Carried::HasRow);
            let has_match: Vec<Carried> = same.iter().filter(|other| can_be_missing(**other)).map(|other| Carried::HasMatch(*other)).collect();
            carrying.matches.extend(same.into_iter().map(|other| (*table, other)));
            let columns = columns.iter().map(|(number, _)| Carried::Column(*number, ty(*table, *number)));
            let what = columns.chain(others.into_iter().map(Carried::Match)).chain(marks.iter().map(|(link, _)| Carried::Mark(*link))).chain(has_row).chain(has_match);
            carrying.kept.extend(what.map(|what| Kept::Carried(*table, what)));
        }
        carrying
    }

    /// The values of everything that's carried, as they are now. Some of them are made for that.
    pub fn values(&self, stored: &Stored) -> (Vec<ColumnBatch>, Vec<Vec<u32>>) {
        let mut made = vec![];
        let number_of = |all: &[(usize, StoredColumn)], number: usize| all.iter().position(|(other, _)| *other == number).expect("each part has the same columns");
        let value = |kept: &Kept| {
            let Kept::Carried(table, what) = *kept else { unreachable!("it's from another table") };
            let of = find(stored, table);
            let StoredTable { columns, matches, marks, .. } = of;
            let is_there: Option<Vec<u32>> = match what {
                Carried::HasRow => Some((0..=of.rows).map(|row| (row < of.rows) as u32).collect()),
                Carried::HasMatch(other) => {
                    let (numbers, none) = (matches[number_of(matches, other)].1.all().values.cast::<u32>(), find(stored, other).no_match());
                    Some((0..=of.rows).map(|row| unsafe { *numbers.add(row) != none } as u32).collect())
                }
                _ => None,
            };
            if let Some(mut is_there) = is_there {
                // Whoever picks some of them can read a few more.
                is_there.resize(is_there.len() + ROWS_PER_STEP, 0);
                made.push(is_there);
                return ColumnBatch { values: made[made.len() - 1].as_ptr().cast(), valid: null() };
            }
            let (all, number) = match what {
                Carried::Column(number, _) => (columns, number),
                Carried::Match(number) => (matches, number),
                Carried::Mark(number) => (marks, number),
                Carried::HasRow | Carried::HasMatch(_) => unreachable!("these were made"),
            };
            all[number_of(all, number)].1.all()
        };
        let values = self.kept.iter().map(value).collect();
        (values, made)
    }
}

/// Puts the values of all chunks together, in their new places if there are any. Rows without a key stay where they are.
#[allow(clippy::type_complexity)]
fn gather<'m>(building: &Building<'_, 'm>, places: Option<&List<u32>>, layout: &Layout) -> Result<(Vec<(Kept, StoredColumn)>, Vec<Reservation<'m>>)> {
    let rows = building.rows;
    let (mut columns, mut reservations) = (vec![], vec![]);
    let new = layout.columns.iter().enumerate().map(|(number, (kept, _))| {
        let has_nulls = building.chunks.iter().any(|(_, chunk)| chunk.columns[number].present.contains(&0));
        let present = (has_nulls || layout.can_be_missing).then(|| building.list::<u8>(rows)).transpose()?;
        Ok((building.list::<u8>(size_of_values(rows + 1, kept.stored()))?, present, has_nulls))
    });
    let new: Vec<(List<u8>, Option<List<u8>>, bool)> = new.collect::<Result<_>>()?;
    let bounds = building.each_chunk(|first, chunk| {
        let places = places.filter(|places| first < places.len()).map(|places| unsafe { places.read(first..first + chunk.rows) });
        let bounds = chunk.columns.iter().zip(&new).map(|(column, (values, present, _))| {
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
    for (number, ((kept, without_match), (values, present, has_nulls))) in layout.columns.iter().zip(new).enumerate() {
        let (width, size) = (kept.stored().width(), values.len());
        let last = unsafe { values.part(rows * width..size) };
        last.fill(0);
        last[..4].copy_from_slice(&without_match.to_le_bytes());
        let (values, reservation) = unsafe { values.finish() };
        reservations.push(reservation);
        let valid = present.map(|present| {
            // The one after the last row stays 0.
            let bits = building.defaults::<u8>((rows + 1).div_ceil(64) * 8)?;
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
        columns.push((*kept, StoredColumn { values, bounds: Bounds { min, max, nullable: has_nulls }, valid }));
    }
    Ok((columns, reservations))
}

/// The smallest and largest value, or `None` if there are only nulls.
pub fn range(Values { kept, values, present }: &Values) -> Option<(i64, i64)> {
    let ty = match kept {
        Kept::Match(_) | Kept::Mark(_) | Kept::Carried(_, Carried::Match(_) | Carried::Mark(_) | Carried::HasRow | Carried::HasMatch(_)) => return Some((Bounds::ANY.min, Bounds::ANY.max)),
        Kept::Column(_, ty) | Kept::Carried(_, Carried::Column(_, ty)) if ty.is_text() => return Some(Column::widest(*ty)),
        Kept::Column(_, ty) | Kept::Carried(_, Carried::Column(_, ty)) => ty,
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
    use crate::joins::{JoinOptions, store::Chunk, KeyFilters, Tables};

    /// Looks up more keys than fit into a batch, without a scan.
    #[test]
    fn single_keys_are_found() {
        let memory = QueryMemory::new(1 << 30);
        for width in [1, 2] {
            for (spread, tables) in [(1, Tables::Adaptive), (3, Tables::Adaptive), (1 << 40, Tables::Adaptive), (3, Tables::Hashes)] {
                let key = |i: i64| if width == 1 { vec![i * spread] } else { vec![i % 10, i * spread] };
                // Two rows for each of 10,000 keys, and each chunk has some of the keys.
                let chunk = |number: i64| Chunk::with_keys((0..2000).flat_map(|row| key(number * 1000 + row / 2)).collect(), width, &memory).unwrap();
                let rows = vec![Rows { chunks: (0..10).map(chunk).collect(), without_key: vec![], texts: Texts::new(&memory) }];
                let options = Options { joins: JoinOptions { tables, filters: KeyFilters::Always, ..Default::default() }, threads: 4, ..Default::default() };
                let layout = Layout { width, texts: &[], columns: vec![], can_be_missing: false, only_keys: false, orders: &[], best: None, is_sorted: false, keeps_places: false, most_keys: extension::FEW_KEYS };
                let table = StoredTable::new(rows, &layout, &options, &memory, &Cancel::new()).unwrap();
                assert_eq!((table.rows, table.index.keys, table.most_matches), (20_000, 10_000, 2));
                assert!(matches!(table.key_values(width - 1), Some(KeyValues::Numbers { min: 0, max, all: None }) if max == 9999 * spread));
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
