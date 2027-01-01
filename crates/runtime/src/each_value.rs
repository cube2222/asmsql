//! Calculates something for each value of the lists in a batch, such as `x + 1` for `list_transform(a, lambda x: x + 1)`. The values of all lists become a column for that, next to
//! their places and to columns with values of the row that each one is from. These go through the same code as any other table, also with a filter, and lists are made of the
//! results:
//!
//! ```text
//! lists       values   places   rows         results   lists
//! [7, 8]      7        1        0            8         [8, 9]
//! []      →   8        2        0       →    9     →   []
//! [NULL]      NULL     1        2            NULL      [NULL]
//! ```
//!
//! If many rows have the same list, it's only calculated [once](crate::repeats) for a batch.

use crate::{
    Error, Result,
    batch::{Batch, Columns, Filtering, Filters, Results, TextKernels, WorkBuffers},
    kernels::compile,
    limit::QueryMemory,
    repeats::Repeats,
    sink::{BATCH, BatchKernel, NO_STATE},
};
use backend::Kernel;
use compiler::{
    Bytes, ColumnBatch, ColumnType, EachValue, GroupState, ROWS_PER_STEP, RowValue, TEXT_SLACK, WorkSize,
    lists::{GatherFn, GatherState, count_of, gather, gathered_size},
    unnest::{UNNEST_SLACK, UnnestFn, UnnestState, unnest},
};
use std::{ptr::null, slice::{from_raw_parts, from_raw_parts_mut}, sync::OnceLock};

/// The code, which all threads share.
pub struct EachValueKernels<'a> {
    of: &'a EachValue,
    filters: Filters<'a>,
    /// Calculates what's in the new lists.
    kernel: BatchKernel<'a>,
    unnest: Kernel,
    /// The same for each of the others that's a list.
    beside: Vec<OnceLock<Kernel>>,
    /// Functions of the values, and of columns of the row.
    functions: TextKernels<'a>,
    gather: Kernel,
}

/// What a thread has.
pub struct EachValueBuffers<'a> {
    batch: Batch<'a>,
    lists: Vec<Bytes>,
    /// The next values: which row each one is from, the values, and which of them aren't null, first in bytes and then in bits.
    parents: Vec<u32>,
    values: Vec<u8>,
    present: Vec<u8>,
    valid: Vec<u8>,
    places: Vec<i64>,
    others: Others,
    beside: Beside,
    functions: Vec<Results>,
    found: Found,
    repeats: Repeats,
    /// Of the different rows, if many are the same.
    different: Vec<Bytes>,
}

/// Other lists of the same rows, whose values are needed at the same places. That's usual for the fields of a struct, as in `i.price * i.quantity`.
#[derive(Default)]
struct Beside {
    /// How many values the first list of each row has. The others are cut to that, or filled up with nulls.
    counts: Vec<u32>,
    lists: Vec<OtherList>,
}

#[derive(Default)]
struct OtherList {
    /// Those of all rows, once they are needed.
    lists: Vec<Bytes>,
    parents: Vec<u32>,
    values: Vec<u8>,
    present: Vec<u8>,
    valid: Vec<u8>,
}

/// What the new lists have, one after the other.
#[derive(Default)]
struct Found {
    /// Numbers, or texts.
    values: Vec<u64>,
    /// Which of them aren't null, in bytes. Only if there are nulls.
    present: Vec<u8>,
    has_nulls: bool,
    /// How many there are so far, and where those of each row end. 0 for rows that don't have any.
    count: usize,
    ends: Vec<u64>,
    /// The long texts of all batches but the last one, because that memory is used again.
    texts: Vec<Vec<u8>>,
    valid: Vec<u64>,
}

/// How many words are readable after the values, and bytes after those that say which ones aren't null.
pub const SLACK: usize = 16;

impl<'a> EachValueKernels<'a> {
    pub fn new(of: &'a EachValue, memory: &'a QueryMemory) -> Self {
        let kernel = BatchKernel::new(&of.values);
        EachValueKernels {
            filters: Filters::with_lookups(&of.scan, vec![], &[], kernel.reads.iter().copied(), Filtering::First, memory),
            kernel,
            unnest: compile(|| unnest(of.from, false)),
            beside: of.others.iter().map(|_| OnceLock::new()).collect(),
            functions: TextKernels::new(&of.scan.columns, memory),
            gather: compile(|| gather(of.to)),
            of,
        }
    }

    pub fn buffers(&'a self) -> EachValueBuffers<'a> {
        EachValueBuffers {
            batch: Batch::new(&self.filters, &self.of.scan.columns),
            lists: vec![],
            parents: vec![0; BATCH + UNNEST_SLACK],
            values: vec![0; (BATCH + UNNEST_SLACK) * self.of.from.stored().width()],
            present: vec![0; BATCH + UNNEST_SLACK],
            valid: vec![],
            places: vec![],
            others: Others::new(&self.of.others),
            beside: Beside { counts: vec![], lists: self.of.others.iter().map(|_| OtherList::default()).collect() },
            functions: self.of.scan.columns.iter().map(|_| Results::default()).collect(),
            found: Found::default(),
            repeats: Repeats::default(),
            different: vec![],
        }
    }

    /// Makes a new list for each of these rows, which are as [`EachValue::width`] says. A null list is an empty text.
    ///
    /// # Safety
    /// All texts in the rows have to be there, with [`TEXT_SLACK`] bytes after the last row, and there has to be room for the results.
    pub unsafe fn run(&'a self, rows: &[u64], buffers: &mut EachValueBuffers<'a>, results: *mut Bytes, work: &mut WorkBuffers) -> Result<()> {
        if unsafe { !buffers.repeats.find(rows, self.of.width) } {
            return unsafe { self.run_all(rows, buffers, results, work) };
        }
        let (repeats, mut different) = (std::mem::take(&mut buffers.repeats), std::mem::take(&mut buffers.different));
        different.resize(repeats.different().len() / self.of.width + TEXT_SLACK.div_ceil(size_of::<Bytes>()), Bytes::default());
        unsafe { self.run_all(repeats.different(), buffers, different.as_mut_ptr(), work)? };
        repeats.numbers().iter().enumerate().for_each(|(row, number)| unsafe { *results.add(row) = different[*number as usize] });
        (buffers.repeats, buffers.different) = (repeats, different);
        Ok(())
    }

    /// The same for each of them, also if they repeat.
    unsafe fn run_all(&'a self, rows: &[u64], buffers: &mut EachValueBuffers<'a>, results: *mut Bytes, work: &mut WorkBuffers) -> Result<()> {
        let EachValueBuffers { batch, lists, parents, values, present, valid, places, others, beside, functions, found, .. } = buffers;
        beside.counts.clear();
        beside.lists.iter_mut().for_each(|list| list.lists.clear());
        let count = rows.len() / self.of.width;
        let lists = if self.of.width == 2 { rows.as_ptr().cast() } else {
            lists.clear();
            lists.extend(rows.chunks_exact(self.of.width).map(|row| Bytes { first: row[0], rest: row[1] }));
            lists.resize(count + TEXT_SLACK.div_ceil(size_of::<Bytes>()), Bytes::default());
            lists.as_ptr()
        };
        found.start(count);
        let mut state = UnnestState {
            lists, rows: count, counts: null(), row: 0, done: 0, most: BATCH,
            parents: parents.as_mut_ptr(), values: values.as_mut_ptr(), present: present.as_mut_ptr(), has_nulls: 0,
        };
        let mut read = BATCH;
        while read == BATCH {
            let first = (state.row, state.done);
            state.has_nulls = 0;
            read = unsafe { self.unnest.function::<UnnestFn>()(&mut state) };
            if read == 0 {
                break;
            }
            let mut column = ColumnBatch { values: values.as_ptr(), valid: null() };
            if state.has_nulls != 0 {
                pack(&present[..read], valid);
                column.valid = valid.as_ptr();
            }
            functions.iter_mut().for_each(Results::start_batch);
            let mut source = Values { of: self.of, column, rows, parents: &parents[..read], first, places, others, kernels: self, beside, functions: &self.functions, results: functions };
            let left = unsafe { batch.start(&mut source, read, &NO_STATE)? };
            if left > 0 {
                let mut state = found.room(left, self.of.to, self.functions.memory);
                batch.with_columns(&mut source, &self.kernel.reads, |columns| unsafe { self.kernel.run(columns, left, false, &raw mut state) })?;
                found.add(left, &parents[..read], batch.left_rows());
                if read == BATCH && self.of.to.is_text() {
                    unsafe { found.keep_texts(left, self.functions.memory) };
                }
            }
            batch.end(left);
        }
        unsafe { found.lists(self, results, work) }
    }
}

impl Found {
    fn start(&mut self, rows: usize) {
        (self.count, self.has_nulls) = (0, false);
        self.ends.clear();
        self.ends.resize(rows, 0);
        // Their memory is used again.
        self.texts.iter_mut().for_each(Vec::clear);
    }

    /// Room for this many more, for the pipeline.
    fn room(&mut self, more: usize, ty: compiler::Type, memory: &QueryMemory) -> GroupState {
        let cells = ty.stored().width().div_ceil(8);
        let (before, start) = (self.values.capacity(), self.count * cells);
        self.values.resize(start + (more + ROWS_PER_STEP) * cells + SLACK, 0);
        memory.keep((self.values.capacity() - before) * size_of::<u64>());
        self.valid.clear();
        self.valid.resize(more.div_ceil(64), u64::MAX);
        GroupState { output: self.values[start..].as_mut_ptr().cast(), valid: self.valid.as_mut_ptr(), ..NO_STATE }
    }

    /// They're there now. `parents` has the rows of all values that were looked at, and `left` the numbers of those that are left among these.
    fn add(&mut self, more: usize, parents: &[u32], left: Option<&[u32]>) {
        let last = self.valid.last_mut().expect("there's at least one");
        // Only the bits of values that are there count.
        *last |= u64::MAX.checked_shl((more % 64) as u32).filter(|_| !more.is_multiple_of(64)).unwrap_or(0);
        if !self.has_nulls && self.valid.iter().any(|bits| *bits != u64::MAX) {
            self.has_nulls = true;
            self.present.clear();
            self.present.resize(self.count, 1);
        }
        if self.has_nulls {
            self.present.truncate(self.count);
            self.present.extend((0..more).map(|number| (self.valid[number / 64] >> (number % 64) & 1) as u8));
            self.present.resize(self.count + more + SLACK, 0);
        }
        let first = self.count as u64 + 1;
        match left {
            None => parents.iter().zip(first..).for_each(|(row, end)| self.ends[*row as usize] = end),
            Some(left) => left.iter().zip(first..).for_each(|(value, end)| self.ends[parents[*value as usize] as usize] = end),
        }
        self.count += more;
    }

    /// Copies the last texts, because the next ones take their place.
    unsafe fn keep_texts(&mut self, last: usize, memory: &QueryMemory) {
        let texts = unsafe { from_raw_parts_mut(self.values.as_mut_ptr().cast::<Bytes>(), self.count) };
        let new = &mut texts[self.count - last..];
        let size: usize = new.iter().filter(|text| text.has_address()).map(Bytes::len).sum();
        let mut kept = self.texts.iter().position(|kept| kept.is_empty() && kept.capacity() >= size + TEXT_SLACK).map(|number| self.texts.swap_remove(number)).unwrap_or_default();
        let before = kept.capacity();
        kept.reserve_exact(size + TEXT_SLACK);
        memory.keep(kept.capacity() - before);
        for text in new.iter_mut().filter(|text| text.has_address()) {
            let start = kept.len();
            kept.extend_from_slice(unsafe { text.bytes() });
            text.rest = kept[start..].as_ptr() as u64;
        }
        kept.resize(size + TEXT_SLACK, 0);
        self.texts.push(kept);
    }

    /// Makes a list for each row.
    unsafe fn lists(&mut self, kernels: &EachValueKernels, results: *mut Bytes, work: &mut WorkBuffers) -> Result<()> {
        let (of, mut last) = (kernels.of.to, 0);
        for end in &mut self.ends {
            last = last.max(*end);
            *end = last;
        }
        let texts = if of.is_text() { unsafe { from_raw_parts(self.values.as_ptr().cast::<Bytes>(), self.count) } } else { &[] };
        let size = |values: usize, texts: &[Bytes]| gathered_size(of, 1, values, texts.iter().map(Bytes::len).sum());
        if size(self.count, texts) > u32::MAX as usize {
            // Then it can be a single one.
            let mut start = 0;
            for end in self.ends.iter().map(|end| *end as usize) {
                if size(end - start, if of.is_text() { &texts[start..end] } else { &[] }) > u32::MAX as usize {
                    return Err(Error::ListTooLong);
                }
                start = end;
            }
        }
        let strings = gathered_size(of, self.ends.len(), self.count, texts.iter().map(Bytes::len).sum());
        let work = work.reserve(WorkSize { strings, ..WorkSize::default() }, kernels.functions.memory);
        // Without any values, there may not be any memory to read either.
        if self.values.is_empty() {
            self.values.resize(SLACK, 0);
        }
        let present = if self.has_nulls { self.present.as_ptr() } else { null() };
        let mut state = GatherState { values: self.values.as_ptr().cast(), present, ends: self.ends.as_ptr(), lists: self.ends.len(), results, strings: work.strings };
        unsafe { kernels.gather.function::<GatherFn>()(&mut state) };
        Ok(())
    }
}

/// Packs bytes that are 0 or 1 into bits.
pub fn pack(bytes: &[u8], bits: &mut Vec<u8>) {
    bits.clear();
    bits.extend(bytes.chunks(8).map(|bytes| bytes.iter().rev().fold(0, |byte, bit| byte << 1 | bit)));
    bits.resize(bytes.len().div_ceil(64) * 8, 0);
}

/// The columns that a lambda can use: the value, its place in the list, and values of the row.
struct Values<'b, 'a> {
    of: &'a EachValue,
    column: ColumnBatch,
    rows: &'b [u64],
    parents: &'b [u32],
    /// The row of the first one, and how many of its values came before.
    first: (usize, usize),
    places: &'b mut Vec<i64>,
    others: &'b mut Others,
    kernels: &'b EachValueKernels<'a>,
    beside: &'b mut Beside,
    functions: &'b TextKernels<'a>,
    results: &'b mut [Results],
}

impl Columns for Values<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        let values = match self.of.scan.columns[column].number {
            0 => self.column,
            1 => self.places(),
            number => self.others.column(number - 2, &self.of.others, self.rows, self.of.width, self.parents),
        };
        Ok(ColumnBatch { values: self.functions.calculate(self.results, column, values.values.cast(), self.parents.len(), None)?, ..values })
    }

    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }

    fn beside(&mut self, lists: usize, places: usize) -> Result<Option<ColumnBatch>> {
        let [lists, places] = [lists, places].map(|column| self.of.scan.columns[column].number);
        let Some(number) = lists.checked_sub(2).filter(|_| places == 1) else { return Ok(None) };
        let Some(of) = self.of.lists[number] else { return Ok(None) };
        let (width, at) = (self.of.width, self.of.others[number].at);
        let count = self.rows.len() / width;
        let Beside { counts, lists } = &mut *self.beside;
        if counts.is_empty() {
            counts.extend(self.rows.chunks_exact(width).map(|row| count_of(&Bytes { first: row[0], rest: row[1] })));
        }
        let OtherList { lists, parents, values, present, valid } = &mut lists[number];
        if lists.is_empty() {
            lists.extend(self.rows.chunks_exact(width).map(|row| Bytes { first: row[at], rest: row[at + 1] }));
            lists.resize(count + TEXT_SLACK.div_ceil(size_of::<Bytes>()), Bytes::default());
            parents.resize(BATCH + UNNEST_SLACK, 0);
            values.resize((BATCH + UNNEST_SLACK) * of.stored().width(), 0);
            present.resize(BATCH + UNNEST_SLACK, 0);
        }
        let mut state = UnnestState {
            lists: lists.as_ptr(), rows: count, counts: counts.as_ptr(), row: self.first.0, done: self.first.1, most: BATCH,
            parents: parents.as_mut_ptr(), values: values.as_mut_ptr(), present: present.as_mut_ptr(), has_nulls: 0,
        };
        let kernel = self.kernels.beside[number].get_or_init(|| compile(|| unnest(of, true)));
        let read = unsafe { kernel.function::<UnnestFn>()(&mut state) };
        assert_eq!(read, self.parents.len(), "they have as many as the first list");
        if state.has_nulls == 0 {
            return Ok(Some(ColumnBatch { values: values.as_ptr(), valid: null() }));
        }
        pack(&present[..read], valid);
        Ok(Some(ColumnBatch { values: values.as_ptr(), valid: valid.as_ptr() }))
    }
}

impl Values<'_, '_> {
    fn places(&mut self) -> ColumnBatch {
        let (mut last, mut place) = (self.first.0 as u32, self.first.1 as i64);
        self.places.clear();
        self.places.extend(self.parents.iter().map(|row| {
            place = if *row == last { place + 1 } else { 1 };
            last = *row;
            place
        }));
        self.places.resize(self.parents.len() + ROWS_PER_STEP, 0);
        ColumnBatch { values: self.places.as_ptr().cast(), valid: null() }
    }
}

/// Values of a row next to those of its list.
pub struct Others(Vec<(Vec<u64>, Vec<u8>)>);

impl Others {
    pub fn new(others: &[RowValue]) -> Others {
        Others(others.iter().map(|_| Default::default()).collect())
    }

    /// The column of one of them, given the rows, how many numbers each of these has, and which row each value is from.
    pub fn column(&mut self, number: usize, others: &[RowValue], rows: &[u64], width: usize, parents: &[u32]) -> ColumnBatch {
        let (RowValue { ty, at, present }, (values, valid)) = (others[number], &mut self.0[number]);
        let word = |row: &u32, at: usize| rows[*row as usize * width + at];
        values.clear();
        match ty {
            ColumnType::Int32 => {
                values.resize((parents.len() + ROWS_PER_STEP).div_ceil(2), 0);
                let narrow = unsafe { from_raw_parts_mut(values.as_mut_ptr().cast::<i32>(), parents.len()) };
                narrow.iter_mut().zip(parents).for_each(|(to, row)| *to = word(row, at) as i32);
            }
            ColumnType::Int64 => {
                values.extend(parents.iter().map(|row| word(row, at)));
                values.resize(parents.len() + ROWS_PER_STEP, 0);
            }
            ColumnType::Text => {
                values.extend(parents.iter().flat_map(|row| [word(row, at), word(row, at + 1)]));
                values.resize(2 * (parents.len() + ROWS_PER_STEP) + TEXT_SLACK / 8, 0);
            }
        }
        let bits = present.map_or(null(), |present| {
            valid.clear();
            valid.extend(parents.chunks(8).map(|rows| rows.iter().rev().fold(0, |byte, row| byte << 1 | word(row, present) as u8)));
            valid.resize(parents.len().div_ceil(64) * 8, 0);
            valid.as_ptr()
        });
        ColumnBatch { values: values.as_ptr().cast(), valid: bits }
    }
}
