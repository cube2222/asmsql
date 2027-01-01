//! `list_reduce`, which calculates a single value from a list: from the first two values, then from that result and the third value, and so on. Each step needs the one before, so
//! there's nothing to win within a list. Instead, all lists of a batch take the same step at the same time, and those that are done drop out:
//!
//! ```text
//! lists               step 1      step 2      step 3
//! [1, 2, 3, 4]        1 + 2       3 + 3       6 + 4
//! [5, 6]          →   5 + 6
//! [7, 8, 9]           7 + 8       15 + 9
//! ```

use crate::{
    Result,
    batch::{Batch, Columns, Filtering, Filters, Results, TextKernels},
    each_value::{Others, SLACK, pack},
    kernels::compile,
    limit::QueryMemory,
    sink::{BatchKernel, NO_STATE},
};
use backend::Kernel;
use compiler::{Bytes, ColumnBatch, ColumnType, Error, GroupState, ROWS_PER_STEP, ReduceList, TEXT_SLACK, Type, unnest::{UNNEST_SLACK, UnnestFn, UnnestState, unnest}};
use ::kernels::generate::lists::count_of;
use std::{ptr::null, slice::from_raw_parts_mut};

/// The code, which all threads share.
pub struct ReduceKernels<'a> {
    of: &'a ReduceList,
    filters: Filters<'a>,
    kernel: BatchKernel<'a>,
    unnest: Kernel,
    functions: TextKernels<'a>,
}

/// What a thread has.
pub struct ReduceBuffers<'a> {
    batch: Batch<'a>,
    lists: Vec<Bytes>,
    /// The values of all lists, one after the other, and where those of each row start.
    all: Column,
    parents: Vec<u32>,
    starts: Vec<usize>,
    /// The rows whose lists have more values, their results so far, and the next values.
    left: Vec<u32>,
    so_far: Column,
    values: Column,
    places: Vec<i64>,
    others: Others,
    functions: Vec<Results>,
    /// What the last step returned, and which of it isn't null.
    results: Vec<u64>,
    valid: Vec<u64>,
    /// The long texts of the results so far, and those of the last step. Then those of rows that are done.
    texts: [Vec<u8>; 2],
    done: Texts,
}

/// Values as generated code reads them.
struct Column {
    ty: ColumnType,
    memory: Vec<u64>,
    /// A byte for each value, which is 0 if it's null. Only if there are nulls.
    present: Vec<u8>,
    has_nulls: bool,
    bits: Vec<u8>,
}

impl Column {
    fn new(ty: Type) -> Self {
        Column { ty: ty.stored(), memory: vec![], present: vec![], has_nulls: false, bits: vec![] }
    }

    /// Makes room for so many values. They keep what's there already.
    fn make_room(&mut self, count: usize, memory: &QueryMemory) {
        let (words, before) = (((count + ROWS_PER_STEP) * self.ty.width() + TEXT_SLACK).div_ceil(8), self.memory.capacity() + self.present.capacity() / 8);
        if self.memory.len() < words {
            self.memory.resize(words, 0);
            self.present.resize(count + UNNEST_SLACK, 0);
        }
        memory.keep((self.memory.capacity() + self.present.capacity() / 8).saturating_sub(before) * 8);
    }

    /// A number, or the first half of a text and the other half.
    fn set(&mut self, number: usize, words: [u64; 2]) {
        debug_assert!((number + 1) * self.ty.width() <= self.memory.len() * 8);
        let start = self.memory.as_mut_ptr();
        unsafe {
            match self.ty {
                ColumnType::Int32 => start.cast::<u32>().add(number).write(words[0] as u32),
                ColumnType::Int64 => start.add(number).write(words[0]),
                ColumnType::Text => start.cast::<[u64; 2]>().add(number).write(words),
            }
        }
    }

    fn get(&self, number: usize) -> ([u64; 2], bool) {
        debug_assert!((number + 1) * self.ty.width() <= self.memory.len() * 8);
        let start = self.memory.as_ptr();
        let words = unsafe {
            match self.ty {
                ColumnType::Int32 => [start.cast::<i32>().add(number).read() as i64 as u64, 0],
                ColumnType::Int64 => [start.add(number).read(), 0],
                ColumnType::Text => start.cast::<[u64; 2]>().add(number).read(),
            }
        };
        (words, !self.has_nulls || self.present[number] == 1)
    }

    /// Takes over these values of another one of the same type, in this order.
    fn pick(&mut self, from: &Column, numbers: impl ExactSizeIterator<Item = usize> + Clone) {
        fn pick<T: Copy>(from: &Column, to: &mut Column, numbers: impl Iterator<Item = usize>) {
            let from = from.memory.as_ptr().cast::<T>();
            let to = to.memory.as_mut_ptr().cast::<T>();
            numbers.enumerate().for_each(|(place, number)| unsafe { to.add(place).write(from.add(number).read()) });
        }
        self.has_nulls = from.has_nulls;
        if from.has_nulls {
            numbers.clone().enumerate().for_each(|(place, number)| self.present[place] = from.present[number]);
        }
        match self.ty {
            ColumnType::Int32 => pick::<u32>(from, self, numbers),
            ColumnType::Int64 => pick::<u64>(from, self, numbers),
            ColumnType::Text => pick::<[u64; 2]>(from, self, numbers),
        }
    }

    fn batch(&mut self, count: usize) -> ColumnBatch {
        if self.has_nulls {
            pack(&self.present[..count], &mut self.bits);
        }
        ColumnBatch { values: self.memory.as_ptr().cast(), valid: if self.has_nulls { self.bits.as_ptr() } else { null() } }
    }
}

/// Long texts that stay until the next batch.
#[derive(Default)]
struct Texts {
    used: Vec<Vec<u8>>,
    unused: Vec<Vec<u8>>,
}

impl Texts {
    fn keep(&mut self, text: Bytes, memory: &QueryMemory) -> Bytes {
        const LEAST: usize = 1 << 16;
        if !text.has_address() {
            return text;
        }
        let needed = text.len() + TEXT_SLACK;
        if self.used.last().is_none_or(|last| last.capacity() - last.len() < needed) {
            let found = self.unused.iter().position(|unused| unused.capacity() >= needed);
            self.used.push(found.map(|number| self.unused.swap_remove(number)).unwrap_or_else(|| {
                memory.keep(needed.max(LEAST));
                Vec::with_capacity(needed.max(LEAST))
            }));
        }
        let to = self.used.last_mut().expect("there's one by now");
        let start = to.len();
        to.extend_from_slice(unsafe { text.bytes() });
        let kept = Bytes::new(&to[start..]);
        to.extend([0; TEXT_SLACK]);
        kept
    }

    fn start_batch(&mut self) {
        self.used.iter_mut().for_each(Vec::clear);
        self.unused.append(&mut self.used);
    }
}

impl<'a> ReduceKernels<'a> {
    pub fn new(of: &'a ReduceList, memory: &'a QueryMemory) -> Self {
        let kernel = BatchKernel::new(&of.values);
        let filters = Filters::with_lookups(&of.scan, vec![], &[], kernel.reads.iter().copied(), Filtering::First, memory);
        ReduceKernels { filters, kernel, unnest: compile(|| unnest(of.from, false)), functions: TextKernels::new(&of.scan.columns, memory), of }
    }

    pub fn buffers(&'a self) -> ReduceBuffers<'a> {
        let ReduceList { from, to, others, scan, .. } = self.of;
        ReduceBuffers {
            batch: Batch::new(&self.filters, &scan.columns),
            lists: vec![],
            all: Column::new(*from),
            parents: vec![],
            starts: vec![],
            left: vec![],
            so_far: Column::new(*to),
            values: Column::new(*from),
            places: vec![],
            others: Others::new(others),
            functions: scan.columns.iter().map(|_| Results::default()).collect(),
            results: vec![],
            valid: vec![],
            texts: Default::default(),
            done: Texts::default(),
        }
    }

    /// Calculates a value for each of these rows, which are as [`ReduceList::width`] says. Those whose list isn't null have a bit in `valid`, and it's removed if the result is null.
    ///
    /// # Safety
    /// All texts in the rows have to be there, with [`TEXT_SLACK`] bytes after the last row, and there has to be room for the results.
    pub unsafe fn run(&'a self, rows: &[u64], buffers: &mut ReduceBuffers<'a>, results: *mut u8, valid: *mut u64) -> Result<()> {
        let ReduceBuffers { batch, lists, all, parents, starts, left, so_far, values, places, others, functions, results: next, valid: is_next_valid, texts, done } = buffers;
        let ReduceList { to, width, ref start, .. } = *self.of;
        let (memory, cells, count) = (self.functions.memory, to.stored().width().div_ceil(8), rows.len() / width);

        lists.clear();
        lists.extend(rows.chunks_exact(width).map(|row| Bytes { first: row[0], rest: row[1] }));
        starts.clear();
        starts.push(0);
        starts.extend(lists.iter().scan(0, |end, list| {
            *end += count_of(list) as usize;
            Some(*end)
        }));
        lists.resize(count + TEXT_SLACK.div_ceil(size_of::<Bytes>()), Bytes::default());
        all.make_room(starts[count] + UNNEST_SLACK, memory);
        parents.resize(parents.len().max(starts[count] + UNNEST_SLACK), 0);
        let mut state = UnnestState {
            lists: lists.as_ptr(), rows: count, counts: null(), row: 0, done: 0, most: starts[count] + 1,
            parents: parents.as_mut_ptr(), values: all.memory.as_mut_ptr().cast(), present: all.present.as_mut_ptr(), has_nulls: 0,
        };
        unsafe { self.unnest.function::<UnnestFn>()(&mut state) };
        all.has_nulls = state.has_nulls != 0;

        done.start_batch();
        let mut finish = |row: usize, value: [u64; 2], is_there: bool| unsafe {
            if !is_there {
                *valid.add(row / 64) &= !(1 << (row % 64));
            }
            match to.stored() {
                ColumnType::Int32 => results.cast::<i32>().add(row).write(value[0] as i32),
                ColumnType::Int64 => results.cast::<u64>().add(row).write(value[0]),
                ColumnType::Text => results.cast::<Bytes>().add(row).write(done.keep(Bytes { first: value[0], rest: value[1] }, memory)),
            }
        };
        left.clear();
        so_far.make_room(count, memory);
        values.make_room(count, memory);
        so_far.has_nulls = true;
        let first = start.is_none() as usize;
        for row in 0..count {
            if unsafe { *valid.add(row / 64) } >> (row % 64) & 1 == 0 {
                finish(row, [0; 2], false);
                continue;
            }
            let len = starts[row + 1] - starts[row];
            let (value, is_there) = match start {
                Some(start) => ([0, 1].map(|word| rows[row * width + start.at + word.min(cells - 1)]), start.present.is_none_or(|present| rows[row * width + present] == 1)),
                None if len == 0 => return Err(Error::NoResult("`list_reduce` of an empty list needs a value to start with".into()).into()),
                None => all.get(starts[row]),
            };
            if len == first {
                finish(row, value, is_there);
            } else {
                so_far.set(left.len(), value);
                so_far.present[left.len()] = is_there as u8;
                left.push(row as u32);
            }
        }

        for number in first.. {
            let count = left.len();
            if count == 0 {
                break;
            }
            values.pick(all, left.iter().map(|row| starts[*row as usize] + number));
            places.clear();
            places.resize(count + ROWS_PER_STEP, number as i64 + 1);
            functions.iter_mut().for_each(Results::start_batch);
            next.resize(next.len().max((count + ROWS_PER_STEP) * cells + SLACK), 0);
            is_next_valid.clear();
            is_next_valid.resize(count.div_ceil(64), u64::MAX);
            let mut state = GroupState { output: next.as_mut_ptr().cast(), valid: is_next_valid.as_mut_ptr(), ..NO_STATE };
            let known = [so_far.batch(count), values.batch(count), ColumnBatch { values: places.as_ptr().cast(), valid: null() }];
            let mut source = Step { of: self.of, known, rows, left, others, functions: &self.functions, results: functions };
            unsafe { batch.start(&mut source, count, &NO_STATE)? };
            batch.with_columns(&mut source, &self.kernel.reads, |columns| unsafe { self.kernel.run(columns, count, false, &raw mut state) })?;
            batch.end(count);

            // The texts so far aren't needed anymore, so the new ones can take their place.
            texts.swap(0, 1);
            if to.is_text() {
                let new = unsafe { from_raw_parts_mut(next.as_mut_ptr().cast::<Bytes>(), count) };
                let size: usize = new.iter().filter(|text| text.has_address()).map(|text| text.len() + TEXT_SLACK).sum();
                let to = &mut texts[0];
                let before = to.capacity();
                to.clear();
                to.reserve(size);
                memory.keep(to.capacity() - before);
                for text in new.iter_mut().filter(|text| text.has_address()) {
                    let start = to.len();
                    to.extend_from_slice(unsafe { text.bytes() });
                    text.rest = to[start..].as_ptr() as u64;
                    to.extend([0; TEXT_SLACK]);
                }
            }
            let is_all = |(word, bits): (usize, &u64)| bits | u64::MAX.checked_shl((count - word * 64) as u32).unwrap_or(0) == u64::MAX;
            so_far.has_nulls = !is_next_valid.iter().enumerate().all(is_all);
            let mut more = 0;
            for place in 0..count {
                let (row, value) = (left[place] as usize, [0, 1].map(|word| next[place * cells + word.min(cells - 1)]));
                let is_there = is_next_valid[place / 64] >> (place % 64) & 1 == 1;
                if starts[row + 1] - starts[row] > number + 1 {
                    so_far.set(more, value);
                    so_far.present[more] = is_there as u8;
                    left[more] = row as u32;
                    more += 1;
                } else {
                    finish(row, value, is_there);
                }
            }
            left.truncate(more);
        }
        Ok(())
    }
}

/// The columns that a step can use: the result so far, the next value, its place in the list, and values of the row.
struct Step<'b, 'a> {
    of: &'a ReduceList,
    known: [ColumnBatch; 3],
    rows: &'b [u64],
    left: &'b [u32],
    others: &'b mut Others,
    functions: &'b TextKernels<'a>,
    results: &'b mut [Results],
}

impl Columns for Step<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        let number = self.of.scan.columns[column].number;
        let values = match self.known.get(number) {
            Some(values) => *values,
            None => self.others.column(number - self.known.len(), &self.of.others, self.rows, self.of.width, self.left),
        };
        Ok(ColumnBatch { values: self.functions.calculate(self.results, column, values.values.cast(), self.left.len(), None)?, ..values })
    }

    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }
}
