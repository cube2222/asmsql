//! Tables in memory, for testing and for measuring queries without IO and decoding.

use crate::{
    Column, Result, Schema, Type,
    batch::{Columns, TextKernels},
    schedule::Stop,
    sink::{BATCH, Sink},
};
use compiler::{ColumnBatch, ColumnType, ROWS_PER_STEP, TEXT_SLACK, Text, float_order};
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

    /// The values from a row on.
    fn from(&self, start: usize) -> ColumnBatch {
        ColumnBatch {
            values: self.values[start * self.ty.stored().width()..].as_ptr(),
            valid: self.valid.as_ref().map_or(null(), |valid| valid[start / 8..].as_ptr()),
        }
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
        Schema { rows: self.rows, columns, unsupported: vec![] }
    }

    /// Leaves out the last ones if fewer rows are enough.
    pub(crate) fn morsels(&self, enough: Option<usize>) -> impl Iterator<Item = Range<usize>> {
        let rows = self.rows.min(enough.unwrap_or(usize::MAX));
        (0..rows).step_by(MORSEL).map(move |start| start..rows.min(start + MORSEL))
    }

    pub(crate) fn run(&self, morsel: Range<usize>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let mut batch = MemoryBatch { table: self, start: 0, rows: 0, functions: columns, results: columns.columns.iter().map(|_| vec![]).collect(), done: vec![None; columns.columns.len()] };
        let number = morsel.start / MORSEL;
        sink.start_morsel(number);
        for start in morsel.clone().step_by(BATCH) {
            if stop.is_stopped() || !stop.needs(number) {
                break;
            }
            let rows = BATCH.min(morsel.end - start);
            (batch.start, batch.rows) = (start, rows);
            unsafe { sink.batch(&mut batch, rows)? };
        }
        sink.end_morsel();
        Ok(())
    }
}

struct MemoryBatch<'a> {
    table: &'a MemoryTable,
    start: usize,
    rows: usize,
    functions: &'a TextKernels<'a>,
    /// Results of functions, by column, and what they are about: a batch, and how many of its rows. Later calls are only for
    /// fewer of them, so if there are as many, they are the same.
    results: Vec<Vec<u8>>,
    done: Vec<Option<(usize, usize)>>,
}

impl MemoryBatch<'_> {
    fn stored(&self, column: usize) -> ColumnBatch {
        self.table.columns[self.functions.columns[column].number].from(self.start)
    }

    /// Calculates a function of these strings, or of what another function makes of them.
    fn calculate(&mut self, column: usize, texts: *const Text, count: usize) -> *const u8 {
        let Some(function) = self.functions.get(column) else { return texts.cast() };
        // Several functions can need the same one first.
        if self.done[column] != Some((self.start, count)) {
            let texts = self.functions.columns[column].of.map_or(texts, |of| self.calculate(of, texts, count).cast());
            let results = &mut self.results[column];
            results.resize((BATCH + ROWS_PER_STEP) * ColumnType::Text.width(), 0);
            unsafe { function(texts, count, results.as_mut_ptr()) };
            self.done[column] = Some((self.start, count));
        }
        self.results[column].as_ptr()
    }
}

impl Columns for MemoryBatch<'_> {
    fn all(&mut self, column: usize) -> ColumnBatch {
        let stored = self.stored(column);
        ColumnBatch { values: self.calculate(column, stored.values.cast(), self.rows), ..stored }
    }

    fn some(&mut self, column: usize, rows: &[u32], _: bool) -> Option<ColumnBatch> {
        let stored = self.stored(column);
        self.functions.columns[column].function.as_ref()?;
        if !stored.valid.is_null() {
            return None;
        }
        let texts = unsafe { from_raw_parts(stored.values.cast::<Text>(), self.rows) };
        let mut texts: Vec<Text> = rows.iter().map(|row| texts[*row as usize]).collect();
        // Functions can read some more.
        texts.reserve(TEXT_SLACK / size_of::<Text>());
        Some(ColumnBatch { values: self.calculate(column, texts.as_ptr(), rows.len()), valid: null() })
    }
}
