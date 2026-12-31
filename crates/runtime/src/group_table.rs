//! Complete groups as the rows of a table, for functions of text that make new strings. See [`GroupTable`].
//!
//! Generated code makes rows of numbers from some groups. These are split into columns, and then go through the same code as a batch of
//! any other table.

use crate::{
    Options, Result,
    batch::{Batch, Columns, Filtering, Filters, OfTable, Results, TableKernel, TextKernels},
    copy::Target,
    sort::on_disk::SortOnDisk,
    limit::QueryMemory,
    result, rows,
    schedule::{Cancel, Stop},
    sink::{BATCH, GroupKernel, Sink},
};
use compiler::{ColumnBatch, ColumnType, GroupState, GroupTable, Output, OutputColumn, OverTable, ROWS_PER_STEP};
use std::ptr::null;

/// What all threads share for reading it.
pub struct Reader<'a> {
    places: &'a [(usize, OutputColumn)],
    width: usize,
    functions: TextKernels<'a>,
    filters: Filters<'a>,
}

impl<'a> Reader<'a> {
    /// `pipelines` are all that go through the table.
    pub fn new<T>(table: &'a GroupTable<T>, pipelines: impl IntoIterator<Item = &'a OverTable>, memory: &'a QueryMemory) -> Self {
        let GroupTable { scan, columns, width, .. } = table;
        Reader { places: columns, width: *width, functions: TextKernels::new(&scan.columns, memory), filters: Filters::new(scan, pipelines, Filtering::First, memory) }
    }

    pub fn batch(&'a self) -> Batch<'a> {
        Batch::new(&self.filters, self.functions.columns)
    }
}

/// What a thread needs for that.
#[derive(Default)]
pub struct Buffers {
    /// Rows of the table, and their columns.
    numbers: Vec<i64>,
    columns: Vec<Column>,
    /// Of functions, by column of the query.
    results: Vec<Results>,
}

/// The values of a column, whatever their type is, and a bit for each row that says whether it isn't null.
#[derive(Default)]
pub struct Column {
    pub values: Vec<u64>,
    pub valid: Vec<u64>,
    pub has_nulls: bool,
}

impl Column {
    /// Takes them from rows of numbers.
    fn fill(&mut self, rows: &[i64], width: usize, column: &OutputColumn) {
        let numbers = |at: usize| rows[at..].iter().step_by(width);
        self.values.clear();
        match column.ty.stored() {
            ColumnType::Int64 => self.values.extend(numbers(column.value).map(|number| *number as u64)),
            ColumnType::Text => self.values.extend(numbers(column.value).zip(numbers(column.value + 1)).flat_map(|(first, rest)| [*first as u64, *rest as u64])),
            ColumnType::Int32 => {
                let half = |number: Option<&i64>| number.map_or(0, |number| *number as u32 as u64);
                let mut numbers = numbers(column.value);
                while let Some(first) = numbers.next() {
                    self.values.push(half(Some(first)) | half(numbers.next()) << 32);
                }
            }
        }
        // Kernels can read some more of them.
        self.values.resize(self.values.len() + ROWS_PER_STEP * 2, 0);
        self.valid.clear();
        if let Some(present) = column.present {
            self.valid.resize((rows.len() / width).div_ceil(64), 0);
            numbers(present).enumerate().for_each(|(row, present)| self.valid[row / 64] |= (*present as u64) << (row % 64));
        }
        self.has_nulls = column.present.is_some();
    }
}

/// Some rows of the table.
pub struct GroupBatch<'a> {
    functions: &'a TextKernels<'a>,
    columns: &'a [Column],
    results: &'a mut [Results],
    pub rows: usize,
}

impl<'a> GroupBatch<'a> {
    /// For columns that are there already, by their number.
    pub fn new(functions: &'a TextKernels<'a>, columns: &'a [Column], results: &'a mut [Results], rows: usize) -> Self {
        GroupBatch { functions, columns, results, rows }
    }
}

impl Buffers {
    /// The rows for some groups, at most a batch of them. `kernel` makes these.
    ///
    /// # Safety
    /// The groups and the state have to be what the kernel needs. This only adds where the rows go.
    pub unsafe fn read<'b>(&'b mut self, reader: &'b Reader, kernel: &GroupKernel, groups: *const u8, count: usize, state: GroupState) -> Result<GroupBatch<'b>> {
        debug_assert!(count <= BATCH);
        let Buffers { numbers, columns, results } = self;
        numbers.clear();
        numbers.reserve(count * reader.width);
        let mut state = GroupState { output: numbers.as_mut_ptr(), ..state };
        unsafe {
            kernel.run(groups, count, &mut state)?;
            numbers.set_len(state.output.offset_from(numbers.as_ptr()) as usize);
        }
        Ok(split(reader, numbers, columns, results))
    }

    /// The same for rows that are there already.
    pub fn of_rows<'b>(&'b mut self, reader: &'b Reader, rows: &[i64]) -> GroupBatch<'b> {
        split(reader, rows, &mut self.columns, &mut self.results)
    }
}

/// Makes columns of some rows.
fn split<'b>(reader: &'b Reader, numbers: &[i64], columns: &'b mut Vec<Column>, results: &'b mut Vec<Results>) -> GroupBatch<'b> {
    let Reader { places, width, functions, .. } = reader;
    columns.resize_with(places.last().map_or(0, |(number, _)| number + 1), Column::default);
    results.resize_with(functions.columns.len(), Results::default);
    results.iter_mut().for_each(Results::start_batch);
    places.iter().filter(|_| !numbers.is_empty()).for_each(|(number, place)| columns[*number].fill(numbers, *width, place));
    GroupBatch { functions, columns, results, rows: numbers.len() / width }
}

impl Columns for GroupBatch<'_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        let Column { values, valid, has_nulls } = &self.columns[self.functions.columns[column].number];
        let values = self.functions.calculate(self.results, column, values.as_ptr().cast(), self.rows, None)?;
        Ok(ColumnBatch { values, valid: if *has_nulls { valid.as_ptr().cast() } else { null() } })
    }

    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }
}

/// The end of a query whose result is made from such a table.
pub struct Ending<'a> {
    reader: Reader<'a>,
    tables: [OfTable<'a, TableKernel<'a>>; 1],
    results: rows::Results<'a>,
}

impl<'a> Ending<'a> {
    pub fn new(table: &'a GroupTable<OverTable>, output: &'a Output, memory: &'a QueryMemory, stop: &'a Stop, to: Option<&'a dyn Target>, on_disk: Option<&'a SortOnDisk<'a>>) -> Self {
        // The strings that are made for a batch don't stay for longer.
        let results = rows::Results::of_groups(output, memory, stop, false).going_to(to).with_disk(on_disk);
        let tables = [OfTable::new(&table.scan, TableKernel::new(&table.then), [&table.then], Filtering::First, memory)];
        Ending { reader: Reader::new(table, [&table.then], memory), tables, results }
    }

    pub fn finish(&self, workers: Vec<Worker>, options: &Options, cancel: &Cancel) -> Result<result::Rows> {
        rows::finish(&self.results, workers.into_iter().map(|worker| worker.rows).collect(), options, cancel)
    }
}

/// A thread's end of it.
pub struct Worker<'a> {
    ending: &'a Ending<'a>,
    buffers: Buffers,
    pub rows: rows::Worker<'a>,
}

impl<'a> Worker<'a> {
    pub fn new(ending: &'a Ending<'a>) -> Self {
        Worker { ending, buffers: Buffers::default(), rows: rows::Worker::new(&ending.results, &ending.tables) }
    }

    /// Adds the results for some groups.
    ///
    /// # Safety
    /// See [`Buffers::read`].
    pub unsafe fn add(&mut self, kernel: &GroupKernel, groups: *const u8, count: usize, state: GroupState) -> Result<()> {
        let mut batch = unsafe { self.buffers.read(&self.ending.reader, kernel, groups, count, state)? };
        let rows = batch.rows;
        if rows > 0 { unsafe { self.rows.batch(&mut batch, rows) } } else { Ok(()) }
    }
}
