//! The rows of a table with the values of its lists: each row comes once for each value, next to that. For `unnest`. In place of lists, there can also be a series of
//! numbers or dates for each row, for `generate_series`. Then the values are calculated from three numbers.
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
    Engine,
    Error,
    Part,
    Result,
    batch::{Columns, Results, TextKernels, WorkBuffers},
    kernels::compile,
    limit::QueryMemory,
    schedule::Stop,
    sink::{BATCH, Sink},
    union::UnionTable,
};
use ::kernels::pick::bits_at;
use ::kernels::pick::Picked;
use backend::Kernel;
use compiler::{Added, Bytes, ColumnBatch, ColumnType, Facts, JsonRows, JsonWay, PipelineColumn, ROWS_PER_STEP, Scan, TEXT_SLACK, TextFunction, Type, UnnestColumn, UnnestScan, Unnested, WorkSize, error_at, json_values::{MISSING, items::{self, ItemsFn, ItemsState, JsonItems}}, lists, unnest::{SeriesFn, SeriesState, UNNEST_SLACK, UnnestFn, UnnestState, months, series, unnest}};
use extension::ListValues;
use std::{ptr::{null, null_mut}, slice::from_raw_parts, sync::{OnceLock, atomic::{AtomicUsize, Ordering::Relaxed}}};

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
    /// Or arrays in JSON, with a kernel for each way to read them.
    json: Option<(&'a JsonRows, Vec<OnceLock<Kernel>>)>,
    /// If it's a series in place of lists, where its numbers are in the scan below.
    numbers: Option<[usize; 3]>,
    keeps_rows: bool,
    /// Whether some rows can have more values than others next to them.
    is_padded: bool,
    /// Whether it matters which row a value is from.
    needs_rows: bool,
    /// Whether some rows have a value without a place.
    needs_has_values: bool,
    /// Functions of the values. Those of the rows are calculated below.
    functions: TextKernels<'a>,
    /// How many rows all threads have made so far.
    rows: AtomicUsize,
    /// Of those from JSON: how many only had calculated what's needed first, and for how many of these something else was needed later.
    made_first: AtomicUsize,
    needed_later: AtomicUsize,
}

/// Or a series, which has only a single one of these.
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
        let padded = of.is_padded();
        let series = |kernel: Kernel, ty: Type| vec![List { column: below.lists[0].1, ty: ty.stored(), kernel }];
        let json = below.json.as_ref().map(|json| (json, json.ways.iter().map(|_| OnceLock::new()).collect()));
        let lists = match of.added {
            Added::Lists => below.lists.iter().map(|(number, column)| {
                let of = lists::values_of(of.lists[*number].ty).expect("it's a list");
                List { column: *column, ty: of.stored(), kernel: compile(|| unnest(of, padded)) }
            }).collect(),
            Added::Series(ty) => series(compile(|| self::series(padded)), ty),
            Added::Months(ty, step) => series(compile(|| months(ty, step, padded)), ty),
        };
        let numbers = (of.added != Added::Lists).then(|| [0, 1, 2].map(|number| below.lists[number].1));
        let needs_has_values = of.keeps_rows && below.columns.iter().flatten().any(|column| *column == UnnestColumn::Place);
        let needs_rows = below.columns.iter().flatten().any(|column| !matches!(column, UnnestColumn::Item(_)));
        Shared { columns: &below.columns, types: below.scan.columns.iter().map(|column| column.ty).collect(), lists, json, numbers, keeps_rows: of.keeps_rows, is_padded: padded, needs_rows, needs_has_values, functions: TextKernels::new(&scan.columns, memory), rows: AtomicUsize::new(0), made_first: AtomicUsize::new(0), needed_later: AtomicUsize::new(0) }
    }

    /// Passes on some values. `before` is which row the first one belongs to, and how many of the values of its list came before.
    fn pass_on(&self, buffers: &mut Buffers, columns: &mut dyn Columns, before: (usize, usize), count: usize, inner: &mut impl Sink) -> Result<()> {
        if self.rows.fetch_add(count, Relaxed) + count > Unnested::MOST_ROWS {
            return Err(Error::TooManyRows);
        }
        buffers.results.iter_mut().for_each(Results::start_batch);
        unsafe { inner.batch(&mut UnnestBatch { shared: self, buffers, columns, before, count, is_counted: false }, count) }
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
    texts: Vec<Vec<Bytes>>,
    counts: Vec<u32>,
    /// If rows without values stay, which ones have some. Only if something needs the places of the values.
    has_values: Vec<bool>,
    /// The row of each value, and the same for those that were read last.
    parents: Vec<u32>,
    next_parents: Vec<u32>,
    values: Vec<Values>,
    places: Vec<i64>,
    valid_places: Vec<u8>,
    /// The columns of all rows, once something needs them.
    rows: Vec<Option<ColumnBatch>>,
    picked: Vec<Picked>,
    results: Vec<Results>,
    /// For values from JSON: the arrays if some of them are null, the values, everything that was calculated together with them, and which way that was.
    arrays: Vec<Bytes>,
    items: Vec<Bytes>,
    records: Vec<Bytes>,
    strings: WorkBuffers,
    way: usize,
}

/// Those of a list, for the current batch.
#[derive(Default)]
struct Values {
    values: Vec<u8>,
    present: Vec<u8>,
    valid: Vec<u8>,
    /// Where they are now.
    all: Option<ColumnBatch>,
    /// If nobody makes the lists, the ones that were read last, and how many of these were passed on.
    next: Option<ListValues>,
    passed_on: usize,
}

// The pointers are only used by the thread that has them.
unsafe impl Send for Buffers {}

impl<'a, S> UnnestSink<'a, S> {
    fn new(shared: &'a Shared<'a>, inner: S) -> Self {
        let columns = shared.columns.len();
        let of_list = |list: &List| Values { values: vec![0; (BATCH + UNNEST_SLACK) * list.ty.width()], present: vec![0; BATCH + UNNEST_SLACK], ..Values::default() };
        let buffers = Buffers {
            texts: shared.lists.iter().map(|_| vec![]).collect(),
            counts: vec![],
            has_values: vec![],
            parents: vec![0; BATCH + UNNEST_SLACK],
            next_parents: vec![0; BATCH + UNNEST_SLACK],
            values: shared.lists.iter().map(of_list).chain(shared.json.is_some().then(Values::default)).collect(),
            places: vec![],
            valid_places: vec![],
            rows: vec![None; shared.types.len()],
            picked: (0..columns).map(|_| Picked::default()).collect(),
            results: (0..columns).map(|_| Results::default()).collect(),
            arrays: vec![],
            items: vec![],
            records: vec![],
            strings: WorkBuffers::default(),
            way: 0,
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
        if let Some(numbers) = shared.numbers {
            return unsafe { buffers.add_series(shared, columns, numbers, rows, inner) };
        }
        if let Some((json, kernels)) = &shared.json {
            return unsafe { buffers.add_json(shared, json, kernels, columns, rows, inner) };
        }
        if !shared.is_padded && shared.lists.iter().all(|list| columns.has_list_values(list.column)) {
            return unsafe { buffers.add_values(shared, columns, inner) };
        }
        let mut states = vec![];
        for (list, texts) in shared.lists.iter().zip(&mut buffers.texts) {
            let lists = without_nulls(columns.all(list.column)?, rows, texts);
            states.push(UnnestState { lists, rows, counts: null(), row: 0, done: 0, most: BATCH, parents: null_mut(), values: null_mut(), present: null_mut(), has_nulls: 0 });
        }
        if shared.is_padded {
            buffers.counts.clear();
            buffers.counts.resize(rows, shared.keeps_rows as u32);
            for state in &states {
                let lists = unsafe { from_raw_parts(state.lists, rows) };
                buffers.counts.iter_mut().zip(lists).for_each(|(count, list)| *count = (*count).max(lists::count_of(list)));
            }
            if shared.needs_has_values {
                let has_some = |row: usize| states.iter().any(|state| lists::count_of(unsafe { &*state.lists.add(row) }) > 0);
                buffers.has_values = (0..rows).map(has_some).collect();
            }
        }
        loop {
            // Where the first one of these is in its row.
            let before = (states[0].row, states[0].done);
            let mut counts = vec![];
            for ((state, list), values) in states.iter_mut().zip(&shared.lists).zip(&mut buffers.values) {
                (state.counts, state.parents, state.values, state.present) = (buffers.counts.as_ptr(), buffers.parents.as_mut_ptr(), values.values.as_mut_ptr(), values.present.as_mut_ptr());
                counts.push(unsafe { list.kernel.function::<UnnestFn>()(state) });
                values.finish(counts[counts.len() - 1], state.has_nulls != 0);
            }
            let count = counts[0];
            check_counts(counts.iter().all(|other| *other == count))?;
            if count > 0 {
                shared.pass_on(buffers, columns, before, count, inner)?;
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

impl Values {
    fn finish(&mut self, count: usize, has_nulls: bool) {
        self.all = Some(ColumnBatch { values: self.values.as_ptr(), valid: null() });
        if has_nulls {
            self.set_valid(count);
        }
    }

    /// Only those that are present aren't null.
    fn set_valid(&mut self, count: usize) {
        self.valid.clear();
        self.valid.extend(self.present[..count].chunks(8).map(|bits| bits.iter().rev().fold(0, |byte, bit| byte << 1 | bit)));
        self.valid.resize(count.div_ceil(64) * 8, 0);
        self.all.as_mut().expect("they were read already").valid = self.valid.as_ptr();
    }

    /// Goes on with so many of the ones that were read.
    fn take_next(&mut self, count: usize, ty: ColumnType) {
        let ListValues { values: ColumnBatch { values, valid }, count: read } = *self.next.as_ref().expect("they were read already");
        let first = self.passed_on;
        self.passed_on += count;
        let valid = if valid.is_null() || first.is_multiple_of(8) {
            if valid.is_null() { valid } else { valid.wrapping_add(first / 8) }
        } else {
            let all = unsafe { from_raw_parts(valid, read.div_ceil(8)) };
            self.valid.clear();
            self.valid.extend((first..first + count).step_by(8).map(|bit| bits_at(all, bit) as u8));
            self.valid.resize(count.div_ceil(64) * 8, 0);
            self.valid.as_ptr()
        };
        self.all = Some(ColumnBatch { values: values.wrapping_add(first * ty.width()), valid });
    }
}

/// The texts of a column, with an empty one for each null. As a list, and as an array in JSON, that has no values.
fn without_nulls(all: ColumnBatch, rows: usize, texts: &mut Vec<Bytes>) -> *const Bytes {
    let given = all.values.cast::<Bytes>();
    if all.valid.is_null() {
        return given;
    }
    // Whatever is in the place of a null could be anything.
    let is_valid = |row: usize| unsafe { *all.valid.add(row / 8) } >> (row % 8) & 1 == 1;
    texts.clear();
    texts.extend((0..rows).map(|row| if is_valid(row) { unsafe { *given.add(row) } } else { Bytes::default() }));
    texts.resize(rows + TEXT_SLACK / size_of::<Bytes>(), Bytes::default());
    texts.as_ptr()
}

/// If more than one in this many values needs something that wasn't calculated right away, it's better to calculate everything at once.
const FEW: usize = 4;

/// Those of the same list of structs could say anything in a broken file.
fn check_counts(are_same: bool) -> Result<()> {
    if are_same { Ok(()) } else { Err(Error::File("the fields of structs in a list have different numbers of values".into())) }
}

impl Buffers {
    /// Passes on the values of lists that nobody makes. If there are several ones, their next values can end in different places.
    ///
    /// # Safety
    /// See [`Sink::batch`].
    unsafe fn add_values(&mut self, shared: &Shared, columns: &mut dyn Columns, inner: &mut impl Sink) -> Result<()> {
        let mut before = (0, 0);
        self.values.iter_mut().for_each(|values| (values.next, values.passed_on) = (None, 0));
        loop {
            for (number, (list, values)) in shared.lists.iter().zip(&mut self.values).enumerate() {
                if values.next.as_ref().is_none_or(|next| next.count == values.passed_on) {
                    let rows = (number == 0 && shared.needs_rows).then_some(&mut self.next_parents[..]);
                    (values.next, values.passed_on) = (Some(columns.list_values(list.column, rows)?), 0);
                }
            }
            let left = |values: &Values| values.next.as_ref().map_or(0, |next| next.count - values.passed_on);
            let count = self.values.iter().map(left).min().expect("there's at least one list");
            if count == 0 {
                return check_counts(self.values.iter().all(|values| left(values) == 0));
            }
            if shared.needs_rows {
                let first = self.values[0].passed_on;
                self.parents[..count].copy_from_slice(&self.next_parents[first..first + count]);
            }
            self.values.iter_mut().zip(&shared.lists).for_each(|(values, list)| values.take_next(count, list.ty));
            shared.pass_on(self, columns, before, count, inner)?;
            if shared.needs_rows {
                before = self.last_row(before, count);
            }
        }
    }

    /// Passes on the values of arrays in JSON.
    ///
    /// # Safety
    /// See [`Sink::batch`].
    unsafe fn add_json(&mut self, shared: &Shared, json: &JsonRows, kernels: &[OnceLock<Kernel>], columns: &mut dyn Columns, rows: usize, inner: &mut impl Sink) -> Result<()> {
        let texts = without_nulls(columns.all(json.column)?, rows, &mut self.arrays);
        let len: usize = unsafe { from_raw_parts(texts, rows) }.iter().map(Bytes::len).sum();
        let mut state = ItemsState {
            texts, rows, row: 0, at: null(), most: BATCH, parents: self.parents.as_mut_ptr(), items: null_mut(), records: null_mut(), has_nulls: 0, work: self.strings.reserve(WorkSize::default(), shared.functions.memory),
        };
        // How many values of the last row were there before.
        let mut before = (0, 0);
        loop {
            let has_few = shared.needed_later.load(Relaxed) * FEW <= shared.made_first.load(Relaxed);
            self.way = if has_few { 0 } else { json.ways.len() - 1 };
            let JsonWay { items, .. } = &json.ways[self.way];
            let kernel = kernels[self.way].get_or_init(|| compile(|| items::kernel(items)));
            let (count, with_items) = if let JsonItems::All { functions, with_items } = items { (functions.len(), *with_items) } else { (0, true) };
            self.records.resize(self.records.len().max(BATCH * count), Bytes::default());
            if with_items {
                self.items.resize(BATCH + ROWS_PER_STEP, Bytes::default());
            }
            (state.items, state.records, state.has_nulls) = (self.items.as_mut_ptr(), self.records.as_mut_ptr(), 0);
            state.work = self.strings.reserve(WorkSize { strings: items.strings(len, BATCH), ..WorkSize::default() }, shared.functions.memory);
            let count = unsafe { items::run(items, json.fails, kernel.function::<ItemsFn>(), &mut state) }.map_err(|error| unsafe { error_at(error.as_ptr() as u64) })?;
            if count == 0 {
                return Ok(());
            }
            if self.way + 1 < json.ways.len() {
                shared.made_first.fetch_add(count, Relaxed);
            }
            let values = &mut self.values[0];
            values.all = Some(ColumnBatch { values: self.items.as_ptr().cast(), valid: null() });
            if state.has_nulls != 0 {
                values.present.clear();
                values.present.extend(self.items[..count].iter().map(|item| (item.rest != MISSING) as u8));
                values.set_valid(count);
            }
            shared.pass_on(self, columns, before, count, inner)?;
            if count < BATCH {
                return Ok(());
            }
            before = self.last_row(before, count);
        }
    }

    /// The row of the last one of these values, and how many of its values there were so far, given the same for the values before them.
    fn last_row(&self, before: (usize, usize), count: usize) -> (usize, usize) {
        let last = self.parents[count - 1];
        let same = self.parents[..count].iter().rev().take_while(|row| **row == last).count();
        (last as usize, same + if same == count && before.0 == last as usize { before.1 } else { 0 })
    }

    /// Passes on the values of the series of all rows.
    ///
    /// # Safety
    /// See [`Sink::batch`].
    unsafe fn add_series(&mut self, shared: &Shared, columns: &mut dyn Columns, numbers: [usize; 3], rows: usize, inner: &mut impl Sink) -> Result<()> {
        let [firsts, others, counts] = numbers.map(|column| columns.all(column));
        // Where a part of the series is null, it has no values, and then the other numbers don't matter.
        let [firsts, others, counts] = [firsts?, others?, counts?].map(|column| column.values.cast::<i64>());
        if shared.needs_has_values {
            self.has_values = (0..rows).map(|row| unsafe { *counts.add(row) } > 0).collect();
        }
        let mut state = SeriesState { firsts, others, counts, rows, row: 0, done: 0, value: 0, most: BATCH, parents: null_mut(), values: null_mut(), present: null_mut(), has_nulls: 0 };
        loop {
            let before = (state.row, state.done);
            let values = &mut self.values[0];
            (state.parents, state.values, state.present) = (self.parents.as_mut_ptr(), values.values.as_mut_ptr(), values.present.as_mut_ptr());
            let count = unsafe { shared.lists[0].kernel.function::<SeriesFn>()(&mut state) };
            values.finish(count, state.has_nulls != 0);
            if count > 0 {
                shared.pass_on(self, columns, before, count, inner)?;
            }
            if count < BATCH {
                return Ok(());
            }
        }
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
    /// Whether it's known already that something had to be calculated later.
    is_counted: bool,
}

impl UnnestBatch<'_, '_> {
    /// Makes sure that whatever was calculated together with the values is there for a column that's a function of them, or a function of such a one. The positions are those of
    /// the values that are needed, or all of them.
    fn use_records(&mut self, column: usize, positions: Option<&[u32]>) {
        let Some((json, _)) = &self.shared.json else { return };
        let JsonWay { items, made } = &json.ways[self.buffers.way];
        let all = self.shared.functions.columns;
        let PipelineColumn { function, of, ty, .. } = &all[column];
        let entry = match (function, of) {
            (Some(TextFunction::JsonEntry(entry)), Some(record)) => made[*record].map(|first| first + entry),
            (_, None) => made[column],
            _ => None,
        };
        let count = positions.map_or(self.count, <[u32]>::len);
        let Some(entry) = entry else {
            if let Some(of) = of {
                return self.use_records(*of, positions);
            }
            if function.is_some() && self.buffers.way + 1 < json.ways.len() && !std::mem::replace(&mut self.is_counted, true) {
                self.shared.needed_later.fetch_add(count, Relaxed);
            }
            return;
        };
        if self.buffers.results[column].get(count, positions).is_some() {
            return;
        }
        let JsonItems::All { functions, .. } = items else { unreachable!("only these have functions") };
        let records = &self.buffers.records[..self.count * functions.len()];
        let (results, _) = self.buffers.results[column].add(count, *ty, positions);
        let results = unsafe { std::slice::from_raw_parts_mut(results.cast::<Bytes>(), count) };
        match positions {
            None => results.iter_mut().zip(records[entry..].iter().step_by(functions.len())).for_each(|(result, found)| *result = *found),
            Some(positions) => results.iter_mut().zip(positions).for_each(|(result, position)| *result = records[*position as usize * functions.len() + entry]),
        }
    }

    /// A column for some values, given their positions in the batch, or for all of them.
    fn column(&mut self, column: usize, positions: Option<&[u32]>) -> Result<ColumnBatch> {
        let UnnestBatch { shared, buffers, columns, before, count, .. } = self;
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
                self.use_records(column, positions);
                let UnnestBatch { shared, buffers, count, .. } = self;
                let mut all = buffers.values[*list].all.expect("they were read already");
                let is_read = shared.json.as_ref().is_none_or(|(json, _)| !matches!(&json.ways[buffers.way].items, JsonItems::All { with_items: false, .. }));
                if let Some(positions) = positions.filter(|_| is_read) {
                    let ty = if shared.json.is_some() { ColumnType::Text } else { shared.lists[*list].ty };
                    all = buffers.picked[column].pick(all, ty, positions);
                }
                ColumnBatch { values: shared.functions.calculate(&mut buffers.results, column, all.values.cast(), positions.map_or(*count, <[u32]>::len), positions)?, ..all }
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
                let mut all = ColumnBatch { values: places.as_ptr().cast(), valid: null() };
                if shared.needs_has_values {
                    let has_place = |parents: &[u32]| parents.iter().rev().fold(0, |byte, row| byte << 1 | buffers.has_values[*row as usize] as u8);
                    let valid = &mut buffers.valid_places;
                    valid.clear();
                    valid.extend(buffers.parents[..*count].chunks(8).map(has_place));
                    valid.resize(count.div_ceil(64) * 8, 0);
                    all.valid = valid.as_ptr();
                }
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
