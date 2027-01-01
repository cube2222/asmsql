//! Groups the rows of a table by the codes of their keys, for as long as these are about the same dictionaries. See [`compiler::ByCode`].
//!
//! ```text
//! by value:  code → key → hash → a group with the same key in the table of the thread
//! by code:   code → a place in an array, and once the dictionary ends, each place with rows is one row for the usual way
//! ```

use super::{Collector, add_batch};
use crate::{
    Result,
    batch::{Batch, Columns, Filtering, Filters, Results, TableKernel, TextKernels},
    group_table::{Column, GroupBatch},
    joins,
    limit::{QueryMemory, Reservation},
    sink::{BATCH, NO_STATE},
};
use compiler::{ColumnType, GroupState, KeyWithCodes, MOST_CODES, ROWS_PER_STEP, Ways};
use extension::NumberDictionary;
use std::{
    iter::{empty, once},
    ops::Range,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

/// The code for that, which all threads share.
pub struct ByCode<'a> {
    plan: &'a compiler::ByCode,
    rows: TableKernel<'a>,
    /// For the places.
    functions: TextKernels<'a>,
    filters: Filters<'a>,
    ways: Ways<TableKernel<'a>>,
    when: joins::ByCode,
    /// Whether rows don't need any text to get to their places, apart from its codes.
    pub needs_only_numbers: bool,
    memory: &'a QueryMemory,
}

impl<'a> ByCode<'a> {
    pub fn new(plan: &'a compiler::ByCode, when: joins::ByCode, memory: &'a QueryMemory) -> Self {
        let needs_text = |column: usize| plan.rows.all.columns[column].function.is_some() || plan.rows.all.columns[column].ty == ColumnType::Text;
        let filters = Filters::new(&plan.scan, [&plan.places.aggregate, &plan.places.partition_rows], Filtering::First, memory);
        ByCode { plan, rows: TableKernel::new(&plan.rows), functions: TextKernels::new(&plan.scan.columns, memory), filters, ways: plan.places.each(TableKernel::new), when, needs_only_numbers: !plan.rows.all.reads().into_iter().any(needs_text), memory }
    }
}

static BY_CODE: AtomicUsize = AtomicUsize::new(0);

/// How many rows found their group by code so far, in all queries. For tests.
pub fn rows_by_code() -> usize {
    BY_CODE.load(Relaxed)
}

/// The most bytes that places can have, so that they stay in the cache.
const LARGEST: usize = 1 << 20;
/// After so many batches without codes, a thread only asks for them again once there are other dictionaries.
const MISSING: usize = 8;
/// About so many rows have to come for each combination of entries. In the end, one with rows takes as long as a row by value.
const ENOUGH: f64 = 1.25;

/// The groups of a thread that are at the places of their codes.
pub struct Places<'a> {
    pub shared: &'a ByCode<'a>,
    dictionaries: Vec<NumberDictionary>,
    /// Of the current batch.
    next: Vec<NumberDictionary>,
    /// How many places there are for each code of a column, one after the other, and for all of them together.
    strides: Vec<usize>,
    count: usize,
    /// How many combinations of entries there are.
    combinations: usize,
    /// Zeros where no row has been.
    places: Vec<u64>,
    /// Whether some rows are there.
    are_used: bool,
    /// How many rows there were with these dictionaries, and about how many with those before.
    rows: usize,
    rows_before: usize,
    /// How many batches had no codes, and whether it isn't worth it to ask for them, until the dictionaries end.
    missing: usize,
    is_skipped: bool,
    /// For reading the places as a table.
    batch: Batch<'a>,
    columns: Vec<Column>,
    results: Vec<Results>,
    reservation: Reservation<'a>,
}

// The addresses of entries are only used by the thread that reads them.
unsafe impl Send for Places<'_> {}

impl<'a> Places<'a> {
    pub fn new(shared: &'a ByCode<'a>) -> Self {
        Places {
            shared,
            dictionaries: vec![],
            next: vec![],
            strides: vec![],
            count: 0,
            combinations: 0,
            places: vec![],
            are_used: false,
            rows: 0,
            rows_before: 0,
            missing: 0,
            is_skipped: false,
            batch: Batch::new(&shared.filters, &shared.plan.scan.columns),
            columns: vec![],
            results: vec![],
            reservation: shared.memory.nothing(),
        }
    }

    /// Adds the rows of a batch that are left, and returns how many of them passed the filter. `None` if they should go to their groups by value.
    ///
    /// # Safety
    /// See [`Sink::batch`](crate::sink::Sink::batch).
    pub unsafe fn add(&mut self, batch: &mut Batch, columns: &mut dyn Columns, rows: usize, collector: &mut Collector<'a>, buffers: [&mut [u32]; 2]) -> Result<Option<usize>> {
        let ByCode { plan, rows: kernel, when, .. } = self.shared;
        self.rows += rows;
        if self.is_skipped {
            return Ok(None);
        }
        self.next.clear();
        for key in &plan.keys {
            let Some(dictionary) = batch.dictionary(columns, key.column)? else {
                self.missing += 1;
                self.is_skipped = self.missing == MISSING && *when == joins::ByCode::Adaptive;
                return Ok(None);
            };
            self.next.push(dictionary);
        }
        self.missing = 0;
        let [hashes, numbers] = buffers;
        if !self.go_on(rows, collector, [&mut *hashes, &mut *numbers])? {
            return Ok(None);
        }
        for key in &plan.keys {
            batch.load_codes(columns, (key.column, key.codes))?;
        }
        let size = plan.rows.all.layout.size;
        let mut strides = [0; MOST_CODES - 1];
        strides.iter_mut().zip(&self.strides[1..]).for_each(|(bytes, places)| *bytes = (places * size) as u64);
        let left = batch.left_rows().map_or(NO_STATE.left, |rows| rows.as_ptr());
        let mut state = GroupState { slots: self.places.as_mut_ptr().cast(), strides, rows: numbers.as_mut_ptr(), buffered: rows as u64, left, ..NO_STATE };
        self.are_used = true;
        unsafe { batch.run(columns, kernel, &raw mut state)? };
        BY_CODE.fetch_add(rows, Relaxed);
        Ok(Some(state.buffered as usize))
    }

    /// Whether the next rows should go to the places for their dictionaries. Then there's room for them.
    fn go_on(&mut self, rows: usize, collector: &mut Collector<'a>, buffers: [&mut [u32]; 2]) -> Result<bool> {
        let ByCode { plan, when, memory, .. } = self.shared;
        let with = |same: fn(&NumberDictionary, &NumberDictionary) -> bool| self.dictionaries.len() == self.next.len() && self.dictionaries.iter().zip(&self.next).all(|(a, b)| same(a, b));
        let (are_known, have_same_codes) = (with(|a, b| a.number == b.number), with(|a, b| a.codes == b.codes));
        if !are_known && !self.dictionaries.is_empty() {
            // The entries of those before are still there.
            self.end_dictionaries(collector, buffers)?;
            self.rows = rows;
        } else if are_known && !have_same_codes {
            self.finish(collector, buffers)?;
        }
        std::mem::swap(&mut self.dictionaries, &mut self.next);
        if !are_known || !have_same_codes {
            self.strides.clear();
            (self.count, self.combinations) = (1, 1);
            for (key, dictionary) in plan.keys.iter().zip(&self.dictionaries) {
                self.strides.push(self.count);
                self.count = self.count.saturating_mul(dictionary.codes + key.nullable as usize);
                self.combinations = self.combinations.saturating_mul(dictionary.count + key.nullable as usize);
            }
        }
        let bytes = self.count.saturating_mul(plan.rows.all.layout.size);
        if *when == joins::ByCode::Adaptive && !self.are_used {
            // The other rows with these dictionaries are probably about as many as they were for those before.
            let expected = self.rows_before as f64 / self.combinations as f64;
            self.is_skipped = bytes > LARGEST || self.rows_before > 0 && expected < ENOUGH / 2.0;
            if self.rows - rows < self.combinations && expected < ENOUGH {
                return Ok(false);
            }
        }
        if bytes > LARGEST || self.is_skipped {
            return Ok(false);
        }
        let words = bytes.div_ceil(8);
        if self.places.len() < words {
            let Ok(more) = memory.reserve((words - self.places.len()) * 8) else { return Ok(false) };
            self.reservation.join(more);
            self.places.resize(words, 0);
        }
        Ok(true)
    }

    pub fn are_used(&self) -> bool {
        self.are_used
    }

    /// About how many rows the usual groups get from the places at most.
    pub fn most_rows(&self) -> usize {
        if self.are_used { self.rows.min(self.combinations) } else { 0 }
    }

    /// Has to be called before the entries go away, or if the next rows have other ones.
    pub fn end_dictionaries(&mut self, collector: &mut Collector<'a>, buffers: [&mut [u32]; 2]) -> Result<()> {
        self.finish(collector, buffers)?;
        self.dictionaries.clear();
        if self.rows > 0 {
            self.rows_before = if self.rows_before == 0 { self.rows } else { (self.rows_before + self.rows) / 2 };
        }
        (self.rows, self.missing, self.is_skipped) = (0, 0, false);
        Ok(())
    }

    /// Adds all places with rows to the usual groups.
    fn finish(&mut self, collector: &mut Collector<'a>, buffers: [&mut [u32]; 2]) -> Result<()> {
        if !std::mem::take(&mut self.are_used) {
            return Ok(());
        }
        let ByCode { plan, functions, ways, .. } = self.shared;
        let size = plan.rows.all.layout.size;
        let [hashes, numbers] = buffers;
        self.columns.resize_with(plan.scan.columns.iter().map(|column| column.number + 1).max().unwrap_or(0), Column::default);
        self.results.resize_with(functions.columns.len(), Results::default);
        // Nulls are the first place, so that all others are next to each other, like their entries.
        let first = (self.dictionaries.len() == 1 && plan.keys[0].nullable) as usize;
        let starts = (0..first).chain((first..self.count).step_by(BATCH));
        for start in starts {
            let rows = if start < first { 1 } else { BATCH.min(self.count - start) };
            for ((key, dictionary), stride) in plan.keys.iter().zip(&self.dictionaries).zip(&self.strides) {
                if let Some(column) = self.columns.get_mut(key.number) {
                    fill(column, key, dictionary, *stride, start..start + rows);
                }
            }
            for (number, field) in &plan.states {
                if let Some(column) = self.columns.get_mut(*number) {
                    let from = unsafe { self.places.as_ptr().cast::<u8>().add(start * size + field.offset) };
                    unsafe { fill_from_fields(column, from, size, field.ty.width(), rows) };
                }
            }
            self.results.iter_mut().for_each(Results::start_batch);
            let mut columns = GroupBatch::new(functions, &self.columns, &mut self.results, rows);
            unsafe { add_batch(&mut self.batch, &mut columns, rows, &NO_STATE, once((&mut *collector, ways)), empty(), 0, [&mut *hashes, &mut *numbers])? };
        }
        self.places[..(self.count * size).div_ceil(8)].fill(0);
        Ok(())
    }
}

/// The entries of a column at some places. `stride` is how many places there are for each of its codes, one after the other.
fn fill(column: &mut Column, key: &KeyWithCodes, dictionary: &NumberDictionary, stride: usize, range: Range<usize>) {
    let (width, rows, nulls) = (key.ty.width(), range.len(), key.nullable as usize);
    let codes = dictionary.codes + nulls;
    column.values.clear();
    column.values.resize((rows + ROWS_PER_STEP) * width.div_ceil(4) / 2 + 1, 0);
    let to = column.values.as_mut_ptr().cast::<u8>();
    column.has_nulls = key.nullable;
    column.valid.clear();
    column.valid.resize(rows.div_ceil(64), if key.nullable { 0 } else { u64::MAX });
    if stride == 1 && range.end <= codes && range.start >= nulls {
        // They are next to each other. Codes without an entry have no rows.
        let first = range.start - nulls;
        let there = dictionary.count.saturating_sub(first).min(rows);
        unsafe { dictionary.entries.add(first * width).copy_to_nonoverlapping(to, there * width) };
        column.valid.fill(u64::MAX);
        return;
    }
    let (mut code, mut left) = (range.start / stride % codes, stride - range.start % stride);
    for row in 0..rows {
        if code >= nulls {
            column.valid[row / 64] |= 1 << (row % 64);
            if code - nulls < dictionary.count {
                unsafe { dictionary.entries.add((code - nulls) * width).copy_to_nonoverlapping(to.add(row * width), width) };
            }
        }
        left -= 1;
        if left == 0 {
            code = if code + 1 == codes { 0 } else { code + 1 };
            left = stride;
        }
    }
}

/// A field of these places, as numbers without a sign.
///
/// # Safety
/// `from` has to be the field of the first one, and there have to be as many.
unsafe fn fill_from_fields(column: &mut Column, mut from: *const u8, size: usize, width: usize, rows: usize) {
    column.values.clear();
    column.has_nulls = false;
    column.values.extend((0..rows).map(|_| unsafe {
        let value = if width == 4 { from.cast::<u32>().read() as u64 } else { from.cast::<u64>().read() };
        from = from.add(size);
        value
    }));
    column.values.extend([0; ROWS_PER_STEP]);
}

