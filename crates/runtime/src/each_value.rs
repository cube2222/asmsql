//! Calculates something for each value of the lists in a batch, such as a cast from `INTEGER[]` to `TEXT[]`. The values of all lists become a column for that, which
//! goes through the same code as any other one, and the results are put together to lists again:
//!
//! ```text
//! [7, 8]              7          '7'          ['7', '8']
//! []          →       8     →    '8'     →    []
//! [NULL]              NULL       NULL         [NULL]
//! ```

use crate::{
    Error, Result,
    batch::{Batch, Columns, Filtering, Filters, Results, TextKernel, TextKernels, WorkBuffers},
    joins::KeyKernel,
    kernels::compile,
    limit::QueryMemory,
    sink::{BATCH, NO_STATE},
};
use backend::Kernel;
use compiler::{ColumnBatch, EachValue, ListFunction, ROWS_PER_STEP, TEXT_SLACK, Text, TextFunction, lists::ListKind, unnest::{UNNEST_SLACK, UnnestFn, UnnestState, unnest}};
use std::{ptr::null, sync::OnceLock};

/// The code, which all threads share.
pub struct EachValueKernels<'a> {
    of: &'a EachValue,
    filters: Filters<'a>,
    items: KeyKernel<'a>,
    unnest: Kernel,
    /// Functions of the values.
    functions: TextKernels<'a>,
    /// Puts items together.
    function: TextFunction,
    to_lists: Kernel,
    other: OnceLock<Kernel>,
}

/// What a thread has.
pub struct EachValueBuffers<'a> {
    batch: Batch<'a>,
    parents: Vec<u32>,
    values: Vec<u8>,
    present: Vec<u8>,
    valid: Vec<u8>,
    keys: Vec<i64>,
    numbers: Vec<u32>,
    results: Vec<Results>,
    /// The items of all rows, and where those of each row end.
    items: Vec<u8>,
    ends: Vec<usize>,
    texts: Vec<Text>,
}

impl<'a> EachValueKernels<'a> {
    pub fn new(of: &'a EachValue, memory: &'a QueryMemory) -> Self {
        let items = KeyKernel::new(&of.items);
        let function = TextFunction::List(ListFunction { of: of.to, kind: ListKind::OfItems });
        EachValueKernels {
            filters: Filters::with_lookups(&of.scan, vec![], &[], items.reads().iter().copied(), Filtering::First, memory),
            items,
            unnest: compile(|| unnest(of.from, false)),
            functions: TextKernels::new(&of.scan.columns, memory),
            to_lists: compile(|| function.generate()),
            function,
            other: OnceLock::new(),
            of,
        }
    }

    pub fn buffers(&'a self) -> EachValueBuffers<'a> {
        EachValueBuffers {
            batch: Batch::new(&self.filters, &self.of.scan.columns),
            parents: vec![0; BATCH + UNNEST_SLACK],
            values: vec![0; (BATCH + UNNEST_SLACK) * self.of.from.stored().width()],
            present: vec![0; BATCH + UNNEST_SLACK],
            valid: vec![],
            keys: vec![],
            numbers: vec![0; BATCH + ROWS_PER_STEP],
            results: self.of.scan.columns.iter().map(|_| Results::default()).collect(),
            items: vec![],
            ends: vec![],
            texts: vec![],
        }
    }

    /// Makes a new list for each of these. Those that are null are empty texts.
    ///
    /// # Safety
    /// All lists have to be there, with [`TEXT_SLACK`] bytes after the last one, and there has to be room for the results.
    pub unsafe fn run(&'a self, lists: &[Text], buffers: &mut EachValueBuffers<'a>, results: *mut Text, work: &mut WorkBuffers) -> Result<()> {
        let EachValueBuffers { batch, parents, values, present, valid, keys, numbers, results: of_functions, items, ends, texts } = buffers;
        items.clear();
        ends.clear();
        let mut state = UnnestState {
            lists: lists.as_ptr(), rows: lists.len(), counts: null(), row: 0, done: 0, most: BATCH,
            parents: parents.as_mut_ptr(), values: values.as_mut_ptr(), present: present.as_mut_ptr(), has_nulls: 0,
        };
        let mut count = BATCH;
        while count == BATCH {
            state.has_nulls = 0;
            count = unsafe { self.unnest.function::<UnnestFn>()(&mut state) };
            if count == 0 {
                break;
            }
            let mut column = ColumnBatch { values: values.as_ptr(), valid: null() };
            if state.has_nulls != 0 {
                valid.clear();
                valid.extend(present[..count].chunks(8).map(|bits| bits.iter().rev().fold(0, |byte, bit| byte << 1 | bit)));
                valid.resize(count.div_ceil(64) * 8, 0);
                column.valid = valid.as_ptr();
            }
            of_functions.iter_mut().for_each(Results::start_batch);
            let mut source = Values { column, count, functions: &self.functions, results: of_functions };
            unsafe { batch.start(&mut source, count, &NO_STATE)? };
            batch.with_columns(&mut source, self.items.reads(), |columns| unsafe { self.items.run(columns, count, numbers, keys) })?;
            batch.end(count);
            let before = items.capacity();
            for (parent, text) in parents[..count].iter().zip(keys.chunks_exact(2)) {
                ends.resize(*parent as usize, items.len());
                let text = Text { first: text[0] as u64, rest: text[1] as u64 };
                items.extend_from_slice(unsafe { text.bytes() });
            }
            self.functions.memory.keep(items.capacity() - before);
        }
        ends.resize(lists.len(), items.len());
        items.resize(items.len() + TEXT_SLACK, 0);
        texts.clear();
        let mut start = 0;
        for end in &*ends {
            if u32::try_from(end - start).is_err() {
                return Err(Error::ListTooLong);
            }
            texts.push(Text::new(&items[start..*end]));
            start = *end;
        }
        texts.resize(lists.len() + TEXT_SLACK.div_ceil(size_of::<Text>()), Text::default());
        let kernel = TextKernel::new(&self.function, &self.to_lists, &self.other, self.functions.memory);
        unsafe { kernel.run(texts.as_ptr(), lists.len(), results.cast(), work) }
    }
}

/// The values as the only column of a table, or functions of them.
struct Values<'b, 'a> {
    column: ColumnBatch,
    count: usize,
    functions: &'b TextKernels<'a>,
    results: &'b mut [Results],
}

impl Columns for Values<'_, '_> {
    fn all(&mut self, number: usize) -> Result<ColumnBatch> {
        let Values { column, count, functions, results } = self;
        Ok(ColumnBatch { values: functions.calculate(results, number, column.values.cast(), *count)?, ..*column })
    }

    fn some(&mut self, _: usize, _: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }
}
