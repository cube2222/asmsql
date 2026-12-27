//! The rows of a table with the values of its lists: each row comes once for each value, next to that. For `unnest`.
//!
//! As for a [union](crate::union), nothing is stored. Whoever reads this gets batches that are made while the table below is read:
//!
//! ```text
//! table: id, a          batch: rows 0 0 2, and the values 7 8 9
//!        0   [7, 8]     id: 0 0 2    picked by the numbers of the rows, and only if something needs it
//!        1   []         a:  7 8 9
//!        2   [9]
//! ```

use crate::{
    Engine, Error, Part, Result,
    batch::{Columns, Picked, Results, TextKernels},
    kernels::compile,
    limit::QueryMemory,
    schedule::Stop,
    sink::{BATCH, Sink},
    union::UnionTable,
};
use backend::Kernel;
use compiler::{ColumnBatch, ColumnType, Facts, ROWS_PER_STEP, Scan, TEXT_SLACK, Text, UnnestColumn, UnnestScan, Unnested, lists, unnest::{UNNEST_SLACK, UnnestFn, UnnestState, unnest}};
use std::{ptr::{null, null_mut}, sync::atomic::{AtomicUsize, Ordering::Relaxed}};

pub struct UnnestTable {
    /// Its columns are those of the rows, and then the lists.
    below: UnionTable,
    of: Unnested,
    facts: Facts,
}

impl UnnestTable {
    pub fn new(below: UnionTable, of: Unnested, facts: Facts) -> Self {
        UnnestTable { below, of, facts }
    }

    pub fn facts(&self) -> Facts {
        self.facts.clone()
    }

    pub fn below(&self) -> &UnionTable {
        &self.below
    }

    /// The same over a part of the rows.
    pub fn with_below(&self, below: UnionTable) -> Self {
        UnnestTable { below, of: self.of.clone(), facts: self.facts.clone() }
    }

    /// How to read the table below for a scan of this one.
    pub fn scan_below(&self, scan: &Scan) -> UnnestScan {
        UnnestScan::new(scan, &self.of, &self.below.facts())
    }
}

impl Engine {
    pub(crate) fn scan_unnested<S: Sink + Send>(&self, table: &UnnestTable, scan: &Scan, part: Part, stop: &Stop, memory: &QueryMemory, start: impl Fn() -> Result<S> + Sync) -> Result<Vec<S>> {
        let below = table.scan_below(scan);
        let shared = Shared::new(&below, &table.of, scan, memory);
        let sinks = self.scan_union(&table.below, &below.scan, part, stop, memory, || Ok(UnnestSink::new(&shared, start()?)))?;
        Ok(sinks.into_iter().map(|sink| sink.inner).collect())
    }
}

/// What all threads need.
struct Shared<'a> {
    columns: &'a [Option<UnnestColumn>],
    /// The columns of all rows in the scan below, with their types.
    types: Vec<ColumnType>,
    lists: Vec<List>,
    keeps_rows: bool,
    /// Functions of the values. Those of the rows are calculated below.
    functions: TextKernels<'a>,
    /// How many rows all threads have made so far.
    rows: AtomicUsize,
}

struct List {
    /// Its position in the scan below.
    column: usize,
    /// How its values are stored.
    ty: ColumnType,
    kernel: Kernel,
}

impl<'a> Shared<'a> {
    fn new(below: &'a UnnestScan, of: &'a Unnested, scan: &'a Scan, memory: &'a QueryMemory) -> Self {
        // With several lists, the shorter ones are filled up with nulls.
        let padded = of.lists.len() > 1 || of.keeps_rows;
        let lists = below.lists.iter().zip(&of.lists).map(|(column, list)| {
            let of = lists::values_of(list.ty).expect("it's a list");
            List { column: *column, ty: of.stored(), kernel: compile(|| unnest(of, padded)) }
        });
        Shared { columns: &below.columns, types: below.scan.columns.iter().map(|column| column.ty).collect(), lists: lists.collect(), keeps_rows: of.keeps_rows, functions: TextKernels::new(&scan.columns, memory), rows: AtomicUsize::new(0) }
    }

    fn is_padded(&self) -> bool {
        self.lists.len() > 1 || self.keeps_rows
    }
}

/// Passes on a batch for every one that it gets, or several if there are many values.
struct UnnestSink<'a, S> {
    shared: &'a Shared<'a>,
    buffers: Buffers,
    inner: S,
}

/// What a thread has.
struct Buffers {
    /// The lists of all rows, if some of them are null, and how many values they have at most.
    texts: Vec<Vec<Text>>,
    counts: Vec<u32>,
    /// The row of each value.
    parents: Vec<u32>,
    values: Vec<Values>,
    places: Vec<i64>,
    /// The columns of all rows, once something needs them.
    rows: Vec<Option<ColumnBatch>>,
    picked: Vec<Picked>,
    results: Vec<Results>,
}

/// Those of a list, for the current batch.
#[derive(Default)]
struct Values {
    values: Vec<u8>,
    present: Vec<u8>,
    valid: Vec<u8>,
    has_nulls: bool,
}

// The pointers are only used by the thread that has them.
unsafe impl Send for Buffers {}

impl<'a, S> UnnestSink<'a, S> {
    fn new(shared: &'a Shared<'a>, inner: S) -> Self {
        let columns = shared.columns.len();
        let buffers = Buffers {
            texts: shared.lists.iter().map(|_| vec![]).collect(),
            counts: vec![],
            parents: vec![0; BATCH + UNNEST_SLACK],
            values: shared.lists.iter().map(|list| Values { values: vec![0; (BATCH + UNNEST_SLACK) * list.ty.width()], present: vec![0; BATCH + UNNEST_SLACK], ..Values::default() }).collect(),
            places: vec![],
            rows: vec![None; shared.types.len()],
            picked: (0..columns).map(|_| Picked::default()).collect(),
            results: (0..columns).map(|_| Results::default()).collect(),
        };
        UnnestSink { shared, buffers, inner }
    }
}

impl<S: Sink> Sink for UnnestSink<'_, S> {
    fn start_table(&mut self, number: usize) {
        self.inner.start_table(number);
    }

    fn start_morsel(&mut self, number: usize) {
        self.inner.start_morsel(number);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let UnnestSink { shared, buffers, inner } = self;
        buffers.rows.fill(None);
        let mut states = vec![];
        for (list, texts) in shared.lists.iter().zip(&mut buffers.texts) {
            let all = columns.all(list.column)?;
            let mut lists = all.values.cast::<Text>();
            if !all.valid.is_null() {
                // Whatever is in the place of a null isn't a list. An empty text is an empty one.
                let is_valid = |row: usize| unsafe { *all.valid.add(row / 8) } >> (row % 8) & 1 == 1;
                texts.clear();
                texts.extend((0..rows).map(|row| if is_valid(row) { unsafe { *lists.add(row) } } else { Text::default() }));
                texts.resize(rows + TEXT_SLACK / size_of::<Text>(), Text::default());
                lists = texts.as_ptr();
            }
            states.push(UnnestState { lists, rows, counts: null(), row: 0, done: 0, most: BATCH, parents: null_mut(), values: null_mut(), present: null_mut(), has_nulls: 0 });
        }
        if shared.is_padded() {
            buffers.counts.clear();
            buffers.counts.resize(rows, shared.keeps_rows as u32);
            for state in &states {
                let lists = unsafe { std::slice::from_raw_parts(state.lists, rows) };
                buffers.counts.iter_mut().zip(lists).for_each(|(count, list)| *count = (*count).max(lists::count_of(list)));
            }
        }
        loop {
            // Where the first one of these is in its row.
            let before = (states[0].row, states[0].done);
            let mut count = 0;
            for ((state, list), values) in states.iter_mut().zip(&shared.lists).zip(&mut buffers.values) {
                (state.counts, state.parents, state.values, state.present) = (buffers.counts.as_ptr(), buffers.parents.as_mut_ptr(), values.values.as_mut_ptr(), values.present.as_mut_ptr());
                count = unsafe { list.kernel.function::<UnnestFn>()(state) };
                values.has_nulls = state.has_nulls != 0;
                if values.has_nulls {
                    values.valid.clear();
                    values.valid.extend(values.present[..count].chunks(8).map(|bits| bits.iter().rev().fold(0, |byte, bit| byte << 1 | bit)));
                    values.valid.resize(count.div_ceil(64) * 8, 0);
                }
            }
            if shared.rows.fetch_add(count, Relaxed) + count > Unnested::MOST_ROWS {
                return Err(Error::TooManyRows);
            }
            if count > 0 {
                buffers.results.iter_mut().for_each(Results::start_batch);
                unsafe { inner.batch(&mut UnnestBatch { shared, buffers, columns, before, count }, count)? };
            }
            if count < BATCH {
                return Ok(());
            }
        }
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

/// Some values, each with the row that it's from.
struct UnnestBatch<'b, 'a> {
    shared: &'b Shared<'a>,
    buffers: &'b mut Buffers,
    /// Those of the rows.
    columns: &'b mut dyn Columns,
    before: (usize, usize),
    count: usize,
}

impl UnnestBatch<'_, '_> {
    /// A column for some values, given their positions in the batch, or for all of them.
    fn column(&mut self, column: usize, positions: Option<&[u32]>) -> Result<ColumnBatch> {
        let UnnestBatch { shared, buffers, columns, before, count } = self;
        Ok(match shared.columns[column].as_ref().expect("the others are calculated from these") {
            UnnestColumn::Row(below) => {
                let all = match buffers.rows[*below] {
                    Some(all) => all,
                    None => *buffers.rows[*below].insert(columns.all(*below)?),
                };
                let picked = &mut buffers.picked[column];
                match positions {
                    None => picked.pick(all, shared.types[*below], &buffers.parents[..*count]),
                    Some(positions) => picked.pick(all, shared.types[*below], &positions.iter().map(|at| buffers.parents[*at as usize]).collect::<Vec<u32>>()),
                }
            }
            UnnestColumn::Item(list) => {
                let of = &buffers.values[*list];
                let mut all = ColumnBatch { values: of.values.as_ptr(), valid: if of.has_nulls { of.valid.as_ptr() } else { null() } };
                if let Some(positions) = positions {
                    all = buffers.picked[column].pick(all, shared.lists[*list].ty, positions);
                }
                ColumnBatch { values: shared.functions.calculate(&mut buffers.results, column, all.values.cast(), positions.map_or(*count, <[u32]>::len))?, ..all }
            }
            UnnestColumn::Place => {
                let places = &mut buffers.places;
                places.clear();
                let (mut row, mut place) = (before.0 as u32, before.1 as i64);
                for parent in &buffers.parents[..*count] {
                    place = if *parent == row { place + 1 } else { 1 };
                    row = *parent;
                    places.push(place);
                }
                places.resize(BATCH + ROWS_PER_STEP, 0);
                let all = ColumnBatch { values: places.as_ptr().cast(), valid: null() };
                positions.map_or(all, |positions| buffers.picked[column].pick(all, ColumnType::Int64, positions))
            }
        })
    }
}

impl Columns for UnnestBatch<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        self.column(column, None)
    }

    fn some(&mut self, column: usize, rows: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        self.column(column, Some(rows)).map(Some)
    }
}
