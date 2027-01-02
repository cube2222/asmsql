//! The rows of several tables, one after the other, as a single one that isn't stored anywhere. For `UNION ALL` in a query with joins:
//! whoever reads such a table doesn't know what it is, so it can be stored, looked up from, or come last like any other.

use crate::{
    Engine, Error, Part, Result, Table,
    batch::{Batch, Columns, Filtering, Filters, Results, TextKernels},
    joins::KeyKernel,
    limit::QueryMemory,
    schedule::Stop,
    sink::{BATCH, NO_STATE, Sink},
};
use compiler::{ColumnBatch, ColumnType, Facts, ROWS_PER_STEP, Scan, Side, SideColumn, SideScan, facts_of_sides};
use extension::ListValues;
use std::{ptr::null, sync::{Arc, Mutex}};

pub struct UnionTable {
    sides: Vec<(Arc<Table>, Side)>,
    facts: Facts,
    /// What they are called, if there's a record.
    names: Vec<String>,
}

impl UnionTable {
    /// Nothing about the columns of a side can fail. `facts` has their types.
    pub fn new(sides: Vec<(Arc<Table>, Side)>, facts: &Facts) -> Self {
        let facts = facts_of_sides(&facts, &sides.iter().map(|(_, side)| side.clone()).collect::<Vec<_>>());
        UnionTable { sides, facts, names: vec![] }
    }

    pub fn with_names(self, names: &[String]) -> Self {
        UnionTable { names: names.to_vec(), ..self }
    }

    /// Of the side that's read first.
    pub fn first_name(&self) -> Option<&String> {
        self.names.first()
    }

    pub fn facts(&self) -> Facts {
        self.facts.clone()
    }

    pub fn is_remote(&self) -> bool {
        self.sides.iter().any(|(table, _)| table.is_remote())
    }

    /// Each side on its own.
    pub fn parts(&self) -> impl Iterator<Item = UnionTable> {
        self.sides.iter().map(|side| UnionTable { sides: vec![side.clone()], facts: self.facts.clone(), names: vec![] })
    }

    /// See [`Table::small_enough`], for one of the parts.
    pub async fn small_enough(&self) -> Result<Option<UnionTable>> {
        let [(table, side)] = &self.sides[..] else { unreachable!("it's only a part") };
        let small = Box::pin(table.small_enough()).await?;
        Ok(small.map(|small| UnionTable { sides: vec![(Arc::new(small), side.clone())], facts: self.facts.clone(), names: vec![] }))
    }

    /// Its tables come one after the other.
    pub fn is_for_one_thread(&self, scan: &Scan) -> bool {
        self.scans(scan).all(|(table, side)| table.is_for_one_thread(&side.scan))
    }

    /// As many as the one that wants to know the most.
    pub fn most_keys(&self) -> usize {
        self.sides.iter().map(|(table, _)| table.most_keys()).max().unwrap_or(0)
    }

    pub fn needed_rows(&self, scan: &Scan) -> usize {
        self.scans(scan).map(|(table, side)| table.needed_rows(&side.scan)).sum()
    }

    /// Each table with how to read it for a scan of all of them.
    pub fn scans(&self, scan: &Scan) -> impl Iterator<Item = (&Table, SideScan)> {
        self.sides.iter().map(|(table, side)| (&**table, SideScan::new(scan, side)))
    }
}

impl Engine {
    pub(crate) fn scan_union<S: Sink + Send>(&self, union: &UnionTable, scan: &Scan, part: Part, stop: &Stop, memory: &QueryMemory, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let sinks = Mutex::new(vec![]);
        for (number, (table, side)) in union.scans(scan).enumerate() {
            if stop.has_enough() {
                break;
            }
            if let (1.., Some(recorder), Some(name)) = (number, stop.cancel().recorder(), union.names.get(number)) {
                recorder.go_on_with(name.clone());
            }
            stop.start_table();
            let shared = Shared::new(&side, scan, memory);
            // The threads keep what they have so far when the next table starts.
            let next = || {
                let before = sinks.lock().unwrap().pop();
                Ok(SideSink::new(&shared, before.map_or_else(&start, Ok)?, None))
            };
            let used = self.scan_one(table, &side.scan, part, stop, memory, next)?;
            sinks.lock().unwrap().extend(used.into_iter().map(|sink| sink.inner));
        }
        let sinks = sinks.into_inner().unwrap();
        // Something has to say that there's nothing.
        if sinks.is_empty() { Ok(vec![start()?]) } else { Ok(sinks) }
    }
}

/// What all threads need to read a side.
pub struct Shared<'a> {
    columns: Vec<Option<Column<'a>>>,
    filters: Filters<'a>,
    side: &'a SideScan,
    /// Those of text that's calculated. For all others, whoever reads the table of the side does that.
    functions: TextKernels<'a>,
    /// Whether the columns come as they are, for all rows. Otherwise, they have to go through a batch of its own.
    is_plain: bool,
}

enum Column<'a> {
    Scanned(usize),
    Calculated(KeyKernel<'a>, ColumnType),
}

/// Says more about an error in a column of the scan.
pub type Explain<'a> = &'a (dyn Fn(usize, Error) -> Error + Sync);

impl<'a> Shared<'a> {
    pub fn new(side: &'a SideScan, scan: &'a Scan, memory: &'a QueryMemory) -> Self {
        let columns: Vec<Option<Column>> = side.columns.iter().map(|column| column.as_ref().map(|column| match column {
            SideColumn::Scanned(position) => Column::Scanned(*position),
            SideColumn::Calculated(value, ty) => Column::Calculated(KeyKernel::new(value), *ty),
        })).collect();
        let needed: Vec<usize> = columns.iter().flatten().flat_map(|column| match column {
            Column::Scanned(position) => std::slice::from_ref(position),
            Column::Calculated(kernel, _) => kernel.reads(),
        }).copied().collect();
        let is_scanned = |column: &Column| matches!(column, Column::Scanned(position) if !side.scan.columns[*position].is_calculated(&side.scan.columns));
        let is_plain = side.scan.filters.is_empty() && columns.iter().flatten().all(is_scanned);
        Shared { filters: Filters::with_lookups(&side.scan, vec![], &[], needed, Filtering::First, memory), columns, side, functions: TextKernels::new(&scan.columns, memory), is_plain }
    }
}

/// Passes the rows of a side on to something that only knows about the columns of all sides.
pub struct SideSink<'a, S> {
    shared: &'a Shared<'a>,
    explain: Option<Explain<'a>>,
    batch: Batch<'a>,
    /// For each column that is calculated.
    values: Vec<Values>,
    results: Vec<Results>,
    keys: Vec<i64>,
    rows: Vec<u32>,
    inner: S,
}

/// The values of a column that was calculated for a batch.
#[derive(Default)]
struct Values {
    numbers: Vec<u8>,
    valid: Vec<u8>,
    is_known: bool,
}

impl<'a, S> SideSink<'a, S> {
    pub fn new(shared: &'a Shared<'a>, inner: S, explain: Option<Explain<'a>>) -> Self {
        let batch = Batch::new(&shared.filters, &shared.side.scan.columns);
        SideSink { shared, explain, batch, values: shared.columns.iter().map(|_| Values::default()).collect(), results: shared.columns.iter().map(|_| Results::default()).collect(), keys: vec![], rows: vec![0; BATCH + ROWS_PER_STEP], inner }
    }
}

impl<S: Sink> Sink for SideSink<'_, S> {
    fn start_morsel(&mut self, number: usize) {
        self.inner.start_morsel(number);
    }

    fn skip_rows(&mut self, rows: usize) {
        self.inner.skip_rows(rows);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let SideSink { shared, explain, batch, values, results, keys, rows: numbers, inner } = self;
        if shared.is_plain {
            return unsafe { inner.batch(&mut Renamed { shared, explain: *explain, columns }, rows) };
        }
        let left = unsafe { batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            values.iter_mut().for_each(|values| values.is_known = false);
            results.iter_mut().for_each(Results::start_batch);
            unsafe { inner.batch(&mut SideBatch { shared, explain: *explain, batch, columns, count: left, values, results, keys, rows: numbers }, left)? };
        }
        batch.end(left);
        Ok(())
    }

    fn ends_at_errors(&self) -> bool {
        self.inner.ends_at_errors()
    }

    fn fail(&mut self, error: Error) -> Result<()> {
        self.inner.fail(error)
    }

    fn end_morsel(&mut self) {
        self.inner.end_morsel();
    }
}

/// The columns of a side, which only have other numbers there.
struct Renamed<'b, 'a> {
    shared: &'b Shared<'a>,
    explain: Option<Explain<'b>>,
    columns: &'b mut dyn Columns,
}

impl Renamed<'_, '_> {
    fn position(&self, column: usize) -> usize {
        let Some(Column::Scanned(position)) = self.shared.columns[column] else { unreachable!("the others are calculated from these") };
        position
    }
}

impl Columns for Renamed<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        self.columns.all(self.position(column)).map_err(explained(self.explain, column))
    }

    fn can_read_all(&mut self) -> bool {
        self.columns.can_read_all()
    }

    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Result<Option<ColumnBatch>> {
        self.columns.some(self.position(column), rows, are_last).map_err(explained(self.explain, column))
    }

    fn has_list_values(&self, column: usize) -> bool {
        let position = self.position(column);
        // If the lists themselves are another column, they have to be read anyway, and nothing is read twice.
        let is_same = |other: &Option<Column>| matches!(other, Some(Column::Scanned(other)) if *other == position);
        self.shared.columns.iter().filter(|other| is_same(other)).count() == 1 && self.columns.has_list_values(position)
    }

    fn list_values(&mut self, column: usize, rows: Option<&mut [u32]>) -> Result<ListValues> {
        self.columns.list_values(self.position(column), rows).map_err(explained(self.explain, column))
    }

    fn has_items(&self, column: usize) -> bool {
        // As for `has_list_values`, but there's only one column with the lists then.
        self.has_list_values(column) && self.columns.has_items(self.position(column))
    }

    fn items(&mut self, column: usize, places: &[Vec<i64>], rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        self.columns.items(self.position(column), places, rows).map_err(explained(self.explain, column))
    }
}

/// The rows of a side that pass its filter, as a batch where that's all there is.
struct SideBatch<'b, 'a> {
    shared: &'b Shared<'a>,
    explain: Option<Explain<'b>>,
    batch: &'b mut Batch<'a>,
    columns: &'b mut dyn Columns,
    count: usize,
    values: &'b mut [Values],
    results: &'b mut [Results],
    keys: &'b mut Vec<i64>,
    rows: &'b mut Vec<u32>,
}

impl Columns for SideBatch<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        self.calculate(column).map_err(explained(self.explain, column))
    }

    /// It's not worth it, because the rows that are left are next to each other already.
    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }
}

impl SideBatch<'_, '_> {
    fn calculate(&mut self, column: usize) -> Result<ColumnBatch> {
        let SideBatch { shared, batch, columns, count, values, results, keys, rows, .. } = self;
        match shared.columns[column].as_ref().expect("the others are calculated from these") {
            Column::Scanned(position) => batch.column(*columns, *position),
            Column::Calculated(kernel, ty) => {
                let values = &mut values[column];
                if !values.is_known {
                    batch.with_columns(*columns, kernel.reads(), |columns| unsafe { kernel.run(columns, *count, rows, keys) })?;
                    values.set(keys, kernel.rows.can_be_null.then_some(rows), *ty, *count);
                }
                let ColumnBatch { values, valid } = values.all();
                Ok(ColumnBatch { values: shared.functions.calculate(results, column, values.cast(), *count, None)?, valid })
            }
        }
    }
}

fn explained(explain: Option<Explain>, column: usize) -> impl FnOnce(Error) -> Error {
    move |error| if let Some(explain) = explain { explain(column, error) } else { error }
}

impl Values {
    /// Takes the numbers of some rows, two for each if it's text. All others are null.
    fn set(&mut self, numbers: &[i64], rows: Option<&Vec<u32>>, ty: ColumnType, count: usize) {
        let Values { numbers: all, valid, is_known } = self;
        *is_known = true;
        all.resize((BATCH + ROWS_PER_STEP) * ty.width(), 0);
        valid.clear();
        let mut put = |row: usize, number: &[i64]| match ty {
            ColumnType::Int32 => all[row * 4..][..4].copy_from_slice(&(number[0] as i32).to_le_bytes()),
            ColumnType::Int64 => all[row * 8..][..8].copy_from_slice(&number[0].to_le_bytes()),
            ColumnType::Text => {
                all[row * 16..][..8].copy_from_slice(&number[0].to_le_bytes());
                all[row * 16 + 8..][..8].copy_from_slice(&number[1].to_le_bytes());
            }
        };
        let numbers = numbers.chunks_exact(if ty == ColumnType::Text { 2 } else { 1 });
        let Some(rows) = rows else {
            numbers.enumerate().for_each(|(row, number)| put(row, number));
            return;
        };
        valid.resize(count.div_ceil(64) * 8, 0);
        for (row, number) in rows.iter().zip(numbers) {
            put(*row as usize, number);
            valid[*row as usize / 8] |= 1 << (row % 8);
        }
    }

    fn all(&self) -> ColumnBatch {
        ColumnBatch { values: self.numbers.as_ptr(), valid: if self.valid.is_empty() { null() } else { self.valid.as_ptr() } }
    }
}
