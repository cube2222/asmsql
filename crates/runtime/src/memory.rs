//! Tables in memory, for testing and for measuring queries without IO and decoding.

use crate::{
    Column, Result, Schema, Type,
    schedule::Stop,
    sink::{BATCH, Sink},
};
use compiler::{ColumnBatch, PipelineColumn, ROWS_PER_STEP};
use std::ops::Range;

const MORSEL: usize = 128 * 1024;

#[derive(Clone)]
pub struct MemoryColumn {
    ty: Type,
    rows: usize,
    /// With room to read up to the next multiple of `ROWS_PER_STEP`.
    values: Vec<u8>,
    /// A bit for each row, set if it isn't null, or `None` if none are. Has whole groups of 64.
    valid: Option<Vec<u8>>,
    /// The smallest and largest value.
    min: i64,
    max: i64,
}

impl MemoryColumn {
    fn new(ty: Type, rows: usize, bytes: impl Iterator<Item = u8>, present: impl Iterator<Item = i64>) -> Self {
        let mut values = Vec::with_capacity(rows.next_multiple_of(ROWS_PER_STEP) * ty.stored().width());
        values.extend(bytes);
        values.resize(rows.next_multiple_of(ROWS_PER_STEP) * ty.stored().width(), 0);
        let range = |(min, max): (i64, i64), v: i64| (min.min(v), max.max(v));
        let (min, max) = present.fold((i64::MAX, i64::MIN), range);
        // Without any values, all bounds are right.
        let (min, max) = if min > max { (0, 0) } else { (min, max) };
        MemoryColumn { ty, rows, values, valid: None, min, max }
    }

    pub fn int32(values: &[i32]) -> Self {
        let numbers = values.iter().map(|v| *v as i64);
        Self::new(Type::Int32, values.len(), values.iter().flat_map(|v| v.to_le_bytes()), numbers)
    }

    pub fn int64(values: &[i64]) -> Self {
        Self::new(Type::Int64, values.len(), values.iter().flat_map(|v| v.to_le_bytes()), values.iter().copied())
    }

    /// A column of any type. Its values are what is stored for them, see [`Type`].
    pub fn typed(ty: Type, values: &[i64]) -> Self {
        let bytes = values.iter().flat_map(|v| v.to_le_bytes().into_iter().take(ty.stored().width()));
        Self::new(ty, values.len(), bytes, values.iter().copied())
    }

    pub fn nullable(ty: Type, values: &[Option<i64>]) -> Self {
        let bytes = values.iter().flat_map(|v| v.unwrap_or(0).to_le_bytes().into_iter().take(ty.stored().width()));
        let mut column = Self::new(ty, values.len(), bytes, values.iter().copied().flatten());
        let mut valid = vec![0; values.len().div_ceil(64) * 8];
        values.iter().enumerate().for_each(|(i, v)| valid[i / 8] |= (v.is_some() as u8) << (i % 8));
        column.valid = values.contains(&None).then_some(valid);
        column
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

    pub(crate) fn run(&self, morsel: Range<usize>, columns: &[PipelineColumn], sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let mut batch = vec![];
        for start in morsel.clone().step_by(BATCH) {
            if stop.is_stopped() {
                return Ok(());
            }
            batch.clear();
            batch.extend(columns.iter().map(|c| {
                let column = &self.columns[c.number];
                ColumnBatch {
                    values: column.values[start * column.ty.stored().width()..].as_ptr(),
                    valid: column.valid.as_ref().map_or(std::ptr::null(), |valid| valid[start / 8..].as_ptr()),
                }
            }));
            unsafe { sink.batch(&mut batch, BATCH.min(morsel.end - start))? };
        }
        sink.end_morsel();
        Ok(())
    }
}
