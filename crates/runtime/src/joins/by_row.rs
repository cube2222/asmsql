//! Groups by the rows of stored tables instead of by their columns, see [`ByRow`].

use super::{
    JoinOptions, KeyFilters, Run, Stored,
    building::Building,
    index::Index,
    joined::{Combinations, JoinedBatch, Sources},
    places::Places,
    store::Chunk,
    table::{StoredColumn, StoredTable},
};
use crate::{Engine, Input, MemoryTable, Options, Part, Result, Rows, Table, batch::{Columns, TextKernels}, limit::QueryMemory, schedule::{Cancel, Stop, in_parallel}, sink::Sink};
use ::kernels::pick::Picked;
use compiler::{Bounds, ByRow, Bytes, ColumnType, Fetching, Stage};
use std::slice::from_raw_parts;

impl Run<'_> {
    /// Runs the last stage up to the groups, and then the rest over these.
    pub fn by_row(&mut self, stage: &Stage, by_row: &ByRow) -> Result<Rows> {
        let Run { engine, joins, memory, cancel, .. } = *self;
        let options = &engine.options;
        for rows in by_row.tables.iter().filter(|rows| !rows.are_different) {
            let facts = &joins.tables[rows.table].facts;
            let columns: Vec<_> = rows.columns.iter().map(|number| (*number, facts.columns[*number].ty.stored())).collect();
            self.table_mut(rows.table).find_same_rows(&columns, joins.can_be_missing(rows.table), options, memory, cancel)?;
        }
        let last = joins.last_stage(stage, &self.finished, false, Some(by_row))?;
        cancel.start(|| self.describe(stage, None, Some(self.names_of(by_row.tables.iter().map(|rows| rows.table)).join(", "))));
        let groups = self.last(stage, &last, Some(by_row))?;
        cancel.recorder().inspect(|recorder| recorder.finish_reading(groups.len()));
        let columns = by_row.columns();
        let outputs: Vec<usize> = (0..columns.len()).collect();
        let _reservation = memory.reserve(groups.len() * columns.iter().map(|column| column.ty.stored().width() + 1).sum::<usize>())?;
        let table: Table = MemoryTable::of_result(groups, &outputs, &columns.iter().map(|column| column.ty).collect::<Vec<_>>(), options.threads).into();
        let fetching = joins.fetching(by_row, &table.facts(), &self.finished)?;
        engine.run(&Groups { engine, table: &table, fetching: &fetching, stored: &self.stored, memory }, &[(&fetching.pipelines, options.filtering)], self.to, memory, cancel)
    }
}

/// Finished groups, with the columns of the rows that they belong to.
struct Groups<'a> {
    engine: &'a Engine,
    table: &'a Table,
    fetching: &'a Fetching,
    stored: &'a Stored<'a>,
    memory: &'a QueryMemory,
}

impl Input for Groups<'_> {
    fn read<S: Sink + Send>(&self, stop: &Stop, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let Fetching { scan, pipelines, sources, rows } = self.fetching;
        let functions = TextKernels::new(&pipelines.scan.columns, self.memory);
        let tables: Vec<usize> = rows.iter().map(|(table, _)| *table).collect();
        let sources = &Sources::new(sources, &functions, scan.columns.len(), &tables, self.stored, self.memory)?;
        let start = || {
            let picked = (0..sources.len()).map(|_| Picked::default()).collect();
            Ok(Worker { rows, sources, combinations: Combinations { rows: vec![vec![]; rows.len()], ..Default::default() }, picked, positions: vec![], inner: start()? })
        };
        let workers = self.engine.scan(self.table, scan, Part::All, stop, self.memory, start)?;
        Ok(workers.into_iter().map(|worker| worker.inner).collect())
    }
}

struct Worker<'a, S> {
    /// The position of the column with the numbers of the rows, for each table.
    rows: &'a [(usize, usize)],
    sources: &'a Sources<'a>,
    combinations: Combinations,
    picked: Vec<Picked>,
    positions: Vec<u32>,
    inner: S,
}

impl<S: Sink> Sink for Worker<'_, S> {
    fn start_morsel(&mut self, number: usize) {
        self.inner.start_morsel(number);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, count: usize) -> Result<()> {
        let Worker { rows, sources, combinations, picked, positions, inner } = self;
        combinations.count = count;
        for (list, (_, position)) in combinations.rows.iter_mut().zip(*rows) {
            let numbers = columns.all(*position)?.values.cast::<u32>();
            list.clear();
            list.extend_from_slice(unsafe { from_raw_parts(numbers, count) });
        }
        let mut joined = JoinedBatch { sources, scan: &mut |position| columns.all(position), rows: combinations, picked, positions };
        unsafe { inner.batch(&mut joined, count) }
    }

    fn ends_at_errors(&self) -> bool {
        self.inner.ends_at_errors()
    }

    fn fail(&mut self, error: crate::Error) -> Result<()> {
        self.inner.fail(error)
    }

    fn end_morsel(&mut self) {
        self.inner.end_morsel();
    }
}

/// How many rows a thread gets the values of at once.
const PART: usize = 1 << 14;

impl<'a> StoredTable<'a> {
    /// Finds the rows that have the same values in some columns, where null is the same as null. If there are any, one of them stands for all.
    /// `with_missing` says whether that includes the row that stands for no match.
    fn find_same_rows(&mut self, columns: &[(usize, ColumnType)], with_missing: bool, options: &Options, memory: &'a QueryMemory, cancel: &Cancel) -> Result<()> {
        let count = self.rows + with_missing as usize;
        let columns: Vec<_> = columns.iter().map(|(number, ty)| (*ty, self.column(*number))).collect();
        let mut texts = vec![];
        let mut width = 0;
        for (ty, _) in &columns {
            texts.extend((*ty == ColumnType::Text).then_some(width));
            width += 1 + (*ty == ColumnType::Text) as usize;
        }
        // Then there's a bit for each column that says whether it's null.
        let nullable = with_missing || columns.iter().any(|(_, column)| !column.all().valid.is_null());
        let masks = if nullable { columns.len().div_ceil(64) } else { 0 };
        width += masks;
        let key = |row: usize, keys: &mut Vec<i64>| {
            let is_null = |valid: *const u8| row == self.rows || !valid.is_null() && unsafe { *valid.add(row / 8) } >> (row % 8) & 1 == 0;
            for (ty, column) in columns.iter().map(|(ty, column)| (ty, column.all())) {
                match ty {
                    ColumnType::Text if is_null(column.valid) => keys.extend([0; 2]),
                    ColumnType::Text => {
                        let Bytes { first, rest } = unsafe { *column.values.cast::<Bytes>().add(row) };
                        keys.extend([first as i64, rest as i64]);
                    }
                    _ if is_null(column.valid) => keys.push(0),
                    ColumnType::Int32 => keys.push(unsafe { *column.values.cast::<i32>().add(row) } as i64),
                    ColumnType::Int64 => keys.push(unsafe { *column.values.cast::<i64>().add(row) }),
                }
            }
            for columns in columns.chunks(64).take(masks) {
                keys.push(columns.iter().enumerate().fold(0, |mask, (i, (_, column))| mask | (is_null(column.all().valid) as i64) << i));
            }
        };
        let parts = in_parallel(options.threads, (0..count.div_ceil(PART)).map(|part| part * PART..count.min((part + 1) * PART)), cancel, || Ok(vec![]), |chunks, rows| {
            let mut keys = Vec::with_capacity(rows.len() * width);
            let first = rows.start;
            rows.for_each(|row| key(row, &mut keys));
            chunks.push((first, Chunk::with_keys(keys, width, memory)?));
            Ok(())
        })?;
        let mut chunks: Vec<(usize, Chunk)> = parts.into_iter().flatten().collect();
        chunks.sort_unstable_by_key(|(first, _)| *first);
        let building = Building::new(chunks.iter().map(|(_, chunk)| chunk), options.threads, memory, cancel);
        let index = JoinOptions { filters: KeyFilters::Never, hash_mask: options.joins.hash_mask, ..Default::default() };
        let (_, Places { of_rows: Some(places), starts: Some(starts), .. }) = Index::new(&building, width, &texts, &index)? else { return Ok(()) };
        // The rows with the same values are next to each other there, and the first one stands for all of them.
        let (at, same) = (building.list::<u32>(count)?, building.list::<u32>(count)?);
        building.each_range(count, |_, rows| rows.for_each(|row| unsafe { at.set(places.get(row) as usize, row as u32) }))?;
        let keys = starts.len() - 3;
        building.each_range(keys, |_, keys| {
            for key in keys {
                let rows = unsafe { at.read(starts.get(key) as usize..starts.get(key + 1) as usize) };
                rows.iter().for_each(|row| unsafe { same.set(*row as usize, rows[0]) });
            }
        })?;
        let (same, reservation) = unsafe { same.finish() };
        self.add_same_rows(StoredColumn::of_numbers(&same, Bounds::new(0, count as i64 - 1)), reservation);
        Ok(())
    }
}
