//! Tables in memory, for testing and for measuring queries without IO and decoding.

use crate::{
    Bounds, Column, Facts, Result, Rows, Schema, Type,
    batch::{Columns, Results, TextKernels},
    sample,
    schedule::Stop,
    sink::{BATCH, Sink},
};
use compiler::{ColumnBatch, ColumnType, Expr, OutputColumn, ROWS_PER_STEP, TEXT_SLACK, Text, float_order};
use std::{any::Any, mem::MaybeUninit, ops::Range, ptr::null, slice::from_raw_parts, sync::{Arc, Mutex}};

pub const MORSEL: usize = 128 * 1024;

/// The numbers of a value, or `None` if it's null. Only strings have a second one.
pub type Value = Option<[i64; 2]>;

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
    /// Whether these are about any value. Without one, all bounds are right.
    has_bounds: bool,
    /// What the values point to, if they are strings.
    _texts: Vec<Arc<dyn Any + Send + Sync>>,
}

impl MemoryColumn {
    fn new(ty: Type, rows: usize, bytes: impl Iterator<Item = u8>, present: impl Iterator<Item = i64>) -> Self {
        let size = bytes_for(rows, ty);
        let mut values = Vec::with_capacity(size);
        values.extend(bytes);
        values.resize(size, 0);
        let range = |(min, max): (i64, i64), v: i64| (min.min(v), max.max(v));
        let present = present.map(|v| if ty.is_float() { float_order(v, ty.stored()) } else { v });
        let (min, max) = present.fold((i64::MAX, i64::MIN), range);
        let has_bounds = min <= max;
        let (min, max) = match ty {
            _ if ty.is_text() => Column::widest(ty),
            _ if has_bounds => (min, max),
            _ => (0, 0),
        };
        MemoryColumn { ty, rows, values, valid: None, min, max, has_bounds, _texts: vec![] }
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
        column.set_valid(values.iter().map(|v| v.is_some()));
        column._texts = vec![Arc::new(bytes)];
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

    /// Adds a value from each of these rows at the end. A row has `width` numbers, and `place` is where the column is among them.
    fn add(&mut self, rows: &[&[i64]], width: usize, place: OutputColumn) {
        let (stored, before) = (self.ty.stored(), self.rows);
        self.values.truncate(before * stored.width());
        let OutputColumn { value, present, .. } = place;
        for row in rows.iter().flat_map(|piece| piece.chunks_exact(width)) {
            match stored {
                ColumnType::Int32 => self.values.extend_from_slice(&(row[value] as i32).to_le_bytes()),
                ColumnType::Int64 => self.values.extend_from_slice(&row[value].to_le_bytes()),
                ColumnType::Text => self.values.extend_from_slice(&(row[value] as u128 & u64::MAX as u128 | (row[value + 1] as u128) << 64).to_le_bytes()),
            }
            let is_present = present.is_none_or(|present| row[present] == 1);
            if !is_present || self.valid.is_some() {
                self.valid.get_or_insert_with(|| ones(self.rows)).resize((self.rows / 64 + 1) * 8, 0);
                self.valid.as_mut().expect("it's there now")[self.rows / 8] |= (is_present as u8) << (self.rows % 8);
            }
            if is_present && stored != ColumnType::Text {
                self.include(number_of(row[value], self.ty));
            }
            self.rows += 1;
        }
        self.values.resize(bytes_for(self.rows, self.ty), 0);
    }

    /// Makes sure that the bounds include a number. Floats have the one of their order.
    fn include(&mut self, number: i64) {
        (self.min, self.max) = if self.has_bounds { (self.min.min(number), self.max.max(number)) } else { (number, number) };
        self.has_bounds = true;
    }

    fn value(&self, row: usize) -> Value {
        if self.valid.as_ref().is_some_and(|valid| valid[row / 8] >> (row % 8) & 1 == 0) {
            return None;
        }
        let word = |at: usize| i64::from_le_bytes(self.values[at..at + 8].try_into().unwrap());
        Some(match self.ty.stored() {
            ColumnType::Int32 => [i32::from_le_bytes(self.values[row * 4..row * 4 + 4].try_into().unwrap()) as i64, 0],
            ColumnType::Int64 => [word(row * 8), 0],
            ColumnType::Text => [word(row * 16), word(row * 16 + 8)],
        })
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

/// Some rows of a table, as if they were all of it.
pub struct LastRows {
    columns: Vec<StoredValues>,
    /// Bitmaps start at the first of these rows, which can be anywhere in a byte of the table's.
    _valid: Vec<Vec<u8>>,
}

impl LastRows {
    pub fn columns(&self) -> &[StoredValues] {
        &self.columns
    }
}

/// Some bits of a bitmap, starting with any one of them, in whole groups of 64.
fn some_bits(bits: &[u8], range: Range<usize>) -> Vec<u8> {
    let (first, shift) = (range.start / 8, range.start % 8);
    let byte = |at: usize| bits.get(at).copied().unwrap_or(0) as u16;
    (0..range.len().div_ceil(64) * 8).map(|at| ((byte(first + at) | byte(first + at + 1) << 8) >> shift) as u8).collect()
}

/// How many bytes the values of a column take, with what comes after them.
fn bytes_for(rows: usize, ty: Type) -> usize {
    rows.next_multiple_of(ROWS_PER_STEP) * ty.stored().width() + TEXT_SLACK
}

/// What the bounds of a column are about, given the number that a row of a result has for it.
pub fn number_of(number: i64, ty: Type) -> i64 {
    let number = if ty.stored() == ColumnType::Int32 { number as i32 as i64 } else { number };
    if ty.is_float() { float_order(number, ty.stored()) } else { number }
}

/// Whether one of so many bits isn't set.
fn has_nulls(valid: &[u8], rows: usize) -> bool {
    valid.iter().zip(ones(rows)).any(|(valid, all)| *valid != all)
}

/// A bit for each of these rows, in whole groups of 64. All others are 0.
fn ones(rows: usize) -> Vec<u8> {
    let mut bits = vec![0; rows.div_ceil(64) * 8];
    bits[..rows / 8].fill(u8::MAX);
    if rows % 8 > 0 {
        bits[rows / 8] = (1 << (rows % 8)) - 1;
    }
    bits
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

/// The part of a column that a thread writes, and what it finds out about the values. Nothing is there before. It takes long to get much memory from
/// the system, so all threads do that, each for its own part.
struct Part<'a> {
    values: &'a mut [MaybeUninit<u8>],
    /// A bit for each row that isn't null, starting with the one of the first row. That can be anywhere in the first of these. Empty if there are no nulls in the whole column.
    valid: &'a mut [u64],
    first_bit: usize,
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
            ColumnType::Int32 => values.chunks_exact_mut(4).zip(rows()).for_each(|(to, row)| _ = to.write_copy_of_slice(&(row[value] as i32).to_le_bytes())),
            ColumnType::Int64 => values.chunks_exact_mut(8).zip(rows()).for_each(|(to, row)| _ = to.write_copy_of_slice(&row[value].to_le_bytes())),
            ColumnType::Text => values.chunks_exact_mut(16).zip(rows()).for_each(|(to, row)| {
                to[..8].write_copy_of_slice(&row[value].to_le_bytes());
                to[8..].write_copy_of_slice(&row[value + 1].to_le_bytes());
            }),
        }
        if !self.valid.is_empty() {
            for (bit, row) in (self.first_bit + at..).zip(rows()) {
                self.valid[bit / 64] |= (is_present(row) as u64) << (bit % 64);
                self.found.has_nulls |= !is_present(row);
            }
        }
        if stored != ColumnType::Text {
            for row in rows().filter(|row| is_present(row)) {
                let number = number_of(row[value], ty);
                (self.found.min, self.found.max) = (self.found.min.min(number), self.found.max.max(number));
            }
        }
    }
}

pub struct MemoryTable {
    names: Vec<String>,
    /// `None` for those that nobody needs.
    columns: Vec<Option<MemoryColumn>>,
    /// These are known for the others as well.
    types: Vec<Type>,
    rows: usize,
    /// How much memory the strings take that it keeps.
    size_of_texts: usize,
}

impl MemoryTable {
    /// The result of a query, which has some of these columns, with these numbers.
    pub(crate) fn of_result(rows: Rows, outputs: &[usize], all: &[Type], threads: usize) -> Self {
        // With `LIMIT 0`, a query doesn't even run, so it has no columns.
        let mut table = MemoryTable::without_rows(if rows.columns().is_empty() { &[] } else { outputs }, all);
        table.add_rows(&rows.pieces().collect::<Vec<_>>(), rows.width(), rows.columns(), threads);
        let size = rows.size_of_texts();
        table.keep(rows.into_texts(), size);
        table
    }

    /// For the results of queries that have some of these columns.
    pub(crate) fn without_rows(outputs: &[usize], all: &[Type]) -> Self {
        let mut columns = vec![None; all.len()];
        outputs.iter().for_each(|number| columns[*number] = Some(MemoryColumn::new(all[*number], 0, std::iter::empty(), std::iter::empty())));
        MemoryTable { names: vec![], columns, types: all.to_vec(), rows: 0, size_of_texts: 0 }
    }

    /// Keeps the strings of rows for as long as the table.
    /// They take this many bytes, if they aren't counted elsewhere.
    pub(crate) fn keep(&mut self, texts: Arc<dyn Any + Send + Sync>, size: usize) {
        self.size_of_texts += size;
        self.columns.iter_mut().flatten().filter(|column| column.ty.is_text()).for_each(|column| column._texts.push(texts.clone()));
    }

    /// Adds rows at the end. They come in pieces, where each row has this many numbers. `places` are those of the columns that this table has.
    pub(crate) fn add_rows(&mut self, pieces: &[&[i64]], width: usize, places: &[OutputColumn], threads: usize) {
        let count = pieces.iter().map(|piece| piece.len() / width).sum::<usize>();
        let (before, rows) = (self.rows, self.rows + count);
        self.rows = rows;
        let mut columns: Vec<&mut MemoryColumn> = self.columns.iter_mut().flatten().collect();
        if count <= BATCH {
            return columns.iter_mut().zip(places).for_each(|(column, place)| column.add(pieces, width, *place));
        }
        // Parts end where the number of a row is a multiple of 64, so that no two of them write to the same number of bits.
        let first = before / MOVED;
        let range = |part: usize| before.max((first + part) * MOVED)..rows.min((first + part + 1) * MOVED);
        let parts = rows.div_ceil(MOVED) - first;
        let nothing = Found { min: i64::MAX, max: i64::MIN, has_nulls: false };
        let mut found = vec![vec![nothing; parts]; columns.len()];
        let words = |rows: &Range<usize>| rows.end.div_ceil(64) - rows.start / 64;
        let bits = |(column, place): (&&mut MemoryColumn, &OutputColumn)| if place.present.is_some() || column.valid.is_some() { vec![0u64; words(&(before..rows))] } else { vec![] };
        let mut valid: Vec<Vec<u64>> = columns.iter().zip(places).map(bits).collect();
        // Each task has a part of every column.
        let mut tasks: Vec<Vec<Part>> = (0..parts).map(|_| vec![]).collect();
        for ((column, valid), found) in columns.iter_mut().zip(&mut valid).zip(&mut found) {
            let width = column.ty.stored().width();
            column.values.truncate(before * width);
            column.values.reserve(bytes_for(rows, column.ty) - before * width);
            let (mut values, mut valid) = (&mut column.values.spare_capacity_mut()[..count * width], &mut valid[..]);
            for (number, (task, found)) in tasks.iter_mut().zip(found).enumerate() {
                let rows = range(number);
                let words = if valid.is_empty() { 0 } else { words(&rows) };
                let own = values.split_off_mut(..rows.len() * width).expect("there's room for all rows");
                let valid = valid.split_off_mut(..words).expect("there's a bit for each of them");
                task.push(Part { values: own, valid, first_bit: rows.start % 64, found });
            }
        }
        let starts: Vec<usize> = pieces.iter().scan(before, |next, piece| Some(std::mem::replace(next, *next + piece.len() / width))).collect();
        let run = |number: usize, mut parts: Vec<Part>| {
            let Range { start, end } = range(number);
            let mut row = start;
            let mut piece = starts.partition_point(|start| *start <= row) - 1;
            while row < end {
                let numbers = pieces[piece];
                let from = row - starts[piece];
                // Few enough that they stay in the cache until all columns have them.
                let count = (numbers.len() / width - from).min(end - row).min(BATCH);
                let part = &numbers[from * width..(from + count) * width];
                parts.iter_mut().zip(places).for_each(|(column, place)| column.fill(row - start, part, *place, width));
                row += count;
                piece += (from + count == numbers.len() / width) as usize;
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
        for ((column, valid), found) in columns.into_iter().zip(valid).zip(found) {
            // Every row was written.
            unsafe { column.values.set_len(rows * column.ty.stored().width()) };
            column.values.resize(bytes_for(rows, column.ty), 0);
            for found in found.iter().filter(|found| found.min <= found.max) {
                column.include(found.min);
                column.include(found.max);
            }
            column.rows = rows;
            let has_nulls = found.iter().any(|found| found.has_nulls);
            if !has_nulls && column.valid.is_none() {
                continue;
            }
            let all = column.valid.get_or_insert_with(|| ones(before));
            all.resize(rows.div_ceil(64) * 8, 0);
            all[before / 64 * 8..].as_chunks_mut::<8>().0.iter_mut().zip(&valid).for_each(|(all, new)| *all = (u64::from_le_bytes(*all) | new).to_le_bytes());
        }
    }

    /// How many bytes a row takes in the result of a query with some of these columns. Never none, so that there's always an end to how many rows can be stored.
    pub(crate) fn width_of(columns: &[usize], types: &[Type]) -> usize {
        columns.iter().map(|number| types[*number].stored().width() + 1).sum::<usize>().max(1)
    }

    /// The columns that it has, by their numbers.
    pub(crate) fn numbers(&self) -> Vec<usize> {
        (0..self.columns.len()).filter(|number| self.columns[*number].is_some()).collect()
    }

    /// How much memory it takes, including the room for more rows. As in [`Self::width_of`], a row takes at least one byte.
    pub(crate) fn bytes(&self) -> usize {
        let of = |column: &MemoryColumn| column.values.capacity() + column.valid.as_ref().map_or(0, Vec::capacity);
        self.columns.iter().flatten().map(of).sum::<usize>().max(self.rows) + self.size_of_texts
    }

    /// Some of its rows. They are only there until others are added.
    pub(crate) fn part(&self, rows: Range<usize>) -> LastRows {
        let mut bits = vec![];
        let columns = self.columns.iter().map(|column| {
            let Some(MemoryColumn { values, valid, ty, .. }) = column else { return StoredValues::NONE };
            let width = ty.stored().width();
            let valid = valid.as_ref().map(|valid| some_bits(valid, rows.clone())).filter(|valid| has_nulls(valid, rows.len()));
            let pointer = valid.as_ref().map_or(null(), |valid| valid.as_ptr());
            bits.extend(valid);
            StoredValues { values: ColumnBatch { values: values[rows.start * width..].as_ptr(), valid: pointer }, width }
        });
        LastRows { columns: columns.collect(), _valid: bits }
    }

    /// What a row has in each of the columns that are there.
    pub(crate) fn row(&self, number: usize) -> impl Iterator<Item = Value> {
        self.columns.iter().flatten().map(move |column| column.value(number))
    }

    pub(crate) fn len(&self) -> usize {
        self.rows
    }

    pub fn new(columns: Vec<(String, MemoryColumn)>) -> Self {
        Self::with_rows(columns.first().map_or(0, |(_, c)| c.rows), columns)
    }

    /// Without any columns, this is all that's known.
    pub(crate) fn with_rows(rows: usize, columns: Vec<(String, MemoryColumn)>) -> Self {
        assert!(columns.iter().all(|(_, c)| c.rows == rows), "all columns have the same length");
        let types = columns.iter().map(|(_, column)| column.ty).collect();
        let (names, columns) = columns.into_iter().map(|(name, column)| (name, Some(column))).unzip();
        MemoryTable { names, columns, types, rows, size_of_texts: 0 }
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
        Schema::new(&self.names, self.facts())
    }

    pub(crate) fn facts(&self) -> Facts {
        let column = |(ty, column): (&Type, &Option<MemoryColumn>)| match column {
            Some(column) => Column::new(*ty, Bounds { min: column.min, max: column.max, nullable: column.valid.is_some() }),
            None => Column::any(*ty, true),
        };
        Facts::exact(self.rows, self.types.iter().zip(&self.columns).map(column).collect())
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
        // Results of queries only have the columns that something needs. Reading another one would be about memory that isn't there.
        let missing = columns.columns.iter().find(|column| column.made.is_none() && column.comparison.is_none() && self.columns[column.number].is_none());
        assert!(missing.is_none(), "{missing:?} isn't in this result");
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
    run_morsel(stored, morsel.start / MORSEL, morsel, columns, sink, stop)
}

/// The same for a morsel of any size, with its number. It has to start at a multiple of 64 rows.
pub fn run_morsel(stored: &[StoredValues], number: usize, morsel: Range<usize>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
    let mut batch = MemoryBatch { stored, start: 0, rows: 0, functions: columns, results: columns.columns.iter().map(|_| Results::default()).collect() };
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
        Ok(ColumnBatch { values: self.functions.calculate(&mut self.results, column, stored.values.cast(), self.rows)?, ..stored })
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
        Ok(Some(ColumnBatch { values: self.functions.calculate(&mut self.results, column, texts.as_ptr(), rows.len())?, valid: null() }))
    }
}
