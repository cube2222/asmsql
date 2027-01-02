//! Tables in memory, for testing and for measuring queries without IO and decoding.

use crate::{
    Bounds, Column, Error, Facts, Result, Rows, Schema, Type,
    batch::{Columns, Results, TextKernels},
    chosen::ChosenRows,
    limit::QueryMemory,
    schedule::{Cancel, Stop},
    sink::{BATCH, Sink},
    spill::{Block, Rows as BlockRows, Spill, Store, TextsAt},
};
use compiler::{Bytes, ColumnBatch, ColumnType, Expr, OutputColumn, PipelineColumn, ROWS_PER_STEP, TEXT_SLACK, float_order};
use extension::{Chosen, sample};
use std::{any::Any, collections::BTreeMap, ops::Range, ptr::null, slice::from_raw_parts, sync::{Arc, Mutex}};

/// How many rows a thread takes at once. Columns have chunks of this size, so all values of a morsel are next to each other.
pub const MORSEL: usize = 128 * 1024;

/// Pieces with fewer rows than this are copied together before they are added to a table, because each one would take some extra time. There can be one for each row,
/// for example if they are the first ones of their groups.
const SMALL_PIECE: usize = BATCH / 8;

/// The numbers of a value, or `None` if it's null. Only strings have a second one.
pub type Value = Option<[i64; 2]>;

#[derive(Clone)]
pub struct MemoryColumn {
    ty: Type,
    rows: usize,
    /// All but the last one have [`MORSEL`] rows, unless the table has [stretches](MemoryTable::stretches). Only the first one can move when rows are added.
    chunks: Vec<Chunk>,
    /// The smallest and largest value, or the order of floats.
    min: i64,
    max: i64,
    /// Whether these are about any value. Without one, all bounds are right.
    has_bounds: bool,
    /// What the values point to, if they are strings.
    _texts: Vec<Arc<dyn Any + Send + Sync>>,
}

/// Some rows of a column.
#[derive(Clone, Default)]
pub struct Chunk {
    /// With room to read up to the next multiple of `ROWS_PER_STEP`, and [`TEXT_SLACK`] bytes after the last row.
    pub values: Vec<u8>,
    /// A bit for each row, set if it isn't null, or `None` if none are. Has whole groups of 64.
    valid: Option<Vec<u8>>,
    /// If the values are on disk instead. The bits never are.
    on_disk: Option<Block>,
}

/// Some rows that are next to each other, both in the table and in a chunk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stretch {
    /// The number of the first one in the table.
    pub first: usize,
    pub chunk: usize,
    /// The number of the first one in the chunk. That's a multiple of 64, so that there are whole words of bits.
    pub start: usize,
    pub rows: usize,
}

/// The smallest and largest number, or the order of floats, if there is any.
pub type Bounded = Option<(i64, i64)>;

pub fn wider(a: Bounded, b: Bounded) -> Bounded {
    [a, b].into_iter().flatten().reduce(|(min, max), (other_min, other_max)| (min.min(other_min), max.max(other_max)))
}

impl Chunk {
    /// Adds rows of a result after those that are there. `from` is where the column is in there. Returns their smallest and largest number, if there is one.
    pub fn add(&mut self, before: usize, rows: &[i64], width: usize, from: OutputColumn) -> Bounded {
        let OutputColumn { ty, value, present } = from;
        let (stored, count) = (ty.stored(), rows.len() / width);
        let (row, after) = (|| rows.chunks_exact(width), before + count);
        // There can be some room between two stretches.
        self.values.resize(before * stored.width(), 0);
        self.values.reserve(bytes_for(after, ty) - self.values.len());
        let room = &mut self.values.spare_capacity_mut()[..count * stored.width()];
        match stored {
            ColumnType::Int32 => room.chunks_exact_mut(4).zip(row()).for_each(|(to, row)| _ = to.write_copy_of_slice(&(row[value] as i32).to_le_bytes())),
            ColumnType::Int64 => room.chunks_exact_mut(8).zip(row()).for_each(|(to, row)| _ = to.write_copy_of_slice(&row[value].to_le_bytes())),
            ColumnType::Text => room.chunks_exact_mut(16).zip(row()).for_each(|(to, row)| {
                to[..8].write_copy_of_slice(&row[value].to_le_bytes());
                to[8..].write_copy_of_slice(&row[value + 1].to_le_bytes());
            }),
        }
        // All of them were written just now.
        unsafe { self.values.set_len(after * stored.width()) };
        self.values.resize(bytes_for(after, ty), 0);
        let is_present = |row: &&[i64]| present.is_none_or(|present| row[present] == 1);
        let has_nulls = present.is_some() && !row().all(|row| is_present(&row));
        if self.valid.is_some() || has_nulls {
            let valid = self.valid.get_or_insert_with(|| ones(before));
            valid.resize(after.div_ceil(64) * 8, 0);
            (before..).zip(row()).for_each(|(bit, row)| valid[bit / 8] |= (is_present(&row) as u8) << (bit % 8));
        }
        let widen = |(min, max): (i64, i64), row: &[i64]| {
            let number = number_of(row[value], ty);
            (min.min(number), max.max(number))
        };
        let (min, max) = match stored {
            ColumnType::Text => return None,
            _ if has_nulls => row().filter(is_present).fold((i64::MAX, i64::MIN), widen),
            _ => row().fold((i64::MAX, i64::MIN), widen),
        };
        (min <= max).then_some((min, max))
    }

    pub fn bytes(&self) -> usize {
        self.values.capacity() + self.valid.as_ref().map_or(0, Vec::capacity)
    }
}

impl Chunk {
    /// With room for as many rows as it can have. For tables with many rows, growing it step by step would copy each value once more.
    pub fn with_room(rows: usize, ty: Type) -> Chunk {
        Chunk { values: Vec::with_capacity(bytes_for(rows, ty)), ..Chunk::default() }
    }

    /// These rows of several chunks, next to each other.
    fn gathered(chunks: &[Chunk], stretches: &[Stretch], ty: Type) -> Chunk {
        let (width, rows) = (ty.stored().width(), stretches.iter().map(|stretch| stretch.rows).sum::<usize>());
        let mut values = Vec::with_capacity(bytes_for(rows, ty));
        stretches.iter().for_each(|Stretch { chunk, start, rows, .. }| values.extend_from_slice(&chunks[*chunk].values[start * width..(start + rows) * width]));
        values.resize(bytes_for(rows, ty), 0);
        let has_bits = stretches.iter().any(|stretch| chunks[stretch.chunk].valid.is_some());
        let valid = has_bits.then(|| {
            let mut bits = vec![0; rows.div_ceil(64) * 8];
            for Stretch { first, chunk, start, rows } in stretches {
                let is_present = |row: usize| chunks[*chunk].valid.as_ref().is_none_or(|valid| valid[(start + row) / 8] >> ((start + row) % 8) & 1 == 1);
                (0..*rows).for_each(|row| bits[(first + row) / 8] |= (is_present(row) as u8) << ((first + row) % 8));
            }
            bits
        });
        Chunk { values, valid, on_disk: None }
    }

    pub fn is_on_disk(&self) -> bool {
        self.on_disk.is_some()
    }

    /// Writes the values. Nobody needs their strings after that.
    ///
    /// # Safety
    /// The strings have to be there.
    pub unsafe fn write(&mut self, ty: Type, spill: &Spill) -> Result<()> {
        // With what comes after the last row, so that it can be read in whole steps again.
        let bytes = self.values.len() - TEXT_SLACK;
        let reservation = spill.memory().reserve_for_writing(bytes)?;
        let mut memory: Vec<u64> = Vec::with_capacity(bytes.div_ceil(8));
        unsafe { memory.as_mut_ptr().cast::<u8>().copy_from_nonoverlapping(self.values.as_ptr(), bytes) };
        self.on_disk = Some(unsafe { spill.write(vec![BlockRows { memory, bytes, reservation, texts: None }], texts_at(ty))? });
        self.values = vec![];
        Ok(())
    }
}

/// How the values of a column are written. Numbers with 32 bits come in pairs.
fn texts_at(ty: Type) -> TextsAt<'static> {
    if ty.is_text() { TextsAt { size: size_of::<Bytes>(), at: &[0] } } else { TextsAt { size: 8, at: &[] } }
}

/// The columns that a scan needs of chunks on disk. Each chunk is only there for as long as some of its morsels are left.
pub struct FromDisk<'a> {
    table: &'a MemoryTable,
    spill: Spill<'a>,
    columns: Vec<usize>,
    /// For each chunk, how many morsels are left, and what's there of it.
    chunks: Vec<Mutex<(usize, Option<Arc<Loaded<'a>>>)>>,
}

/// Some columns of a chunk, with their numbers.
type Loaded<'a> = Vec<(usize, BlockRows<'a>)>;

impl<'a> FromDisk<'a> {
    /// Reads a chunk, unless somebody has done that already. `None` if it's in memory.
    fn chunk(&self, number: usize) -> Result<Option<Arc<Loaded<'a>>>> {
        // If others need the same one, they wait here.
        let (_, loaded) = &mut *self.chunks[number].lock().unwrap();
        if loaded.is_none() {
            let of_column = |column: &usize| {
                let MemoryColumn { ty, chunks, .. } = self.table.columns[*column].as_ref()?;
                Some(self.spill.read_again(chunks[number].on_disk.as_ref()?, texts_at(*ty)).map(|rows| (*column, rows)))
            };
            let columns = self.columns.iter().filter_map(of_column).collect::<Result<Loaded>>()?;
            if columns.is_empty() {
                return Ok(None);
            }
            *loaded = Some(Arc::new(columns));
        }
        Ok(loaded.clone())
    }

    /// One of its morsels is done.
    fn done(&self, number: usize) {
        let (left, loaded) = &mut *self.chunks[number].lock().unwrap();
        *left -= 1;
        if *left == 0 {
            *loaded = None;
        }
    }
}

impl MemoryColumn {
    fn new(ty: Type, rows: usize, mut bytes: impl Iterator<Item = u8>, present: impl Iterator<Item = i64>) -> Self {
        let mut chunk = |rows: Range<usize>| {
            let mut values = Vec::with_capacity(bytes_for(rows.len(), ty));
            values.extend(bytes.by_ref().take(rows.len() * ty.stored().width()));
            values.resize(bytes_for(rows.len(), ty), 0);
            Chunk { values, ..Chunk::default() }
        };
        let chunks = morsels(rows).map(&mut chunk).collect();
        let range = |(min, max): (i64, i64), v: i64| (min.min(v), max.max(v));
        let present = present.map(|v| if ty.is_float() { float_order(v, ty.stored()) } else { v });
        let (min, max) = present.fold((i64::MAX, i64::MIN), range);
        let has_bounds = min <= max;
        let (min, max) = match ty {
            _ if ty.is_text() => Column::widest(ty),
            _ if has_bounds => (min, max),
            _ => (0, 0),
        };
        MemoryColumn { ty, rows, chunks, min, max, has_bounds, _texts: vec![] }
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
            Bytes::new(&bytes[start..at])
        };
        let views: Vec<Bytes> = values.iter().map(&mut view).collect();
        let numbers = views.iter().flat_map(|text| [text.first, text.rest]).flat_map(u64::to_le_bytes);
        let mut column = Self::new(ty, values.len(), numbers, std::iter::empty());
        column.set_valid(values.iter().map(|v| v.is_some()));
        column._texts = vec![Arc::new(bytes)];
        column
    }

    fn set_valid(&mut self, valid: impl Iterator<Item = bool>) {
        for (row, _) in valid.enumerate().filter(|(_, is_valid)| !is_valid) {
            let rows = MORSEL.min(self.rows - row / MORSEL * MORSEL);
            let bits = self.chunks[row / MORSEL].valid.get_or_insert_with(|| ones(rows));
            bits[row % MORSEL / 8] &= !(1 << (row % 8));
        }
    }

    fn is_nullable(&self) -> bool {
        self.chunks.iter().any(|chunk| chunk.valid.is_some())
    }

    /// Makes sure that the bounds include these numbers. Floats have the ones of their order.
    fn include(&mut self, (min, max): (i64, i64)) {
        (self.min, self.max) = if self.has_bounds { (self.min.min(min), self.max.max(max)) } else { (min, max) };
        self.has_bounds = true;
    }

    /// The value of a row of a chunk.
    fn value(&self, chunk: usize, row: usize) -> Value {
        let Chunk { values, valid, .. } = &self.chunks[chunk];
        if valid.as_ref().is_some_and(|valid| valid[row / 8] >> (row % 8) & 1 == 0) {
            return None;
        }
        let word = |at: usize| i64::from_le_bytes(values[at..at + 8].try_into().unwrap());
        Some(match self.ty.stored() {
            ColumnType::Int32 => [i32::from_le_bytes(values[row * 4..row * 4 + 4].try_into().unwrap()) as i64, 0],
            ColumnType::Int64 => [word(row * 8), 0],
            ColumnType::Text => [word(row * 16), word(row * 16 + 8)],
        })
    }

    /// The value in the first row as a constant.
    fn first(&self) -> Expr {
        match self.value(0, 0) {
            None => Expr::null(self.ty),
            Some([first, rest]) if self.ty.is_text() => {
                let text = Bytes { first: first as u64, rest: rest as u64 };
                Expr { ty: self.ty, ..Expr::text(unsafe { text.bytes() }) }
            }
            Some([number, _]) => Expr::constant(number, self.ty),
        }
    }

    fn stored(&self, chunk: usize) -> StoredValues {
        let Chunk { values, valid, .. } = &self.chunks[chunk];
        let values = ColumnBatch { values: values.as_ptr(), valid: valid.as_ref().map_or(null(), |valid| valid.as_ptr()) };
        StoredValues { values, width: self.ty.stored().width() }
    }
}

/// Some rows of a table that are next to each other, as if they were all of it.
pub struct LastRows {
    pub rows: usize,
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

    /// The same, as if there was nothing before it.
    fn after(self, start: usize) -> StoredValues {
        StoredValues { values: self.from(start), ..self }
    }
}

pub struct MemoryTable {
    names: Vec<String>,
    /// See [`Schema::composite`].
    composite: BTreeMap<usize, Type>,
    /// `None` for those that nobody needs.
    columns: Vec<Option<MemoryColumn>>,
    /// These are known for the others as well.
    types: Vec<Type>,
    rows: usize,
    /// If chunks have different lengths, because each thread has its own: where all rows are, in their order.
    stretches: Option<Vec<Stretch>>,
    /// If some of the chunks are on disk.
    on_disk: Option<Arc<Store>>,
    /// If a column with the number of each row isn't stored, which one that is.
    numbers: Option<usize>,
    /// How much memory the columns take, including the room for more rows, and their strings.
    bytes: usize,
    /// Whether there's one more column with the number of each row, which isn't stored. Results of queries don't have that.
    numbers_rows: bool,
}

impl MemoryTable {
    /// The result of a query, which has some of these columns, with these numbers.
    pub(crate) fn of_result(rows: Rows, outputs: &[usize], all: &[Type], threads: usize) -> Self {
        // With `LIMIT 0`, a query doesn't even run, so it has no columns.
        let mut table = MemoryTable::without_rows(if rows.columns().is_empty() { &[] } else { outputs }, all);
        table.add_rows(&rows.pieces().collect::<Vec<_>>(), rows.width(), rows.columns(), BATCH, threads);
        let size = rows.size_of_texts();
        table.keep(rows.into_texts(), size);
        table
    }

    /// The result of a statement, as a table for others.
    pub(crate) fn of_statement(rows: Rows, names: Vec<String>, threads: usize) -> Self {
        let composite = rows.types().iter().enumerate().filter(|(_, ty)| ty.is_composite()).map(|(number, ty)| (number, *ty)).collect();
        // Threads have usually made it already.
        let rows = match rows.into_table() {
            Ok(table) => return MemoryTable { names, composite, numbers_rows: true, ..table },
            Err(rows) => rows,
        };
        let types: Vec<Type> = rows.types().iter().flat_map(|ty| ty.stored_types()).collect();
        let outputs: Vec<usize> = (0..types.len()).collect();
        let is_empty = rows.columns().is_empty();
        let table = if is_empty { MemoryTable::without_rows(&outputs, &types) } else { MemoryTable::of_result(rows, &outputs, &types, threads) };
        MemoryTable { names, composite, numbers_rows: true, ..table }
    }

    pub(crate) fn bytes_on_disk(&self) -> u64 {
        self.on_disk.as_ref().map_or(0, |store| store.on_disk())
    }

    /// For the results of queries that have some of these columns.
    pub(crate) fn without_rows(outputs: &[usize], all: &[Type]) -> Self {
        let mut columns = vec![None; all.len()];
        outputs.iter().for_each(|number| columns[*number] = Some(MemoryColumn::new(all[*number], 0, std::iter::empty(), std::iter::empty())));
        MemoryTable { names: vec![], composite: BTreeMap::new(), columns, types: all.to_vec(), rows: 0, stretches: None, on_disk: None, numbers: None, bytes: 0, numbers_rows: false }
    }

    /// Made by several threads, each with chunks of its own. It has the columns with these numbers, and `columns` are their chunks and the bounds of their values. Each stretch comes with a number that
    /// says in which order they are. Up to `gathered` rows, everything is copied into a single chunk. With `on_disk`, some of the chunks are there.
    pub(crate) fn of_threads(outputs: &[usize], all: &[Type], columns: Vec<(Vec<Chunk>, Bounded)>, mut stretches: Vec<(usize, Stretch)>, gathered: usize, on_disk: Option<Arc<Store>>) -> Self {
        // Those with the same number are from the same thread, in their order.
        stretches.sort_by_key(|(number, _)| *number);
        let mut rows = 0;
        let with_first = |(_, stretch): (usize, Stretch)| {
            let first = rows;
            rows += stretch.rows;
            Stretch { first, ..stretch }
        };
        let stretches: Vec<Stretch> = stretches.into_iter().map(with_first).collect();
        // Then nobody has to go through many short stretches again and again.
        let is_small = rows <= gathered && on_disk.is_none();
        let mut table = MemoryTable::without_rows(outputs, all);
        for (number, (mut chunks, bounds)) in outputs.iter().zip(columns) {
            let column = table.columns[*number].as_mut().expect("it's one of these");
            if is_small {
                chunks = if rows == 0 { vec![] } else { vec![Chunk::gathered(&chunks, &stretches, column.ty)] };
            } else {
                // The last one of each thread can have much more room than rows.
                chunks.iter_mut().filter(|chunk| chunk.values.capacity() / 4 > chunk.values.len() / 3).for_each(|chunk| chunk.values.shrink_to_fit());
            }
            table.bytes += chunks.iter().map(Chunk::bytes).sum::<usize>();
            (column.rows, column.chunks) = (rows, chunks);
            bounds.into_iter().for_each(|bounds| column.include(bounds));
        }
        MemoryTable { rows, stretches: (!is_small).then_some(stretches), on_disk, ..table }
    }

    /// Keeps the strings of rows for as long as the table. They take this many bytes, if they aren't counted elsewhere.
    pub(crate) fn keep(&mut self, texts: Arc<dyn Any + Send + Sync>, size: usize) {
        self.bytes += size;
        self.columns.iter_mut().flatten().filter(|column| column.ty.is_text()).for_each(|column| column._texts.push(texts.clone()));
    }

    /// Adds rows at the end. They come in pieces, where each row has this many numbers. `places` are those of the columns that this table has.
    /// If they are at most `few`, there's a faster way.
    pub(crate) fn add_rows(&mut self, pieces: &[&[i64]], width: usize, places: &[OutputColumn], few: usize, threads: usize) {
        assert!(self.stretches.is_none(), "nothing is added to tables with uneven chunks");
        let (before, count) = (self.rows, pieces.iter().map(|piece| piece.len() / width).sum::<usize>());
        if count == 0 {
            return;
        }
        let (rows, first) = (before + count, before / MORSEL);
        self.rows = rows;
        // There can be millions of rounds with a few rows.
        if count <= few && rows <= (first + 1) * MORSEL {
            for (column, place) in self.columns.iter_mut().flatten().zip(places) {
                column.rows = rows;
                column.chunks.resize_with(first + 1, Chunk::default);
                self.bytes -= column.chunks[first].bytes();
                let mut at = before % MORSEL;
                for piece in pieces {
                    let range = column.chunks[first].add(at, piece, width, *place);
                    range.into_iter().for_each(|range| column.include(range));
                    at += piece.len() / width;
                }
                self.bytes += column.chunks[first].bytes();
            }
            return;
        }
        let starts: Vec<usize> = pieces.iter().scan(before, |next, piece| Some(std::mem::replace(next, *next + piece.len() / width))).collect();
        // Each task has a chunk of every column. It takes long to get much memory from the system, so all threads do that, each for its own chunks.
        let mut tasks: Vec<Vec<(&mut Chunk, OutputColumn, Bounded)>> = (first..rows.div_ceil(MORSEL)).map(|_| vec![]).collect();
        for (column, place) in self.columns.iter_mut().flatten().zip(places) {
            column.rows = rows;
            column.chunks.resize_with(rows.div_ceil(MORSEL), Chunk::default);
            self.bytes -= column.chunks[first].bytes();
            tasks.iter_mut().zip(&mut column.chunks[first..]).for_each(|(task, chunk)| task.push((chunk, *place, None)));
        }
        let run = |number: usize, chunks: &mut Vec<(&mut Chunk, OutputColumn, Bounded)>| {
            let start = number * MORSEL;
            let (mut row, end) = (before.max(start), rows.min(start + MORSEL));
            // The first one grows, because most tables are small. For all others, more rows may follow.
            let room = if number == 0 { end } else { MORSEL };
            chunks.iter_mut().for_each(|(chunk, place, _)| chunk.values.reserve(bytes_for(room, place.ty).saturating_sub(chunk.values.len())));
            let mut piece = starts.partition_point(|start| *start <= row) - 1;
            // Few enough rows that they stay in the cache until all columns have them.
            let mut add = |row: usize, rows: &[i64]| {
                for (chunk, place, range) in chunks.iter_mut() {
                    *range = wider(*range, chunk.add(row - start, rows, width, *place));
                }
            };
            // The last rows, if they came in small pieces.
            let mut gathered: Vec<i64> = vec![];
            while row < end {
                let (numbers, from) = (pieces[piece], row - starts[piece]);
                let count = (numbers.len() / width - from).min(end - row).min(BATCH);
                let part = &numbers[from * width..(from + count) * width];
                piece += (from + count == numbers.len() / width) as usize;
                let is_small = count < SMALL_PIECE;
                if is_small {
                    gathered.extend_from_slice(part);
                    row += count;
                }
                let waiting = gathered.len() / width;
                if waiting > 0 && (!is_small || waiting > BATCH - SMALL_PIECE || row == end) {
                    add(row - waiting, &gathered);
                    gathered.clear();
                }
                if !is_small {
                    add(row, part);
                    row += count;
                }
            }
        };
        if tasks.len() == 1 {
            run(first, &mut tasks[0]);
        } else {
            let threads = threads.min(tasks.len());
            let next = Mutex::new((first..).zip(&mut tasks));
            let work = || while let Some((number, chunks)) = { next.lock().unwrap().next() } { run(number, chunks) };
            std::thread::scope(|scope| {
                (1..threads).for_each(|_| _ = scope.spawn(work));
                work();
            });
        }
        // By column.
        let found: Vec<Vec<(Bounded, usize)>> = tasks.into_iter().map(|chunks| chunks.into_iter().map(|(chunk, _, range)| (range, chunk.bytes())).collect()).collect();
        for (number, column) in self.columns.iter_mut().flatten().enumerate() {
            for (range, bytes) in found.iter().map(|chunks| chunks[number]) {
                self.bytes += bytes;
                range.into_iter().for_each(|range| column.include(range));
            }
        }
    }

    /// Replaces the values of a column by the number of each row, which starts at 0.
    pub(crate) fn set_numbers(&mut self, number: usize) {
        let stretches: Vec<Stretch> = self.all_stretches().collect();
        let Some(column) = &mut self.columns[number] else { return };
        assert_eq!(column.ty.stored(), ColumnType::Int64, "that's how numbers of rows are stored");
        (column.min, column.max) = (0, (self.rows as i64 - 1).max(0));
        if self.on_disk.is_some() {
            // They are made whenever somebody reads them.
            self.numbers = Some(number);
            return;
        }
        for Stretch { first, chunk, start, rows } in stretches {
            let values = &mut column.chunks[chunk].values.as_chunks_mut().0[start..start + rows];
            (first as i64..).zip(values).for_each(|(number, value)| *value = number.to_le_bytes());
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
        self.bytes.max(self.rows)
    }

    /// Where all of its rows are.
    fn all_stretches(&self) -> impl Iterator<Item = Stretch> {
        let same = self.stretches.is_none().then(|| morsels(self.rows).enumerate().map(|(chunk, rows)| Stretch { first: rows.start, chunk, start: 0, rows: rows.len() }));
        same.into_iter().flatten().chain(self.stretches.iter().flatten().copied())
    }

    /// The one with this row.
    fn stretch_of(&self, row: usize) -> Stretch {
        match &self.stretches {
            Some(stretches) => stretches[stretches.partition_point(|stretch| stretch.first <= row) - 1],
            None => {
                let first = row / MORSEL * MORSEL;
                Stretch { first, chunk: row / MORSEL, start: 0, rows: MORSEL.min(self.rows - first) }
            }
        }
    }

    /// Some of its rows, as parts of chunks. They are only there until others are added.
    pub(crate) fn parts(&self, rows: Range<usize>) -> Vec<LastRows> {
        assert!(self.stretches.is_none(), "with uneven chunks, the number of a row doesn't say where it is");
        let part = |chunk: usize| {
            let (start, end) = (rows.start.max(chunk * MORSEL) % MORSEL, rows.end.min((chunk + 1) * MORSEL) - chunk * MORSEL);
            let mut bits = vec![];
            let columns = self.columns.iter().map(|column| {
                let Some(StoredValues { values, width }) = column.as_ref().map(|column| column.stored(chunk)) else { return StoredValues::NONE };
                let valid = column.as_ref().and_then(|column| column.chunks[chunk].valid.as_ref()).map(|valid| some_bits(valid, start..end)).filter(|valid| has_nulls(valid, end - start));
                let pointer = valid.as_ref().map_or(null(), |valid| valid.as_ptr());
                bits.extend(valid);
                StoredValues { values: ColumnBatch { values: values.values.wrapping_add(start * width), valid: pointer }, width }
            });
            LastRows { rows: end - start, columns: columns.collect(), _valid: bits }
        };
        (rows.start / MORSEL..rows.end.div_ceil(MORSEL)).map(part).collect()
    }

    /// What a row has in each of the columns that are there.
    pub(crate) fn row(&self, number: usize) -> impl Iterator<Item = Value> {
        let Stretch { first, chunk, start, .. } = self.stretch_of(number);
        self.columns.iter().flatten().map(move |column| column.value(chunk, start + number - first))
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
        let (names, columns): (Vec<String>, Vec<Option<MemoryColumn>>) = columns.into_iter().map(|(name, column)| (name, Some(column))).unzip();
        let bytes = columns.iter().flatten().flat_map(|column| &column.chunks).map(Chunk::bytes).sum();
        MemoryTable { names, composite: BTreeMap::new(), columns, types, rows, stretches: None, on_disk: None, numbers: None, bytes, numbers_rows: true }
    }

    /// The values as constants, if there's just one row. Not if one is NaN, because comparing a column with that constant could skip a part of a
    /// file that doesn't say that it has some.
    pub(crate) fn only_row(&self) -> Option<Vec<Expr>> {
        let is_nan = |column: &MemoryColumn| column.ty.is_float() && column.max > column.ty.stored().infinity();
        if self.rows != 1 || self.on_disk.is_some() || self.columns.iter().flatten().any(is_nan) {
            return None;
        }
        let value = |(column, ty): (&Option<MemoryColumn>, &Type)| column.as_ref().map_or(Expr::null(*ty), MemoryColumn::first);
        Some(self.columns.iter().zip(&self.types).map(value).chain(self.numbers_rows.then(|| Expr::constant(0, Type::Int64))).collect())
    }

    pub fn schema(&self) -> Schema {
        Schema { numbers_rows: self.numbers_rows, composite: self.composite.clone(), ..Schema::new(&self.names, self.facts()) }
    }

    pub(crate) fn facts(&self) -> Facts {
        let column = |(ty, column): (&Type, &Option<MemoryColumn>)| match column {
            Some(column) => Column::new(*ty, Bounds { min: column.min, max: column.max, nullable: column.is_nullable() }),
            None => Column::any(*ty, true),
        };
        let numbers = self.numbers_rows.then(|| Column::new(Type::Int64, Bounds::new(0, self.rows.max(1) as i64 - 1)));
        Facts::exact(self.rows, self.types.iter().zip(&self.columns).map(column).chain(numbers).collect())
    }

    /// The bytes of all values of a column with 64-bit numbers that are never null, in several pieces.
    pub(crate) fn whole_numbers(&self, column: usize) -> Vec<&[[u8; 8]]> {
        assert!(self.on_disk.is_none(), "places stay in memory");
        let Some(column) = &self.columns[column] else { return vec![] };
        self.all_stretches().map(|Stretch { chunk, start, rows, .. }| &column.chunks[chunk].values.as_chunks().0[start..start + rows]).collect()
    }

    /// The parts that threads work on, with their numbers. Leaves out the last ones if fewer rows are enough. They are smaller if somebody makes more rows of each one, see
    /// [`Scan::per_row`](compiler::Scan::per_row), but never from two chunks.
    pub(crate) fn morsels(&self, enough: Option<usize>, per_row: usize) -> impl Iterator<Item = (usize, Range<usize>)> {
        let (rows, size) = (self.rows.min(enough.unwrap_or(usize::MAX)), (MORSEL / per_row.min(MORSEL).next_power_of_two()).max(sample::WORD));
        let of_stretch = move |stretch: Stretch| {
            let end = rows.min(stretch.first + stretch.rows);
            (stretch.first..end).step_by(size).map(move |start| start..end.min(start + size))
        };
        self.all_stretches().take_while(move |stretch| stretch.first < rows).flat_map(of_stretch).enumerate()
    }

    /// Some rows from many places, with the numbers of the morsels that they are from.
    pub(crate) fn sample(&self) -> impl Iterator<Item = (usize, Range<usize>)> {
        let words = (self.rows / sample::PLACES).max(sample::ROWS) / sample::WORD;
        // Patterns in the data often repeat after a power of two, so an odd number is better.
        let words = if words * sample::WORD > 2 * sample::ROWS { words - (words + 1) % 2 } else { words };
        let place = |row: usize| {
            let stretch = self.stretch_of(row);
            let start = row - (row - stretch.first) % sample::WORD;
            let number = self.stretches.as_ref().map_or(stretch.chunk, |stretches| stretches.partition_point(|other| other.first < stretch.first));
            (number, start..(stretch.first + stretch.rows).min(start + sample::ROWS))
        };
        let mut places: Vec<(usize, Range<usize>)> = (0..self.rows).step_by(words * sample::WORD).take(sample::PLACES).map(place).collect();
        // Two of them can be in the same part of a short stretch.
        places.dedup_by_key(|(_, rows)| rows.start);
        places.into_iter()
    }

    /// For reading these morsels, if some of the chunks are on disk.
    pub(crate) fn from_disk<'a>(&'a self, columns: impl Iterator<Item = usize>, morsels: &[(usize, Range<usize>)], memory: &'a QueryMemory, stop: &Stop) -> Option<FromDisk<'a>> {
        let spill = Spill::of(self.on_disk.as_ref()?, memory, stop.cancel());
        let mut columns: Vec<usize> = columns.filter(|column| Some(*column) != self.numbers && *column < self.columns.len()).collect();
        columns.sort_unstable();
        columns.dedup();
        let mut left = vec![0; self.columns.iter().flatten().map(|column| column.chunks.len()).max().unwrap_or(0)];
        morsels.iter().for_each(|(_, rows)| left[self.stretch_of(rows.start).chunk] += 1);
        Some(FromDisk { table: self, spill, columns, chunks: left.into_iter().map(|left| Mutex::new((left, None))).collect() })
    }

    /// Passes on all rows in their order, some of them at a time. Their texts are only there meanwhile.
    pub(crate) fn in_parts<E: From<Error>>(&self, pass_on: impl FnMut(Rows) -> std::result::Result<(), E>) -> std::result::Result<(), E> {
        self.in_range(0..self.rows, pass_on)
    }

    /// The same for the rows in this range.
    pub(crate) fn in_range<E: From<Error>>(&self, wanted: Range<usize>, mut pass_on: impl FnMut(Rows) -> std::result::Result<(), E>) -> std::result::Result<(), E> {
        let (memory, cancel) = (QueryMemory::new(usize::MAX), Cancel::new());
        let morsels = self.all_stretches().map(|stretch| stretch.first.max(wanted.start)..(stretch.first + stretch.rows).min(wanted.end));
        let morsels: Vec<(usize, Range<usize>)> = morsels.filter(|rows| !rows.is_empty()).enumerate().collect();
        let from_disk = self.from_disk(0..self.columns.len(), &morsels, &memory, &Stop::new(&cancel));
        let (mut places, mut width) = (vec![], 0);
        for ty in &self.types {
            let value = if ty.is_text() { 2 } else { 1 };
            places.push(OutputColumn { ty: *ty, value: width, present: Some(width + value) });
            width += value + 1;
        }
        for (_, morsel) in morsels {
            let Stretch { chunk, start, first, .. } = self.stretch_of(morsel.start);
            let loaded = from_disk.as_ref().map(|from_disk| from_disk.chunk(chunk)).transpose()?.flatten();
            let mut numbers = vec![0; morsel.len() * width];
            for (number, (column, place)) in self.columns.iter().zip(&places).enumerate() {
                let StoredValues { values: ColumnBatch { values, valid }, .. } = self.stored(number, column, chunk, &loaded).after(start);
                let skipped = morsel.start - first;
                for (row, numbers) in numbers.chunks_exact_mut(width).enumerate() {
                    unsafe {
                        let row = skipped + row;
                        let is_there = valid.is_null() || *valid.add(row / 8) >> (row % 8) & 1 == 1;
                        numbers[place.value + if place.ty.is_text() { 2 } else { 1 }] = is_there as i64;
                        match place.ty.stored() {
                            // What's there for null can be anything.
                            _ if !is_there => {}
                            ColumnType::Int32 => numbers[place.value] = *values.cast::<i32>().add(row) as i64,
                            ColumnType::Int64 => numbers[place.value] = *values.cast::<i64>().add(row),
                            ColumnType::Text => numbers[place.value..][..2].copy_from_slice(&*values.cast::<[i64; 2]>().add(row)),
                        }
                    }
                }
            }
            pass_on(Rows::new(places.clone(), width, vec![numbers], vec![]))?;
            drop(loaded);
            from_disk.iter().for_each(|from_disk| from_disk.done(chunk));
        }
        Ok(())
    }

    /// The values of a column in a chunk, which may just have been loaded.
    fn stored(&self, number: usize, column: &Option<MemoryColumn>, chunk: usize, loaded: &Option<Arc<Loaded>>) -> StoredValues {
        let Some(column) = column else { return StoredValues::NONE };
        let mut stored = column.stored(chunk);
        if let Some((_, rows)) = loaded.iter().flat_map(|loaded| loaded.iter()).find(|(other, _)| *other == number) {
            stored.values.values = rows.memory.as_ptr().cast();
        }
        stored
    }

    /// Passes on the rows of a morsel, or of a part of one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run(&self, (number, morsel): (usize, Range<usize>), chosen: Option<&ChosenRows>, from_disk: Option<&FromDisk>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
        // Results of queries only have the columns that something needs. Reading another one would be about memory that isn't there.
        let read = || columns.columns.iter().filter(|column| !column.is_calculated(columns.columns));
        let is_number = |column: &PipelineColumn| self.numbers_rows && column.number == self.columns.len();
        let missing = read().find(|column| !is_number(column) && self.columns[column.number].is_none());
        assert!(missing.is_none(), "{missing:?} isn't in this result");
        let Stretch { first, chunk, start, rows } = self.stretch_of(morsel.start);
        // Whoever stops early doesn't need the rest of the chunks.
        let is_needed = !stop.is_stopped() && stop.needs(number) && chosen.is_none_or(|chosen| chosen.has_any(number..number + 1));
        let loaded = from_disk.filter(|_| is_needed).map(|from_disk| from_disk.chunk(chunk)).transpose()?.flatten();
        let mut stored: Vec<StoredValues> = self.columns.iter().enumerate().map(|(number, column)| self.stored(number, column, chunk, &loaded).after(start)).collect();
        let mut numbers: Vec<i64> = vec![];
        if read().any(|column| is_number(column) || Some(column.number) == self.numbers) {
            numbers.reserve(rows + ROWS_PER_STEP);
            numbers.extend((first..first + rows).map(|row| row as i64));
            let numbers = StoredValues { values: ColumnBatch { values: numbers.as_ptr().cast(), valid: null() }, width: size_of::<i64>() };
            match self.numbers {
                Some(column) => stored[column] = numbers,
                None => stored.push(numbers),
            }
        }
        if is_needed {
            run_some(&stored, number, morsel.start - first..morsel.end - first, chosen, columns, sink, stop)?;
        } else {
            sink.start_morsel(number);
            sink.end_morsel();
        }
        drop(loaded);
        from_disk.into_iter().for_each(|from_disk| from_disk.done(chunk));
        Ok(())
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
    run_some(stored, number, morsel, None, columns, sink, stop)
}

/// The same for only some of the rows.
fn run_some(stored: &[StoredValues], number: usize, morsel: Range<usize>, chosen: Option<&ChosenRows>, columns: &TextKernels, sink: &mut impl Sink, stop: &Stop) -> Result<()> {
    let mut chosen = chosen.map(|chosen| chosen.of_morsels(number..number + 1, columns.columns));
    let mut batch = MemoryBatch { stored, start: 0, rows: 0, functions: columns, results: columns.columns.iter().map(|_| Results::default()).collect() };
    sink.start_morsel(number);
    for start in morsel.clone().step_by(BATCH) {
        if stop.is_stopped() || !stop.needs(number) {
            break;
        }
        let rows = BATCH.min(morsel.end - start);
        (batch.start, batch.rows) = (start, rows);
        batch.results.iter_mut().for_each(Results::start_batch);
        match &mut chosen {
            Some(chosen) => unsafe { chosen.batch(start..start + rows, &mut batch, sink)? },
            None => unsafe { sink.batch(&mut batch, rows)? },
        }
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
        Ok(ColumnBatch { values: self.functions.calculate(&mut self.results, column, stored.values.cast(), self.rows, None)?, ..stored })
    }

    fn some(&mut self, column: usize, rows: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        let stored = self.stored(column);
        if self.functions.columns[column].function.is_none() || !stored.valid.is_null() {
            return Ok(None);
        }
        let texts = unsafe { from_raw_parts(stored.values.cast::<Bytes>(), self.rows) };
        let mut texts: Vec<Bytes> = rows.iter().map(|row| texts[*row as usize]).collect();
        // Functions can read some more.
        texts.reserve(TEXT_SLACK / size_of::<Bytes>());
        Ok(Some(ColumnBatch { values: self.functions.calculate(&mut self.results, column, texts.as_ptr(), rows.len(), Some(rows))?, valid: null() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Some numbers that look random.
    fn mixed(i: usize) -> usize {
        (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) as usize >> 20
    }

    /// Columns that are made at once. The first chunk has no nulls.
    #[test]
    fn columns_are_split_into_chunks() {
        let values: Vec<Option<i64>> = (0..2 * MORSEL + 500).map(|row| (row != MORSEL + 5 && row % 1000 != 999 || row < MORSEL).then_some(row as i64 * 3 - 7)).collect();
        let texts: Vec<Option<String>> = values.iter().map(|value| value.map(|value| format!("number {value}"))).collect();
        let table = MemoryTable::new(vec![("n".into(), MemoryColumn::nullable(Type::Int32, &values)), ("s".into(), MemoryColumn::text(&texts))]);
        for (row, (value, text)) in values.iter().zip(&texts).enumerate() {
            let own: Vec<Value> = table.row(row).collect();
            let own_text = own[1].map(|[first, rest]| {
                let text = Bytes { first: first as u64, rest: rest as u64 };
                unsafe { text.bytes() }.to_vec()
            });
            assert_eq!((own[0].map(|[number, _]| number), own_text), (*value, text.as_ref().map(|text| text.clone().into_bytes())), "row {row}");
        }
        assert!(table.facts().columns[..2].iter().all(|column| column.bounds.nullable));
    }

    #[test]
    fn rows_get_numbers() {
        let rows = MORSEL + 3;
        let mut table = MemoryTable::new(vec![("n".into(), MemoryColumn::int64(&vec![7; rows])), ("x".into(), MemoryColumn::int64(&vec![7; rows]))]);
        table.set_numbers(0);
        for row in [0, 1, MORSEL - 1, MORSEL, rows - 1] {
            assert_eq!(table.row(row).collect::<Vec<_>>(), [Some([row as i64, 0]), Some([7, 0])]);
        }
        assert_eq!(table.facts().of(0), Bounds::new(0, rows as i64 - 1));
    }

    /// Chunks of several threads, each with rows from anywhere in the table. Whatever reads them has to find the same as in a table that was made at once.
    #[test]
    fn stretches_have_an_order() {
        let ty = [Type::Int32, Type::Int64, Type::Text];
        let place = |ty: Type, value: usize, present: Option<usize>| OutputColumn { ty, value, present };
        let places = [place(ty[0], 0, Some(1)), place(ty[1], 2, None), place(ty[2], 3, None)];
        const WIDTH: usize = 5;
        let value = |row: usize| (row < 200_000 || mixed(row) % 4 > 0).then(|| mixed(row * 3) as i64 % 1000 - 500);
        let text = |row: usize| Bytes::new(format!("{}", row % 1000).as_bytes());
        for (threads, sizes) in [(1, [100, 3000, 64]), (3, [1, 70, 40_000]), (4, [5000, 128 * 1024, 1]), (2, [1, 1, 2])] {
            // Which rows each morsel has, and the thread that makes them.
            let (mut next, mut of_threads) = (0, vec![vec![]; threads]);
            for morsel in 0..if sizes[2] == 2 { 5000 } else { 60 } {
                let rows = next..next + sizes[mixed(morsel) % 3];
                next = rows.end;
                of_threads[mixed(morsel * 7) % threads].push((morsel, rows));
            }
            let (mut columns, mut stretches): (Vec<(Vec<Chunk>, Bounded)>, Vec<(usize, Stretch)>) = ((0..3).map(|_| (vec![], None)).collect(), vec![]);
            for morsels in &of_threads {
                let mut used = MORSEL;
                for (morsel, rows) in morsels {
                    let mut rows = rows.clone();
                    used = used.next_multiple_of(64);
                    while !rows.is_empty() {
                        if used == MORSEL {
                            columns.iter_mut().for_each(|(chunks, _)| chunks.push(Chunk::default()));
                            used = 0;
                        }
                        let some = rows.start..rows.end.min(rows.start + MORSEL - used).min(rows.start + BATCH);
                        let numbers: Vec<i64> = some.clone().flat_map(|row| {
                            let text = text(row);
                            [value(row).unwrap_or(7), value(row).is_some() as i64, row as i64 * 5, text.first as i64, text.rest as i64]
                        }).collect();
                        for ((chunks, bounds), place) in columns.iter_mut().zip(&places) {
                            *bounds = wider(*bounds, chunks.last_mut().unwrap().add(used, &numbers, WIDTH, *place));
                        }
                        stretches.push((*morsel, Stretch { first: 0, chunk: columns[0].0.len() - 1, start: used, rows: some.len() }));
                        used += some.len();
                        rows.start = some.end;
                    }
                }
            }
            let mut table = MemoryTable::of_threads(&[0, 1, 2], &ty, columns, stretches, MORSEL, None);
            assert_eq!((table.len(), table.stretches.is_none()), (next, next <= MORSEL), "sizes {sizes:?}");
            let expected = |row: usize| [value(row).map(|value| [value, 0]), Some([row as i64 * 5, 0]), Some([text(row).first as i64, text(row).rest as i64])];
            assert_eq!((0..next).find(|row| !table.row(*row).eq(expected(*row))), None, "sizes {sizes:?}");
            let bounds = |column: usize| table.facts().columns[column].bounds;
            let values = || (0..next).filter_map(value);
            assert_eq!((bounds(0).min, bounds(0).max, bounds(0).nullable), (values().min().unwrap(), values().max().unwrap(), (0..next).any(|row| value(row).is_none())));
            assert_eq!((bounds(1).min, bounds(1).max), (0, (next as i64 - 1) * 5));
            // Morsels have all rows in order, never from two chunks, and start at whole words of bits.
            for (enough, per_row) in [(None, 1), (Some(next / 2 + 1), 1), (None, 50)] {
                let mut before = 0;
                for (number, (own, rows)) in table.morsels(enough, per_row).enumerate() {
                    let stretch = table.stretch_of(rows.start);
                    assert!(own == number && rows.start == before && !rows.is_empty() && rows.end <= stretch.first + stretch.rows && (stretch.start + rows.start - stretch.first).is_multiple_of(64));
                    before = rows.end;
                }
                assert_eq!(before, enough.unwrap_or(next));
            }
            let numbers: Vec<i64> = table.whole_numbers(1).concat().into_iter().map(i64::from_le_bytes).collect();
            assert!(numbers.iter().copied().eq((0..next as i64).map(|row| row * 5)));
            assert!(table.sample().all(|(_, rows)| !rows.is_empty() && rows.end <= next));
            table.set_numbers(1);
            assert!((0..next).all(|row| table.row(row).nth(1).unwrap() == Some([row as i64, 0])));
        }
    }

    /// Adds rows in pieces of many sizes, and compares everything with a list of them. Chunks end at 128K rows.
    #[test]
    fn rows_are_added_to_chunks() {
        let types = [Type::Int32, Type::Int64, Type::Float64, Type::Text, Type::Int32];
        // The last one is never null, and nobody needs the one before it.
        let place = |ty: Type, value: usize, present: Option<usize>| OutputColumn { ty, value, present };
        let places = [place(types[0], 0, Some(1)), place(types[1], 2, Some(3)), place(types[2], 4, Some(5)), place(types[4], 8, None)];
        const WIDTH: usize = 9;
        // Nulls start at another row in each column, so some chunks have none.
        let value = |row: usize, column: usize| (row < [MORSEL + 77, 3, 2 * MORSEL, usize::MAX][column] || mixed(row + column) % 5 > 0).then(|| mixed(row * 7 + column) as i64 % 100_000 - 50_000);
        let number = |row: usize, column: usize| value(row, column).map(|value| if column == 2 { (value as f64 / 8.0).to_bits() as i64 } else { value });
        for (seed, sizes) in [[1, 2, 3], [1, 2, 3], [64, 5000, 1], [64, 5000, 1], [2048, 2049, 100_000], [300_000, 1, 40_000], [1, 0, 700]].into_iter().enumerate() {
            let mut table = MemoryTable::without_rows(&[0, 1, 2, 4], &types);
            let most = if sizes[2] == 3 { 5000 } else { 2 * MORSEL + 90_000 };
            // The last ones come in very many pieces.
            let many = if sizes[1] == 0 { 3000 } else { 0 };
            let mut next = 0;
            while next < most {
                let pieces: Vec<Vec<i64>> = (0..1 + many + mixed(next + seed) % 3).map(|piece| {
                    // Most of them are small.
                    let size = if many > 0 && piece % 50 > 0 { mixed(piece) % 2 } else { mixed(next + piece) % 3 };
                    let rows = next..next + sizes[size];
                    next = rows.end;
                    rows.flat_map(|row| {
                        let cells = [0, 1, 2].into_iter().flat_map(|column| [number(row, column).unwrap_or(-1), number(row, column).is_some() as i64]);
                        cells.chain([0, 0, number(row, 3).unwrap()]).collect::<Vec<_>>()
                    }).collect()
                }).collect();
                table.add_rows(&pieces.iter().map(|piece| &piece[..]).collect::<Vec<_>>(), WIDTH, &places, [0, BATCH][seed % 2], 3);
            }
            assert_eq!(table.len(), next);
            let same = |row: usize| table.row(row).eq((0..4).map(|column| number(row, column).map(|number| [number, 0])));
            assert_eq!((0..next).find(|row| !same(*row)), None, "sizes {sizes:?}");
            // What the planner relies on.
            for (column, at) in [0, 1, 2, 4].into_iter().enumerate() {
                let numbers = || (0..next).filter_map(|row| number(row, column)).map(|number| number_of(number, types[at]));
                let bounds = table.facts().columns[at].bounds;
                assert_eq!((bounds.min, bounds.max, bounds.nullable), (numbers().min().unwrap(), numbers().max().unwrap(), (0..next).any(|row| number(row, column).is_none())), "column {at}, sizes {sizes:?}");
            }
            let of_values: usize = [4, 8, 8, 4].iter().map(|width| width * next).sum();
            assert!((of_values..2 * of_values + 20 * MORSEL * 8).contains(&table.bytes()), "{} bytes for {of_values}", table.bytes());
            // Parts that start and end anywhere, also in different chunks.
            for i in 0..30 {
                let start = mixed(i * 31 + seed) % next;
                let rows = start..next.min(start + [1, 100, 5000, 150_000][i % 4]);
                let mut row = rows.start;
                for part in table.parts(rows.clone()) {
                    for own in 0..part.rows {
                        for (column, at) in [0, 1, 2, 4].into_iter().enumerate() {
                            let StoredValues { values: ColumnBatch { values, valid }, width } = part.columns()[at];
                            let is_valid = valid.is_null() || unsafe { *valid.add(own / 8) } >> (own % 8) & 1 == 1;
                            let found = is_valid.then(|| unsafe { if width == 4 { *values.cast::<i32>().add(own) as i64 } else { *values.cast::<i64>().add(own) } });
                            assert_eq!(found, number(row, column), "row {row} of {rows:?}, column {at}, sizes {sizes:?}");
                        }
                        row += 1;
                    }
                }
                assert_eq!(row, rows.end);
            }
        }
    }
}
