//! Tables in memory, for testing and for measuring queries without IO and decoding.

use crate::{
    Column, Result, Rows, Schema, Type,
    batch::{Columns, Results, TextKernels},
    sample,
    schedule::Stop,
    sink::{BATCH, Sink},
};
use compiler::{ColumnBatch, ColumnType, Expr, OutputColumn, ROWS_PER_STEP, TEXT_SLACK, Text, float_order};
use std::{any::Any, ops::Range, ptr::null, slice::from_raw_parts, sync::{Arc, Mutex}};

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
    _texts: Arc<dyn Any + Send + Sync>,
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
        MemoryColumn { ty, rows, values, valid: None, min, max, _texts: Arc::new(()) }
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
        Self::text_as(Type::Text, values)
    }

    /// Of any type that is stored as text.
    pub fn text_as<T: AsRef<[u8]>>(ty: Type, values: &[Option<T>]) -> Self {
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
        let mut column = Self::new(ty, values.len(), numbers, std::iter::empty());
        (column.min, column.max) = Column::widest(ty);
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

    /// The value in the first row as a constant.
    fn first(&self) -> Expr {
        let number = |at: usize| i64::from_le_bytes(self.values[at..at + 8].try_into().unwrap());
        match self.ty {
            ty if self.valid.as_ref().is_some_and(|valid| valid[0] & 1 == 0) => Expr::null(ty),
            ty if ty.is_text() => {
                let text = Text { first: number(0) as u64, rest: number(8) as u64 };
                Expr { ty, ..Expr::text(unsafe { text.bytes() }) }
            }
            ty if ty.stored() == ColumnType::Int32 => Expr::constant(number(0) as i32 as i64, ty),
            ty => Expr::constant(number(0), ty),
        }
    }

    fn all(&self) -> StoredValues {
        let values = ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ref().map_or(null(), |valid| valid.as_ptr()) };
        StoredValues { values, width: self.ty.stored().width() }
    }
}

/// The values of a column in all rows of a table, which are next to each other.
#[derive(Clone, Copy)]
pub struct StoredValues {
    pub values: ColumnBatch,
    /// The size of each one in bytes.
    pub width: usize,
}

// Nobody changes what the pointers are to.
unsafe impl Send for StoredValues {}
unsafe impl Sync for StoredValues {}

impl StoredValues {
    /// For columns that nobody needs.
    pub const NONE: StoredValues = StoredValues { values: ColumnBatch { values: null(), valid: null() }, width: 0 };

    /// Those from a row on, which has to be the first one of a batch.
    fn from(self, start: usize) -> ColumnBatch {
        let ColumnBatch { values, valid } = self.values;
        ColumnBatch { values: values.wrapping_add(start * self.width), valid: if valid.is_null() { valid } else { valid.wrapping_add(start / 8) } }
    }
}

/// How many rows of a result a thread moves to columns at once. A multiple of 64, so that no two of them write to the same byte.
const MOVED: usize = 1 << 16;

/// The part of a column that a thread writes, and what it finds out about the values.
struct Part<'a> {
    values: &'a mut [u8],
    valid: &'a mut [u8],
    found: &'a mut Found,
}

#[derive(Clone, Copy)]
struct Found {
    min: i64,
    max: i64,
    has_nulls: bool,
}

impl Part<'_> {
    /// Moves some rows of a result to this place. `from` is where the column is in there.
    fn fill(&mut self, at: usize, rows: &[i64], from: OutputColumn, width: usize) {
        let OutputColumn { ty, value, present } = from;
        let stored = ty.stored();
        let is_present = |row: &[i64]| present.is_none_or(|present| row[present] == 1);
        let values = &mut self.values[at * stored.width()..];
        let rows = || rows.chunks_exact(width);
        match stored {
            ColumnType::Int32 => values.chunks_exact_mut(4).zip(rows()).for_each(|(to, row)| to.copy_from_slice(&(row[value] as i32).to_le_bytes())),
            ColumnType::Int64 => values.chunks_exact_mut(8).zip(rows()).for_each(|(to, row)| to.copy_from_slice(&row[value].to_le_bytes())),
            ColumnType::Text => values.chunks_exact_mut(16).zip(rows()).for_each(|(to, row)| {
                to[..8].copy_from_slice(&row[value].to_le_bytes());
                to[8..].copy_from_slice(&row[value + 1].to_le_bytes());
            }),
        }
        if present.is_some() {
            for (i, row) in rows().enumerate() {
                self.valid[(at + i) / 8] |= (is_present(row) as u8) << ((at + i) % 8);
                self.found.has_nulls |= !is_present(row);
            }
        } else {
            // Other results can have nulls in this column.
            set_bits(self.valid, at..at + rows().len());
        }
        if stored != ColumnType::Text {
            for row in rows().filter(|row| is_present(row)) {
                let number = if stored == ColumnType::Int32 { row[value] as i32 as i64 } else { row[value] };
                let number = if ty.is_float() { float_order(number, stored) } else { number };
                (self.found.min, self.found.max) = (self.found.min.min(number), self.found.max.max(number));
            }
        }
    }
}

fn set_bits(bits: &mut [u8], range: Range<usize>) {
    let mask = |range: Range<usize>| (((1u32 << range.len()) - 1) << range.start) as u8;
    let (first, last) = (range.start / 8, range.end / 8);
    if first == last {
        bits[first] |= mask(range.start % 8..range.end % 8);
        return;
    }
    bits[first] |= mask(range.start % 8..8);
    bits[first + 1..last].fill(u8::MAX);
    if range.end % 8 > 0 {
        bits[last] |= mask(0..range.end % 8);
    }
}

pub struct MemoryTable {
    names: Vec<String>,
    /// `None` for those that nobody needs.
    columns: Vec<Option<MemoryColumn>>,
    /// These are known for the others as well.
    types: Vec<Type>,
    rows: usize,
}

impl MemoryTable {
    /// The results of some queries, one after the other. Each of them has some of these columns, with these numbers, and only the ones that
    /// all of them have stay.
    pub(crate) fn of_results(mut results: Vec<(Rows, &[usize])>, columns: &[Column], threads: usize) -> Self {
        // With `LIMIT 0`, a query doesn't even run, so it has no columns.
        results.retain(|(rows, _)| !rows.columns().is_empty());
        let count = results.iter().map(|(rows, _)| rows.len()).sum::<usize>();
        let first: &[usize] = results.first().map_or(&[], |(_, outputs)| *outputs);
        let outputs: Vec<usize> = first.iter().filter(|number| results.iter().all(|(_, outputs)| outputs.contains(number))).copied().collect();
        let types: Vec<Type> = outputs.iter().map(|number| columns[*number].ty).collect();
        // Where they are in each result.
        let places = |(rows, own): &(Rows, &[usize])| -> Vec<OutputColumn> {
            outputs.iter().map(|number| rows.columns()[own.iter().position(|own| own == number).expect("all of them have it")]).collect()
        };
        let from: Vec<Vec<OutputColumn>> = results.iter().map(places).collect();
        let mut values: Vec<Vec<u8>> = types.iter().map(|ty| vec![0; count.next_multiple_of(ROWS_PER_STEP) * ty.stored().width() + TEXT_SLACK]).collect();
        let mut valid: Vec<Vec<u8>> = types.iter().map(|_| vec![0; count.div_ceil(64) * 8]).collect();
        let nothing = Found { min: i64::MAX, max: i64::MIN, has_nulls: false };
        let mut found = vec![vec![nothing; count.div_ceil(MOVED)]; types.len()];
        // Each task has a part of every column.
        let mut tasks: Vec<Vec<Part>> = (0..count.div_ceil(MOVED)).map(|_| vec![]).collect();
        for (((ty, values), valid), found) in types.iter().zip(&mut values).zip(&mut valid).zip(&mut found) {
            let parts = values.chunks_mut(MOVED * ty.stored().width()).zip(valid.chunks_mut(MOVED / 8)).zip(found);
            for (task, ((values, valid), found)) in tasks.iter_mut().zip(parts) {
                task.push(Part { values, valid, found });
            }
        }
        let pieces: Vec<(&[i64], usize, &[OutputColumn])> = results.iter().zip(&from).flat_map(|((rows, _), from)| rows.pieces().map(|piece| (piece, rows.width(), &from[..]))).collect();
        let starts: Vec<usize> = pieces.iter().scan(0, |next, (piece, width, _)| Some(std::mem::replace(next, *next + piece.len() / width))).collect();
        let run = |number: usize, mut parts: Vec<Part>| {
            let (mut row, end) = (number * MOVED, count.min((number + 1) * MOVED));
            let mut piece = starts.partition_point(|start| *start <= row) - 1;
            while row < end {
                let (numbers, width, places) = pieces[piece];
                let from = row - starts[piece];
                // Few enough that they stay in the cache until all columns have them.
                let rows = (numbers.len() / width - from).min(end - row).min(BATCH);
                let part = &numbers[from * width..(from + rows) * width];
                parts.iter_mut().zip(places).for_each(|(column, from)| column.fill(row - number * MOVED, part, *from, width));
                row += rows;
                piece += (from + rows == numbers.len() / width) as usize;
            }
        };
        let threads = threads.min(tasks.len());
        let tasks = Mutex::new(tasks.into_iter().enumerate());
        let work = || while let Some((number, parts)) = { tasks.lock().unwrap().next() } { run(number, parts) };
        std::thread::scope(|scope| {
            (1..threads).for_each(|_| _ = scope.spawn(work));
            work();
        });
        drop(tasks);
        let texts: Arc<dyn Any + Send + Sync> = Arc::new(results.into_iter().map(|(rows, _)| rows.into_texts()).collect::<Vec<_>>());
        let mut table = MemoryTable { names: columns.iter().map(|column| column.name.clone()).collect(), columns: vec![None; columns.len()], types: columns.iter().map(|column| column.ty).collect(), rows: count };
        for ((((number, ty), values), valid), found) in outputs.into_iter().zip(types).zip(values).zip(valid).zip(found) {
            let all = found.into_iter().fold(nothing, |a, b| Found { min: a.min.min(b.min), max: a.max.max(b.max), has_nulls: a.has_nulls || b.has_nulls });
            let (min, max) = match ty {
                _ if ty.is_text() => Column::widest(ty),
                // Without any values, all bounds are right.
                _ if all.min > all.max => (0, 0),
                _ => (all.min, all.max),
            };
            table.columns[number] = Some(MemoryColumn { ty, rows: count, values, valid: all.has_nulls.then_some(valid), min, max, _texts: texts.clone() });
        }
        table
    }

    pub fn new(columns: Vec<(String, MemoryColumn)>) -> Self {
        Self::with_rows(columns.first().map_or(0, |(_, c)| c.rows), columns)
    }

    /// Without any columns, this is all that's known.
    pub(crate) fn with_rows(rows: usize, columns: Vec<(String, MemoryColumn)>) -> Self {
        assert!(columns.iter().all(|(_, c)| c.rows == rows), "all columns have the same length");
        let types = columns.iter().map(|(_, column)| column.ty).collect();
        let (names, columns) = columns.into_iter().map(|(name, column)| (name, Some(column))).unzip();
        MemoryTable { names, columns, types, rows }
    }

    /// The values as constants, if there's just one row. Not if one is NaN, because comparing a column with that constant could skip a part of a
    /// file that doesn't say that it has some.
    pub(crate) fn only_row(&self) -> Option<Vec<Expr>> {
        let is_nan = |column: &MemoryColumn| column.ty.is_float() && column.max > column.ty.stored().infinity();
        if self.rows != 1 || self.columns.iter().flatten().any(is_nan) {
            return None;
        }
        let value = |(column, ty): (&Option<MemoryColumn>, &Type)| column.as_ref().map_or(Expr::null(*ty), MemoryColumn::first);
        Some(self.columns.iter().zip(&self.types).map(value).collect())
    }

    pub fn schema(&self) -> Schema {
        let column = |((name, ty), column): ((&String, &Type), &Option<MemoryColumn>)| match column {
            Some(c) => Column { name: name.clone(), ty: c.ty, nullable: c.valid.is_some(), min: c.min, max: c.max },
            None => Column::new(name.clone(), *ty, true),
        };
        let columns = self.names.iter().zip(&self.types).zip(&self.columns).map(column).collect();
        Schema { most_rows: self.rows, estimated_rows: self.rows, columns, unsupported: vec![] }
    }

    /// Leaves out the last ones if fewer rows are enough.
    pub(crate) fn morsels(&self, enough: Option<usize>) -> impl Iterator<Item = Range<usize>> {
        morsels(self.rows.min(enough.unwrap_or(usize::MAX)))
    }

    /// Some rows from many places.
    pub(crate) fn sample(&self) -> impl Iterator<Item = Range<usize>> {
        let words = (self.rows / sample::PLACES).max(sample::ROWS) / sample::WORD;
        // Patterns in the data often repeat after a power of two, so an odd number is better.
        let words = if words * sample::WORD > 2 * sample::ROWS { words - (words + 1) % 2 } else { words };
        (0..self.rows).step_by(words * sample::WORD).take(sample::PLACES).map(|start| start..self.rows.min(start + sample::ROWS))
    }

    pub(crate) fn run(&self, morsel: Range<usize>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        let stored: Vec<StoredValues> = self.columns.iter().map(|column| column.as_ref().map_or(StoredValues::NONE, |column| column.all())).collect();
        run(&stored, morsel, columns, sink, stop)
    }
}

/// The parts of a table with this many rows that threads work on.
pub fn morsels(rows: usize) -> impl Iterator<Item = Range<usize>> {
    (0..rows).step_by(MORSEL).map(move |start| start..rows.min(start + MORSEL))
}

/// Passes on some rows of a table, given all of its columns by their number.
pub fn run(stored: &[StoredValues], morsel: Range<usize>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
    let mut batch = MemoryBatch { stored, start: 0, rows: 0, functions: columns, results: columns.columns.iter().map(|_| Results::default()).collect() };
    let number = morsel.start / MORSEL;
    sink.start_morsel(number);
    for start in morsel.clone().step_by(BATCH) {
        if stop.is_stopped() || !stop.needs(number) {
            break;
        }
        let rows = BATCH.min(morsel.end - start);
        (batch.start, batch.rows) = (start, rows);
        batch.results.iter_mut().for_each(Results::start_batch);
        unsafe { sink.batch(&mut batch, rows)? };
    }
    sink.end_morsel();
    Ok(())
}

struct MemoryBatch<'a> {
    stored: &'a [StoredValues],
    start: usize,
    rows: usize,
    functions: &'a TextKernels<'a>,
    /// Of functions, by column.
    results: Vec<Results>,
}

impl MemoryBatch<'_> {
    fn stored(&self, column: usize) -> ColumnBatch {
        self.stored[self.functions.columns[column].number].from(self.start)
    }
}

impl Columns for MemoryBatch<'_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        let stored = self.stored(column);
        Ok(ColumnBatch { values: self.functions.calculate(&mut self.results, column, stored.values.cast(), self.rows), ..stored })
    }

    fn some(&mut self, column: usize, rows: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        let stored = self.stored(column);
        if self.functions.columns[column].function.is_none() || !stored.valid.is_null() {
            return Ok(None);
        }
        let texts = unsafe { from_raw_parts(stored.values.cast::<Text>(), self.rows) };
        let mut texts: Vec<Text> = rows.iter().map(|row| texts[*row as usize]).collect();
        // Functions can read some more.
        texts.reserve(TEXT_SLACK / size_of::<Text>());
        Ok(Some(ColumnBatch { values: self.functions.calculate(&mut self.results, column, texts.as_ptr(), rows.len()), valid: null() }))
    }
}
