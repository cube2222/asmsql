//! Collects the rows of a table that are left after its filters and lookups. Each thread has some of them.

use super::{Stored, find, lookup::KeyKernel};
use crate::{
    Result, Type,
    batch::{Batch, Columns},
    limit::{QueryMemory, Reservation},
    sink::{BATCH, NO_STATE, Sink},
    text::Texts,
};
use compiler::{ColumnBatch, ColumnType, JoinTable, ROWS_PER_STEP, Stage, StoredStage};
use std::slice::from_raw_parts;

/// What all threads share.
pub struct Shared<'a> {
    key: KeyKernel<'a>,
    /// What to store: the position in the scan, and for a column, its number in the table and its type. For a match in another table,
    /// that's the number of the table.
    columns: Vec<(usize, Kept)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kept {
    Column(usize, Type),
    /// The first matching row.
    Match(usize),
}

impl Kept {
    pub fn stored(self) -> ColumnType {
        if let Kept::Column(_, ty) = self { ty.stored() } else { ColumnType::Int32 }
    }
}

impl<'a> Shared<'a> {
    pub fn new(plan: &'a StoredStage, table: &JoinTable, stage: &Stage, stored: &Stored) -> Self {
        let columns = plan.columns.iter().map(|(number, position)| (*position, Kept::Column(*number, table.schema.columns[*number].ty)));
        // For the others, it's enough that there was a match.
        let matches = stage.lookups.iter().enumerate().filter(|(_, table)| find(stored, **table).is_needed());
        let matches = matches.map(|(i, table)| (plan.scan.columns.len() + i, Kept::Match(*table)));
        Shared { key: KeyKernel::new(&plan.key), columns: columns.chain(matches).collect() }
    }

    /// What is needed after all filters, by its position in the scan.
    pub fn reads(&self) -> Vec<usize> {
        self.key.reads().iter().copied().chain(self.columns.iter().map(|(position, _)| *position)).collect()
    }
}

/// Memory that grows, and counts towards the limit of the query.
pub struct Buffer<'a> {
    pub bytes: Vec<u8>,
    memory: &'a QueryMemory,
    reservation: Option<Reservation<'a>>,
}

impl<'a> Buffer<'a> {
    fn new(memory: &'a QueryMemory) -> Self {
        Buffer { bytes: vec![], memory, reservation: None }
    }

    fn add(&mut self, bytes: &[u8]) -> Result<()> {
        let len = self.bytes.len() + bytes.len();
        if len > self.bytes.capacity() {
            let size = len.max(2 * self.bytes.capacity()).max(1 << 12);
            let reservation = self.memory.reserve(size)?;
            let mut larger = Vec::with_capacity(size);
            larger.extend_from_slice(&self.bytes);
            (self.bytes, self.reservation) = (larger, Some(reservation));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
}

/// The values of something that is stored.
pub struct Values<'a> {
    pub kept: Kept,
    pub values: Buffer<'a>,
    /// A byte for each row, which is 0 if it's null. Empty if there's no null so far.
    pub present: Buffer<'a>,
}

/// The rows of a thread.
pub struct Rows<'a> {
    pub count: usize,
    pub keys: Buffer<'a>,
    pub columns: Vec<Values<'a>>,
    /// All strings of the keys and the values that don't fit into 16 bytes.
    pub texts: Texts<'a>,
}

impl<'a> Values<'a> {
    fn add(&mut self, column: ColumnBatch, count: usize, before: usize, texts: &mut Texts<'a>) -> Result<()> {
        let is_present = |row: usize| column.valid.is_null() || unsafe { *column.valid.add(row / 8) } >> (row % 8) & 1 == 1;
        if !column.valid.is_null() || !self.present.bytes.is_empty() {
            if self.present.bytes.is_empty() {
                self.present.add(&vec![1; before])?;
            }
            self.present.add(&(0..count).map(|row| is_present(row) as u8).collect::<Vec<u8>>())?;
        }
        let ty = self.kept.stored();
        if ty != ColumnType::Text {
            return self.values.add(unsafe { from_raw_parts(column.values, count * ty.width()) });
        }
        // What's in place of a null can have an address without a string.
        let text = |row: usize| if is_present(row) { unsafe { column.values.cast::<[i64; 2]>().add(row).read_unaligned() } } else { [0; 2] };
        let mut numbers: Vec<i64> = (0..count).flat_map(text).collect();
        unsafe { texts.keep_all(&mut numbers, 2, 0)? };
        self.values.add(bytes_of(&numbers))
    }
}

fn bytes_of(numbers: &[i64]) -> &[u8] {
    unsafe { from_raw_parts(numbers.as_ptr().cast(), size_of_val(numbers)) }
}

/// The end of a scan whose rows are stored. They stay for longer than the scan.
pub struct Worker<'a, 'm> {
    shared: &'a Shared<'a>,
    batch: Batch<'a>,
    pub rows: Rows<'m>,
    keys: Vec<i64>,
    numbers: Vec<u32>,
}

impl<'a, 'm> Worker<'a, 'm> {
    pub fn new(shared: &'a Shared<'a>, batch: Batch<'a>, memory: &'m QueryMemory) -> Self {
        let columns = shared.columns.iter().map(|(_, kept)| Values { kept: *kept, values: Buffer::new(memory), present: Buffer::new(memory) }).collect();
        let rows = Rows { count: 0, keys: Buffer::new(memory), columns, texts: Texts::new(memory) };
        Worker { shared, batch, rows, keys: vec![], numbers: vec![0; BATCH + ROWS_PER_STEP] }
    }

    fn add(&mut self, source: &mut dyn Columns, count: usize) -> Result<()> {
        let Worker { shared, batch, rows, keys, numbers } = self;
        for ((position, _), values) in shared.columns.iter().zip(&mut rows.columns) {
            values.add(batch.column(source, *position)?, count, rows.count, &mut rows.texts)?;
        }
        batch.with_columns(source, shared.key.reads(), |columns| unsafe { shared.key.run(columns, count, numbers, keys) })?;
        let width = shared.key.rows.width;
        debug_assert_eq!(keys.len(), count * width, "a filter has removed all rows without a key");
        shared.key.rows.texts.iter().try_for_each(|at| unsafe { rows.texts.keep_all(keys, width, *at) })?;
        rows.keys.add(bytes_of(keys))?;
        rows.count += count;
        Ok(())
    }
}

impl Sink for Worker<'_, '_> {
    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            self.add(columns, left)?;
        }
        self.batch.end(left);
        Ok(())
    }
}
