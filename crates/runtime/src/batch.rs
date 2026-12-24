//! Batches of a table. Their columns are only read when something needs them, and if few rows are left after
//! filtering, only for these.

use crate::{
    Result,
    kernels::{compile, decode},
    sink::{BATCH, BatchKernel},
};
use backend::Kernel;
use compiler::{ColumnBatch, ColumnType, Decoder, GroupState, OverTable, PipelineColumn, Pipelines, ROWS_PER_STEP, TextFn};
use std::{
    ptr::null,
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
};

/// Where a batch comes from. Columns are numbered as in [`Pipelines::columns`], and nothing is read twice.
pub trait Columns {
    /// A column in all rows of the batch.
    fn all(&mut self, column: usize) -> ColumnBatch;

    /// Only in some of its rows, which are next to each other in the result. `None` if it isn't faster than reading all of
    /// them. After the numbers of the rows come 7 more that are 0.
    fn some(&mut self, column: usize, rows: &[u32]) -> Option<ColumnBatch>;
}

/// The functions of text that a query needs. Each one is only generated once.
pub struct TextKernels<'a> {
    pub columns: &'a [PipelineColumn],
    kernels: Vec<OnceLock<Kernel>>,
}

impl<'a> TextKernels<'a> {
    pub fn new(columns: &'a [PipelineColumn]) -> Self {
        TextKernels { columns, kernels: columns.iter().map(|_| OnceLock::new()).collect() }
    }

    /// The function that takes the place of a column, if there is one.
    pub fn get(&self, column: usize) -> Option<TextFn> {
        let function = self.columns[column].function.as_ref()?;
        Some(unsafe { self.kernels[column].get_or_init(|| compile(|| function.generate())).function() })
    }
}

/// How rows are filtered. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Filtering {
    /// Each thread decides, going by how many rows were left before.
    Adaptive,
    /// Always finds the rows that are left before it reads other columns.
    First,
    /// Never does.
    Together,
}

/// If at least one in this many rows is left, it's better to filter them together with everything else. A thread also
/// does so at first, until batches have no rows left at all. Reading only some of the values isn't much faster, but not
/// reading any is.
const MANY_LEFT: usize = 8;

/// How many batches without any rows left it takes until filtering first pays off, because it needs more kernels.
const ENOUGH_EMPTY: usize = 32;

/// If fewer than one in this many rows pass a filter, the version of the code for that is better for the next batch. If
/// one in 10 rows passes, it's slower.
const FEW_PASS: usize = 64;

/// The filters of a query, which all threads share.
pub struct Filters<'a> {
    kernels: Vec<BatchKernel<'a>>,
    /// For each column, the number of the last filter that reads it, or how many there are if something after them does.
    last: Vec<usize>,
    filtering: Filtering,
    /// How many batches had no rows left so far, on all threads.
    empty: AtomicUsize,
}

impl<'a> Filters<'a> {
    /// `pipelines` are all that go through the table afterwards.
    pub fn new(query: &'a Pipelines, pipelines: impl IntoIterator<Item = &'a OverTable>, filtering: Filtering) -> Self {
        let mut last = vec![0; query.columns.len()];
        for (number, filter) in query.filters.iter().enumerate() {
            filter.reads().into_iter().for_each(|column| last[column] = number);
        }
        for pipeline in pipelines {
            pipeline.left.reads().into_iter().for_each(|column| last[column] = query.filters.len());
        }
        // Text is so expensive to read that everything else hardly matters.
        let has_text = query.columns.iter().any(|column| column.function.is_some() || column.ty == ColumnType::Text);
        let filtering = if has_text && filtering == Filtering::Adaptive { Filtering::First } else { filtering };
        Filters { kernels: query.filters.iter().map(BatchKernel::new).collect(), last, filtering, empty: Default::default() }
    }
}

/// Values that were picked from others.
#[derive(Default)]
struct Picked {
    values: Vec<u8>,
    valid: Vec<u8>,
}

impl Picked {
    /// Picks the values at some positions. After these come 7 more that are 0.
    fn pick(&mut self, from: ColumnBatch, ty: ColumnType, positions: &[u32]) -> ColumnBatch {
        let groups = positions.len().div_ceil(ROWS_PER_STEP);
        self.values.resize((BATCH + ROWS_PER_STEP) * ty.width(), 0);
        unsafe { decode(Decoder::Gather { ty })(from.values, groups, positions.as_ptr().cast_mut().cast(), self.values.as_mut_ptr()) };
        if from.valid.is_null() {
            return ColumnBatch { values: self.values.as_ptr(), valid: null() };
        }
        self.valid.clear();
        for positions in positions.chunks(64) {
            let bit = |at: &u32| unsafe { *from.valid.add(*at as usize / 8) } as u64 >> (at % 8) & 1;
            let word = positions.iter().enumerate().fold(0, |word, (i, at)| word | bit(at) << i);
            self.valid.extend(word.to_le_bytes());
        }
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ptr() }
    }
}

/// A thread's current batch.
pub struct Batch<'a> {
    filters: &'a Filters<'a>,
    types: Vec<ColumnType>,
    /// Whether to filter the next batch first.
    filter_first: bool,
    /// For each filter, and for all of them together, whether few rows passed the last time.
    few_pass: Vec<bool>,

    rows: usize,
    is_filtered: bool,
    /// The rows that are left, unless it's all of them. They are followed by some zeros.
    left: Option<Vec<u32>>,
    /// What the next pipeline gets, by column. Only those that were loaded since rows were filtered out.
    columns: Vec<ColumnBatch>,
    is_loaded: Vec<bool>,
    /// Columns that were read for all rows.
    whole: Vec<Option<ColumnBatch>>,
    picked: Vec<Picked>,
    /// Output of a filter.
    numbers: Vec<u32>,
    unused: Vec<u32>,
}

// The pointers are only used by the thread that reads the batch.
unsafe impl Send for Batch<'_> {}

const NOT_LOADED: ColumnBatch = ColumnBatch { values: null(), valid: null() };

/// Room for what generated code writes after the last number of a row.
const SLACK: usize = ROWS_PER_STEP;

impl<'a> Batch<'a> {
    pub fn new(filters: &'a Filters<'a>, columns: &[PipelineColumn]) -> Self {
        Batch {
            filters,
            types: columns.iter().map(|column| column.ty).collect(),
            filter_first: false,
            few_pass: vec![false; filters.kernels.len() + 1],
            rows: 0,
            is_filtered: false,
            left: None,
            columns: vec![NOT_LOADED; columns.len()],
            is_loaded: vec![false; columns.len()],
            whole: vec![None; columns.len()],
            picked: columns.iter().map(|_| Picked::default()).collect(),
            numbers: vec![0; BATCH + SLACK],
            unused: vec![],
        }
    }

    /// Starts with the next rows. If it's better, this already filters them. `state` is what the filters get. Returns how
    /// many rows are left.
    ///
    /// # Safety
    /// The columns must be as [`ColumnBatch`] says, for this many rows.
    pub unsafe fn start(&mut self, source: &mut dyn Columns, rows: usize, state: &GroupState) -> Result<usize> {
        self.rows = rows;
        self.unused = self.left.take().unwrap_or_else(|| std::mem::take(&mut self.unused));
        self.is_loaded.fill(false);
        self.whole.fill(None);
        self.is_filtered = match self.filters.filtering {
            Filtering::Adaptive => self.filter_first,
            Filtering::First => true,
            Filtering::Together => false,
        };
        if self.is_filtered {
            for number in 0..self.filters.kernels.len() {
                unsafe { self.filter(source, number, state)? };
                if self.count() == 0 {
                    break;
                }
            }
        }
        Ok(self.count())
    }

    fn count(&self) -> usize {
        self.left.as_ref().map_or(self.rows, |left| left.len())
    }

    /// Tells how many rows of the batch were needed in the end.
    pub fn end(&mut self, needed: usize) {
        self.filter_first = if self.is_filtered {
            needed * MANY_LEFT < self.rows
        } else {
            needed == 0 && self.filters.empty.fetch_add(1, Relaxed) >= ENOUGH_EMPTY
        };
        *self.few_pass.last_mut().unwrap() = needed * FEW_PASS < self.rows;
    }

    unsafe fn filter(&mut self, source: &mut dyn Columns, number: usize, state: &GroupState) -> Result<()> {
        let (kernel, before) = (&self.filters.kernels[number], self.count());
        self.load(source, &kernel.reads, number);
        let mut state = GroupState { rows: self.numbers.as_mut_ptr(), ..*state };
        unsafe { kernel.run(&mut self.columns, before, self.few_pass[number], &raw mut state)? };
        let (passed, kept) = (state.passed as usize, state.buffered as usize);
        self.few_pass[number] = passed * FEW_PASS < before;
        if kept == before {
            return Ok(());
        }
        let mut left = std::mem::take(&mut self.unused);
        left.clear();
        match &self.left {
            None => left.extend(&self.numbers[..kept]),
            Some(rows) => left.extend(self.numbers[..kept].iter().map(|at| rows[*at as usize])),
        }
        // They have to be there, but aren't part of it.
        left.extend([0; SLACK]);
        left.truncate(kept);
        self.unused = self.left.replace(left).unwrap_or_default();
        self.is_loaded.fill(false);
        Ok(())
    }

    /// Makes sure that these columns are there for the rows that are left. `filter` is the number of the one that reads them,
    /// or how many there are.
    fn load(&mut self, source: &mut dyn Columns, columns: &[usize], filter: usize) {
        for &column in columns {
            if self.is_loaded[column] {
                continue;
            }
            self.is_loaded[column] = true;
            self.columns[column] = match &self.left {
                None => *self.whole[column].get_or_insert_with(|| source.all(column)),
                Some(rows) => {
                    // If a later filter leaves even fewer, these are picked from all values again.
                    let is_last = self.filters.last[column] <= filter;
                    let some = if is_last && self.whole[column].is_none() { source.some(column, rows) } else { None };
                    some.unwrap_or_else(|| {
                        let whole = *self.whole[column].get_or_insert_with(|| source.all(column));
                        self.picked[column].pick(whole, self.types[column], rows)
                    })
                }
            };
        }
    }

    /// Runs a pipeline over the rows that are left.
    ///
    /// # Safety
    /// The state has to be what the pipeline needs.
    pub unsafe fn run<S>(&mut self, source: &mut dyn Columns, kernel: &TableKernel, state: *mut S) -> Result<()> {
        let (all, rows) = (self.filters.kernels.len(), self.count());
        let (kernel, few_pass) = if self.is_filtered { (&kernel.left, false) } else { (&kernel.all, self.few_pass[all]) };
        self.load(source, &kernel.reads, all);
        unsafe { kernel.run(&mut self.columns, rows, few_pass, state) }
    }
}

/// The code of a pipeline over a table.
pub struct TableKernel<'a> {
    all: BatchKernel<'a>,
    left: BatchKernel<'a>,
}

impl<'a> TableKernel<'a> {
    pub fn new(pipeline: &'a OverTable) -> Self {
        TableKernel { all: BatchKernel::new(&pipeline.all), left: BatchKernel::new(&pipeline.left) }
    }
}
