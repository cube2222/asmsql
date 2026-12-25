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

/// A thread puts its rows into chunks, which never move. The first one has room for a few batches, and each one is twice as large as
/// the one before, up to this many rows. They are also what threads share the work by when all rows are there.
const LARGEST_CHUNK: usize = 1 << 16;
const FIRST_CHUNK: usize = 2 * BATCH;

/// Some rows of a thread.
pub struct Chunk<'a> {
    pub rows: usize,
    room: usize,
    /// The numbers of each key, one row after the other.
    pub keys: Vec<i64>,
    /// The smallest and largest value of each of these numbers.
    pub ranges: Vec<(i64, i64)>,
    pub columns: Vec<Values>,
    _reservation: Reservation<'a>,
}

/// The values of something that is stored.
pub struct Values {
    pub kept: Kept,
    pub values: Vec<u8>,
    /// A byte for each row, which is 0 if it's null. Empty if there's no null in the chunk.
    pub present: Vec<u8>,
}

/// The rows of a thread.
pub struct Rows<'a> {
    pub chunks: Vec<Chunk<'a>>,
    /// All strings of the keys and the values that don't fit into 16 bytes.
    pub texts: Texts<'a>,
}

impl<'a> Chunk<'a> {
    fn new(room: usize, shared: &Shared, memory: &'a QueryMemory) -> Result<Self> {
        let width = shared.key.rows.width;
        let size = |kept: &Kept| kept.stored().width() + 1;
        let reservation = memory.reserve(room * (width * 8 + shared.columns.iter().map(|(_, kept)| size(kept)).sum::<usize>()))?;
        let columns = shared.columns.iter().map(|(_, kept)| Values { kept: *kept, values: Vec::with_capacity(room * kept.stored().width()), present: vec![] });
        Ok(Chunk { rows: 0, room, keys: Vec::with_capacity(room * width), ranges: vec![(i64::MAX, i64::MIN); width], columns: columns.collect(), _reservation: reservation })
    }
}

impl Values {
    /// Adds the values of some rows. There are already `before` in the chunk, which has room for `room`.
    fn add(&mut self, column: ColumnBatch, count: usize, before: usize, room: usize, texts: &mut Texts) -> Result<()> {
        let is_present = |row: usize| column.valid.is_null() || unsafe { *column.valid.add(row / 8) } >> (row % 8) & 1 == 1;
        if !column.valid.is_null() || !self.present.is_empty() {
            if self.present.is_empty() {
                self.present.reserve_exact(room);
                self.present.resize(before, 1);
            }
            self.present.extend((0..count).map(|row| is_present(row) as u8));
        }
        let ty = self.kept.stored();
        if ty != ColumnType::Text {
            self.values.extend_from_slice(unsafe { from_raw_parts(column.values, count * ty.width()) });
            return Ok(());
        }
        // What's in place of a null can have an address without a string.
        let text = |row: usize| if is_present(row) { unsafe { column.values.cast::<[i64; 2]>().add(row).read_unaligned() } } else { [0; 2] };
        let mut numbers: Vec<i64> = (0..count).flat_map(text).collect();
        unsafe { texts.keep_all(&mut numbers, 2, 0)? };
        self.values.extend_from_slice(bytes_of(&numbers));
        Ok(())
    }
}

fn bytes_of(numbers: &[i64]) -> &[u8] {
    unsafe { from_raw_parts(numbers.as_ptr().cast(), size_of_val(numbers)) }
}

/// The end of a scan whose rows are stored. They stay for longer than the scan.
pub struct Worker<'a, 'm> {
    shared: &'a Shared<'a>,
    batch: Batch<'a>,
    memory: &'m QueryMemory,
    pub rows: Rows<'m>,
    keys: Vec<i64>,
    numbers: Vec<u32>,
}

impl<'a, 'm> Worker<'a, 'm> {
    pub fn new(shared: &'a Shared<'a>, batch: Batch<'a>, memory: &'m QueryMemory) -> Self {
        let rows = Rows { chunks: vec![], texts: Texts::new(memory) };
        Worker { shared, batch, memory, rows, keys: vec![], numbers: vec![0; BATCH + ROWS_PER_STEP] }
    }

    fn add(&mut self, source: &mut dyn Columns, count: usize) -> Result<()> {
        let Worker { shared, batch, memory, rows: Rows { chunks, texts }, keys, numbers } = self;
        if chunks.last().is_none_or(|chunk| chunk.room - chunk.rows < count) {
            let room = chunks.last().map_or(FIRST_CHUNK, |chunk| (2 * chunk.room).min(LARGEST_CHUNK));
            chunks.push(Chunk::new(room, shared, memory)?);
        }
        let Chunk { rows, room, keys: stored, ranges, columns, .. } = chunks.last_mut().expect("it was just added");
        for ((position, _), values) in shared.columns.iter().zip(columns) {
            values.add(batch.column(source, *position)?, count, *rows, *room, texts)?;
        }
        batch.with_columns(source, shared.key.reads(), |columns| unsafe { shared.key.run(columns, count, numbers, keys) })?;
        let width = shared.key.rows.width;
        debug_assert_eq!(keys.len(), count * width, "a filter has removed all rows without a key");
        shared.key.rows.texts.iter().try_for_each(|at| unsafe { texts.keep_all(keys, width, *at) })?;
        for (at, range) in ranges.iter_mut().enumerate() {
            let widen = |(min, max): (i64, i64), number: &i64| (min.min(*number), max.max(*number));
            *range = if width == 1 { keys.iter().fold(*range, widen) } else { keys.iter().skip(at).step_by(width).fold(*range, widen) };
        }
        stored.extend_from_slice(keys);
        *rows += count;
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
