//! Tables in memory, for testing and for measuring queries without IO and decoding.

use crate::{
    Column, Result, Schema, Type,
    batch::{Columns, Results, TextKernels},
    sample,
    schedule::Stop,
    sink::{BATCH, Sink},
};
use compiler::{ColumnBatch, ROWS_PER_STEP, TEXT_SLACK, Text, float_order};
use std::{ops::Range, ptr::null, slice::from_raw_parts, sync::Arc};

const MORSEL: usize = 128 * 1024;

#[derive(Clone)]
pub struct MemoryColumn {
    ty: Type,
    rows: usize,
    /// With room to read up to the next multiple of `ROWS_PER_STEP`, and [`TEXT_SLACK`] bytes after the last row.
    values: Vec<u8>,
    /// A bit for each row, set if it isn't null, or `None` if none are. Has whole groups of 64.
    valid: Option<Vec<u8>>,
    /// The smallest and largest value, or the order of floats.
    min: i64,
    max: i64,
    /// What the values point to, if they are strings.
    _texts: Arc<Vec<u8>>,
}

impl MemoryColumn {
    fn new(ty: Type, rows: usize, bytes: impl Iterator<Item = u8>, present: impl Iterator<Item = i64>) -> Self {
        let size = rows.next_multiple_of(ROWS_PER_STEP) * ty.stored().width() + TEXT_SLACK;
        let mut values = Vec::with_capacity(size);
        values.extend(bytes);
        values.resize(size, 0);
        let range = |(min, max): (i64, i64), v: i64| (min.min(v), max.max(v));
        let present = present.map(|v| if ty.is_float() { float_order(v, ty.stored()) } else { v });
        let (min, max) = present.fold((i64::MAX, i64::MIN), range);
        // Without any values, all bounds are right.
        let (min, max) = if min > max { (0, 0) } else { (min, max) };
        MemoryColumn { ty, rows, values, valid: None, min, max, _texts: Arc::default() }
    }

    pub fn int32(values: &[i32]) -> Self {
        let numbers = values.iter().map(|v| *v as i64);
        Self::new(Type::Int32, values.len(), values.iter().flat_map(|v| v.to_le_bytes()), numbers)
    }

    pub fn int64(values: &[i64]) -> Self {
        Self::new(Type::Int64, values.len(), values.iter().flat_map(|v| v.to_le_bytes()), values.iter().copied())
    }

    /// A column of any type but text. Its values are what is stored for them, see [`Type`].
    pub fn typed(ty: Type, values: &[i64]) -> Self {
        let bytes = values.iter().flat_map(|v| v.to_le_bytes().into_iter().take(ty.stored().width()));
        Self::new(ty, values.len(), bytes, values.iter().copied())
    }

    pub fn nullable(ty: Type, values: &[Option<i64>]) -> Self {
        let bytes = values.iter().flat_map(|v| v.unwrap_or(0).to_le_bytes().into_iter().take(ty.stored().width()));
        let mut column = Self::new(ty, values.len(), bytes, values.iter().copied().flatten());
        column.set_valid(values.iter().map(|v| v.is_some()));
        column
    }

    pub fn text<T: AsRef<[u8]>>(values: &[Option<T>]) -> Self {
        let mut bytes = Vec::with_capacity(values.iter().flatten().map(|text| text.as_ref().len()).sum::<usize>() + TEXT_SLACK);
        values.iter().flatten().for_each(|text| bytes.extend_from_slice(text.as_ref()));
        bytes.resize(bytes.len() + TEXT_SLACK, 0);
        let mut at = 0;
        let mut view = |text: &Option<T>| {
            let start = at;
            at += text.as_ref().map_or(0, |text| text.as_ref().len());
            Text::new(&bytes[start..at])
        };
        let views: Vec<Text> = values.iter().map(&mut view).collect();
        let numbers = views.iter().flat_map(|text| [text.first, text.rest]).flat_map(u64::to_le_bytes);
        let mut column = Self::new(Type::Text, values.len(), numbers, std::iter::empty());
        (column.min, column.max) = Column::widest(Type::Text);
        column.set_valid(values.iter().map(|v| v.is_some()));
        column._texts = Arc::new(bytes);
        column
    }

    fn set_valid(&mut self, valid: impl Iterator<Item = bool>) {
        let (mut bits, mut has_nulls) = (vec![0; self.rows.div_ceil(64) * 8], false);
        for (i, is_valid) in valid.enumerate() {
            bits[i / 8] |= (is_valid as u8) << (i % 8);
            has_nulls |= !is_valid;
        }
        self.valid = has_nulls.then_some(bits);
    }

    fn all(&self) -> StoredValues {
        let values = ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ref().map_or(null(), |valid| valid.as_ptr()) };
        StoredValues { values, width: self.ty.stored().width() }
    }
}

/// The values of a column in all rows of a table, which are next to each other.
#[derive(Clone, Copy)]
pub struct StoredValues {
    pub values: ColumnBatch,
    /// The size of each one in bytes.
    pub width: usize,
}

// Nobody changes what the pointers are to.
unsafe impl Send for StoredValues {}
unsafe impl Sync for StoredValues {}

impl StoredValues {
    /// Those from a row on, which has to be the first one of a batch.
    fn from(self, start: usize) -> ColumnBatch {
        let ColumnBatch { values, valid } = self.values;
        ColumnBatch { values: values.wrapping_add(start * self.width), valid: if valid.is_null() { valid } else { valid.wrapping_add(start / 8) } }
    }
}

pub struct MemoryTable {
    names: Vec<String>,
    columns: Vec<MemoryColumn>,
    rows: usize,
}

impl MemoryTable {
    pub fn new(columns: Vec<(String, MemoryColumn)>) -> Self {
        let rows = columns.first().map_or(0, |(_, c)| c.rows);
        assert!(columns.iter().all(|(_, c)| c.rows == rows), "all columns have the same length");
        let (names, columns) = columns.into_iter().unzip();
        MemoryTable { names, columns, rows }
    }

    pub fn schema(&self) -> Schema {
        let column = |(name, c): (&String, &MemoryColumn)| {
            Column { name: name.clone(), ty: c.ty, nullable: c.valid.is_some(), min: c.min, max: c.max }
        };
        let columns = self.names.iter().zip(&self.columns).map(column).collect();
        Schema { most_rows: self.rows, estimated_rows: self.rows, columns, unsupported: vec![] }
    }

    /// Leaves out the last ones if fewer rows are enough.
    pub(crate) fn morsels(&self, enough: Option<usize>) -> impl Iterator<Item = Range<usize>> {
        morsels(self.rows.min(enough.unwrap_or(usize::MAX)))
    }

    /// Some rows from many places.
    pub(crate) fn sample(&self) -> impl Iterator<Item = Range<usize>> {
        let words = (self.rows / sample::PLACES).max(sample::ROWS) / sample::WORD;
        // Patterns in the data often repeat after a power of two, so an odd number is better.
        let words = if words * sample::WORD > 2 * sample::ROWS { words - (words + 1) % 2 } else { words };
        (0..self.rows).step_by(words * sample::WORD).take(sample::PLACES).map(|start| start..self.rows.min(start + sample::ROWS))
    }

    pub(crate) fn run(&self, morsel: Range<usize>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let stored: Vec<StoredValues> = self.columns.iter().map(|column| column.all()).collect();
        run(&stored, morsel, columns, sink, stop)
    }
}

/// The parts of a table with this many rows that threads work on.
pub fn morsels(rows: usize) -> impl Iterator<Item = Range<usize>> {
    (0..rows).step_by(MORSEL).map(move |start| start..rows.min(start + MORSEL))
}

/// Passes on some rows of a table, given all of its columns by their number.
pub fn run(stored: &[StoredValues], morsel: Range<usize>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
    let mut batch = MemoryBatch { stored, start: 0, rows: 0, functions: columns, results: columns.columns.iter().map(|_| Results::default()).collect() };
    let number = morsel.start / MORSEL;
    sink.start_morsel(number);
    for start in morsel.clone().step_by(BATCH) {
        if stop.is_stopped() || !stop.needs(number) {
            break;
        }
        let rows = BATCH.min(morsel.end - start);
        (batch.start, batch.rows) = (start, rows);
        batch.results.iter_mut().for_each(Results::start_batch);
        unsafe { sink.batch(&mut batch, rows)? };
    }
    sink.end_morsel();
    Ok(())
}

struct MemoryBatch<'a> {
    stored: &'a [StoredValues],
    start: usize,
    rows: usize,
    functions: &'a TextKernels<'a>,
    /// Of functions, by column.
    results: Vec<Results>,
}

impl MemoryBatch<'_> {
    fn stored(&self, column: usize) -> ColumnBatch {
        self.stored[self.functions.columns[column].number].from(self.start)
    }

    /// Calculates a function of these strings, or of what another function makes of them.
    fn calculate(&mut self, column: usize, texts: *const Text, count: usize) -> *const u8 {
        let Some(function) = self.functions.get(column) else { return texts.cast() };
        // Several functions can need the same one first.
        if let Some(results) = self.results[column].get(count) {
            return results;
        }
        let of = &self.functions.columns[column];
        let texts = of.of.map_or(texts, |of| self.calculate(of, texts, count).cast());
        let (results, work) = self.results[column].add(count, of.ty);
        unsafe { function.run(texts, count, results, work) };
        results
    }
}

impl Columns for MemoryBatch<'_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        let stored = self.stored(column);
        Ok(ColumnBatch { values: self.calculate(column, stored.values.cast(), self.rows), ..stored })
    }

    fn some(&mut self, column: usize, rows: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        let stored = self.stored(column);
        if self.functions.columns[column].function.is_none() || !stored.valid.is_null() {
            return Ok(None);
        }
        let texts = unsafe { from_raw_parts(stored.values.cast::<Text>(), self.rows) };
        let mut texts: Vec<Text> = rows.iter().map(|row| texts[*row as usize]).collect();
        // Functions can read some more.
        texts.reserve(TEXT_SLACK / size_of::<Text>());
        Ok(Some(ColumnBatch { values: self.calculate(column, texts.as_ptr(), rows.len()), valid: null() }))
    }
}
