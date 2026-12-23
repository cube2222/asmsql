//! Tables in memory, for testing and for measuring queries without IO and decoding.

use crate::{
    Column, ColumnType, Schema,
    program::{BATCH, Worker},
};
use compiler::{ColumnBatch, ROWS_PER_STEP};
use std::ops::Range;

const MORSEL: usize = 128 * 1024;

pub struct MemoryColumn {
    ty: ColumnType,
    rows: usize,
    /// With room to read up to the next multiple of `ROWS_PER_STEP`.
    values: Vec<u8>,
    /// A bit for each row, set if it isn't null.
    valid: Option<Vec<u8>>,
}

impl MemoryColumn {
    fn from_bytes(ty: ColumnType, rows: usize, mut values: Vec<u8>) -> Self {
        values.resize(rows.next_multiple_of(ROWS_PER_STEP) * ty.width(), 0);
        MemoryColumn { ty, rows, values, valid: None }
    }

    pub fn int32(values: &[i32]) -> Self {
        Self::from_bytes(ColumnType::Int32, values.len(), values.iter().flat_map(|v| v.to_le_bytes()).collect())
    }

    pub fn int64(values: &[i64]) -> Self {
        Self::from_bytes(ColumnType::Int64, values.len(), values.iter().flat_map(|v| v.to_le_bytes()).collect())
    }

    pub fn nullable(ty: ColumnType, values: &[Option<i64>]) -> Self {
        let bytes = values.iter().flat_map(|v| v.unwrap_or(0).to_le_bytes().into_iter().take(ty.width()));
        let mut column = Self::from_bytes(ty, values.len(), bytes.collect());
        let mut valid = vec![0; values.len().div_ceil(8)];
        values.iter().enumerate().for_each(|(i, v)| valid[i / 8] |= (v.is_some() as u8) << (i % 8));
        column.valid = Some(valid);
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
        let column = |(name, c): (&String, &MemoryColumn)| Column { name: name.clone(), ty: c.ty, nullable: c.valid.is_some() };
        Schema { columns: self.names.iter().zip(&self.columns).map(column).collect(), unsupported: vec![] }
    }

    pub(crate) fn morsels(&self) -> impl Iterator<Item = Range<usize>> {
        (0..self.rows).step_by(MORSEL).map(|start| start..self.rows.min(start + MORSEL))
    }

    pub(crate) fn run(&self, morsel: Range<usize>, worker: &mut Worker) {
        let mut batch = vec![];
        for start in morsel.clone().step_by(BATCH) {
            batch.clear();
            batch.extend(worker.program.pipeline.columns.iter().map(|c| {
                let column = &self.columns[c.number];
                ColumnBatch {
                    values: column.values[start * column.ty.width()..].as_ptr(),
                    valid: column.valid.as_ref().map_or(std::ptr::null(), |valid| valid[start / 8..].as_ptr()),
                }
            }));
            unsafe { worker.run(&mut batch, BATCH.min(morsel.end - start)) };
        }
        worker.end_morsel();
    }
}
