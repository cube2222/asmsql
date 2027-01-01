//! Batches of a table. Their columns are only read when something needs them, and if few rows are left after
//! filtering, only for these. In queries with joins, looking up rows in a stored table is a filter as well.

use crate::{
    Error,
    Result,
    choice::Choice,
    each_value::{EachValueBuffers, EachValueKernels},
    reduce::{ReduceBuffers, ReduceKernels},
    joins::{Deferred, Deferring, DefersAgain, Lookup, LookupBuffers, Room},
    kernels::compile,
    broken::fail,
    limit::QueryMemory,
    order::{Order, Shared},
    patterns::{PatternBuffers, Patterns},
    sink::{BATCH, BatchKernel, NO_STATE},
};
use backend::Kernel;
use compiler::{
    Bytes, CONCAT_SLACK, ColumnBatch, ColumnType, CompareFn, Comparison, Expr, ExprKind, GroupState, ListItem, Made, MadeOf, OverTable, Pipeline, PipelineColumn,
    ROWS_PER_STEP, RowFn, RowFunction, Scan, TEXT_SLACK, TextFn, TextFunction, TextWork, Type, WorkSize, run_rows, run_text, compare_columns,
    json_values::{find_kernel, find_unusual},
};
use extension::{ListValues, Memory, NumberDictionary, Unread};
use ::kernels::{cached::decode, generate::decode::Decoder, pick::pick_bits};
use std::{
    collections::BTreeSet,
    ops::Range,
    ptr::null,
    slice::from_raw_parts,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Instant,
};

/// Where a batch comes from. Columns are numbered as in [`Scan::columns`], and nothing is read twice.
pub trait Columns {
    /// A column in all rows of the batch.
    fn all(&mut self, column: usize) -> Result<ColumnBatch>;

    /// The dictionary of a column, if all of these rows have codes for it: those of the batch, or only some of them if nothing needs the others later. It's as for numbers, also if the entries
    /// are texts.
    fn dictionary(&mut self, _column: usize, _rows: Option<&[u32]>) -> Result<Option<NumberDictionary>> {
        Ok(None)
    }

    /// The same rows of a column with a dictionary, but with one of these numbers for each of them in place of the value, see [`ReadBatch::read_as`](extension::ReadBatch::read_as). After
    /// that, the values of numbers can't be read anymore.
    fn read_as(&mut self, _column: usize, _rows: Option<&[u32]>, _numbers: &[u32]) -> Result<*const u32> {
        unreachable!("it has no dictionary")
    }

    /// The same with the codes themselves, in 32 bits.
    fn codes(&mut self, _column: usize, _rows: Option<&[u32]>) -> Result<ColumnBatch> {
        unreachable!("it has no dictionary")
    }

    /// Whether all rows can be read. If not, that's only an error if one of those that can't is left after filtering.
    fn can_read_all(&mut self) -> bool {
        true
    }

    /// Only in some of its rows, which are next to each other in the result. `None` if it isn't faster than reading all of
    /// them. After the numbers of the rows come 7 more that are 0. If they are the last ones, nothing else
    /// that's made of the same column is needed in more rows. Rows that weren't among those of an earlier call for the same batch never come back.
    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Result<Option<ColumnBatch>>;

    /// Whether the values of the lists in a column can be read without making the lists.
    fn has_list_values(&self, _column: usize) -> bool {
        false
    }

    /// Those values. Each call returns the next ones of the batch, up to 2,048, and writes the row of each if that's needed. There has to be room for one more. After the last one,
    /// there are none. They are valid until the next call for the same column.
    fn list_values(&mut self, _column: usize, _rows: Option<&mut [u32]>) -> Result<ListValues> {
        unreachable!("the lists have to be read")
    }

    /// The values of the lists in a column at the places that another column has, or null if there's none, for all rows. `None` if there's no faster way than one by one.
    fn beside(&mut self, _lists: usize, _places: usize) -> Result<Option<ColumnBatch>> {
        Ok(None)
    }

    /// Whether single values of the lists in a column can be read without making the lists.
    fn has_items(&self, _column: usize) -> bool {
        false
    }

    /// Those values. For each of them, there's the place in the list for each row of the batch, as in [`ListKind::Get`](compiler::lists::ListKind::Get), or 0 for none. If only
    /// some rows are needed, the others can have anything. They are valid until the next batch.
    fn items(&mut self, _column: usize, _places: &[Vec<i64>], _rows: Option<&[u32]>) -> Result<Vec<ColumnBatch>> {
        unreachable!("the lists have to be read")
    }
}

/// The columns of the table that a query reads, by number, with the columns of the query that need each of them. There can
/// be several if it's text. Those that are calculated from others aren't among them.
pub fn stored_columns(columns: &[PipelineColumn]) -> Vec<(usize, Vec<usize>)> {
    let mut stored: Vec<(usize, Vec<usize>)> = vec![];
    for (i, column) in columns.iter().enumerate().filter(|(_, column)| !column.is_calculated(columns)) {
        match stored.iter_mut().find(|(number, _)| *number == column.number) {
            Some((_, outputs)) => outputs.push(i),
            None => stored.push((column.number, vec![i])),
        }
    }
    stored
}

/// Whether a column has 128 bits, given what a scan needs of it. The planner decides that, and then functions can also take the place of the column.
pub fn is_large<'c>(ty: Type, mut outputs: impl Iterator<Item = &'c PipelineColumn>) -> bool {
    ty.can_be_large() && outputs.any(|output| output.ty == ColumnType::Text || output.function.is_some())
}

/// The functions of text that a query needs. Each one is only generated once. New strings count towards the memory of the query.
pub struct TextKernels<'a> {
    pub columns: &'a [PipelineColumn],
    pub memory: &'a QueryMemory,
    kernels: Vec<OnceLock<Kernel>>,
    /// For strings that those can't do.
    others: Vec<OnceLock<Kernel>>,
}

/// Whether a text is one that a query [asks](extension::ListQuestion) for, among the values of a list. Each function is only generated once.
pub struct SameTexts<'a> {
    all: Vec<(TextFunction, [OnceLock<Kernel>; 2])>,
    memory: &'a dyn Memory,
}

impl<'a> SameTexts<'a> {
    pub fn new(texts: impl Iterator<Item = Arc<[u8]>>, memory: &'a dyn Memory) -> Self {
        SameTexts { all: texts.map(|text| (TextFunction::Equals(text), Default::default())).collect(), memory }
    }

    /// For one of these.
    pub fn get(&'a self, text: &[u8]) -> TextKernel<'a> {
        let is_same = |(function, _): &&(TextFunction, _)| matches!(function, TextFunction::Equals(other) if **other == *text);
        let (function, [kernel, other]) = self.all.iter().find(is_same).expect("the query asks for it");
        TextKernel::new(function, kernel.get_or_init(|| compile(|| function.generate())), other, self.memory)
    }
}

impl<'a> TextKernels<'a> {
    pub fn new(columns: &'a [PipelineColumn], memory: &'a QueryMemory) -> Self {
        let kernels = || columns.iter().map(|_| OnceLock::new()).collect();
        TextKernels { columns, memory, kernels: kernels(), others: kernels() }
    }

    /// The function that takes the place of a column, if there is one.
    pub fn get(&'a self, column: usize) -> Option<TextKernel<'a>> {
        let function = self.columns[column].function.as_ref()?;
        Some(TextKernel::new(function, self.kernels[column].get_or_init(|| compile(|| function.generate())), &self.others[column], self.memory))
    }

    /// Calculates a function of these strings, or of what another function makes of them. If the column has none, that's the strings
    /// themselves. `results` are those of the batch, by column. `rows` says which rows they are from, unless that's the whole batch.
    pub fn calculate(&self, results: &mut [Results], column: usize, texts: *const Bytes, count: usize, rows: Option<&[u32]>) -> Result<*const u8> {
        let Some(function) = self.get(column) else { return Ok(texts.cast()) };
        // Several functions can need the same one first.
        if let Some(results) = results[column].get(count, rows) {
            return Ok(results);
        }
        let of = &self.columns[column];
        let texts = if let Some(of) = of.of { self.calculate(results, of, texts, count, rows)?.cast() } else { texts };
        let (values, work) = results[column].add(count, of.ty, rows);
        unsafe { function.run(texts, count, values, work)? };
        Ok(values)
    }
}

/// A function of text, and the code for it.
#[derive(Clone, Copy)]
pub struct TextKernel<'a> {
    function: &'a TextFunction,
    kernel: TextFn,
    other: &'a OnceLock<Kernel>,
    memory: &'a dyn Memory,
}

/// Memory for functions that need some, see [`TextWork`]. New strings stay there until it's used again.
#[derive(Default)]
pub struct WorkBuffers {
    strings: Vec<u8>,
    stack: Vec<u8>,
    bitmap: Vec<u8>,
}

impl WorkBuffers {
    pub fn reserve(&mut self, size: WorkSize, memory: &dyn Memory) -> TextWork {
        let WorkBuffers { strings, stack, bitmap } = self;
        for (buffer, size) in [(&mut *strings, size.strings), (stack, size.stack), (bitmap, size.bitmap)] {
            let before = buffer.capacity();
            if size > before {
                // At least twice as much, so that it rarely has to grow. Nothing is ever in there, so the old one can go first.
                let size = size.max(2 * before);
                memory.take(size - before).unwrap_or_else(|error| fail(error));
                *buffer = Vec::new();
                buffer.reserve_exact(size);
            }
        }
        TextWork { strings: strings.as_mut_ptr(), stack: stack.as_mut_ptr(), bitmap: bitmap.as_mut_ptr() }
    }
}

/// The results of a function of text for a batch. When it's needed again for fewer rows, the earlier ones stay as they are,
/// because the batch or the results of other functions can still have their addresses.
#[derive(Default)]
pub struct Results {
    /// For how many rows they are, the results, and their strings. Memory is used again for the next batch.
    runs: Vec<(usize, Vec<u8>, WorkBuffers)>,
    used: usize,
    /// Only with assertions: which rows each of them is for.
    of_rows: Vec<Vec<u32>>,
}

impl Results {
    pub fn start_batch(&mut self) {
        self.used = 0;
    }

    /// Those for this many rows. They are always the same ones, because rows are only ruled out. All tests look at that: `rows` says which ones they are,
    /// unless it's the whole batch.
    pub fn get(&self, count: usize, rows: Option<&[u32]>) -> Option<*const u8> {
        let run = self.runs[..self.used].iter().position(|run| run.0 == count)?;
        debug_assert!(self.of_rows[run] == numbers_of(rows, count), "there are results for {count} rows, but not for these ones");
        Some(self.runs[run].1.as_ptr())
    }

    /// Memory for more of them.
    pub fn add(&mut self, count: usize, ty: ColumnType, rows: Option<&[u32]>) -> (*mut u8, &mut WorkBuffers) {
        if self.used == self.runs.len() {
            self.runs.push(Default::default());
        }
        if cfg!(debug_assertions) {
            self.of_rows.truncate(self.used);
            self.of_rows.push(numbers_of(rows, count));
        }
        let (rows, results, work) = &mut self.runs[self.used];
        self.used += 1;
        *rows = count;
        results.resize((BATCH + ROWS_PER_STEP) * ty.width(), 0);
        (results.as_mut_ptr(), work)
    }
}

fn numbers_of(rows: Option<&[u32]>, count: usize) -> Vec<u32> {
    rows.map_or_else(|| (0..count as u32).collect(), <[u32]>::to_vec)
}

impl<'a> TextKernel<'a> {
    pub fn new(function: &'a TextFunction, kernel: &Kernel, other: &'a OnceLock<Kernel>, memory: &'a dyn Memory) -> Self {
        TextKernel { function, kernel: unsafe { kernel.function() }, other, memory }
    }

    /// Calculates the function for some strings, one after the other.
    ///
    /// # Safety
    /// The strings have to be there, with some room after the last one, see [`TextFn`]. The same goes for the results.
    pub unsafe fn run(self, texts: *const Bytes, count: usize, results: *mut u8, buffers: &mut WorkBuffers) -> Result<()> {
        let texts = unsafe { from_raw_parts(texts, count) };
        let size = if self.function.needs_work() { self.function.work_size(texts.iter().map(Bytes::len)) } else { WorkSize::default() };
        let is_too_long = |text: &Bytes| self.function.work_size([text.len()].into_iter()).strings > LONGEST_TEXT;
        if size.strings > LONGEST_TEXT && matches!(self.function, TextFunction::List(_)) && texts.iter().any(is_too_long) {
            return Err(Error::ListTooLong);
        }
        let mut work = buffers.reserve(size, self.memory);
        let generate = || self.function.generate_other().expect("otherwise, the first one does all of them");
        let other = || unsafe { self.other.get_or_init(|| compile(generate)).function() };
        unsafe { run_text(self.function, self.kernel, other, texts, results, &mut work) };
        Ok(())
    }
}

/// Like [`TextFn`], but for [`Unread`].
type UnreadFn = unsafe extern "C" fn(*const Unread, usize, *mut u8, *mut TextWork) -> usize;

impl TextKernel<'_> {
    /// The same for a function of JSON that nobody has read yet. `text_of` returns the text of a single value, or what's wrong with it.
    ///
    /// # Safety
    /// See [`Self::run`].
    pub unsafe fn run_unread<'t>(self, kernel: &OnceLock<Kernel>, texts: &[Unread], results: *mut u8, buffers: &mut WorkBuffers, text_of: impl Fn(Unread) -> extension::Result<&'t [u8]>) -> Result<()> {
        let functions = self.function.in_json().expect("it looks for values in JSON");
        let find = unsafe { kernel.get_or_init(|| compile(|| find_kernel(functions, true))).function::<UnreadFn>() };
        let mut work = buffers.reserve(self.function.work_size(texts.iter().map(|text| unsafe { text.end.offset_from_unsigned(text.start) })), self.memory);
        let mut left = texts;
        loop {
            let to = unsafe { results.add((texts.len() - left.len()) * self.function.stored().width()) };
            let count = unsafe { find(left.as_ptr(), left.len(), to, &mut work) };
            left = &left[left.len() - count..];
            let Some((unusual, others)) = left.split_first() else { return Ok(()) };
            // This looks at the whole value, if there is one, and also finds out what's wrong with it.
            let text = if unusual.start == unusual.end { b"" } else { text_of(*unusual)? };
            let to = unsafe { results.add((texts.len() - left.len()) * self.function.stored().width()) };
            find_unusual(functions, &[Bytes::new(text)], to, &mut work);
            left = others;
        }
    }
}

/// In bytes.
const LONGEST_TEXT: usize = u32::MAX as usize;

/// How rows are filtered. Anything but the default is only for tests and experiments.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Filtering {
    /// Each thread decides, going by how many rows were left before.
    Adaptive,
    /// Always finds the rows that are left before it reads other columns.
    First,
    /// The same, but each batch starts with another filter.
    AnyOrder,
    /// Never does.
    Together,
}

/// If at least one in this many rows is left, it's better to filter them together with everything else. Otherwise, reading
/// only some of the values is faster, unless none of the columns can do that.
const MANY_LEFT: usize = 8;

/// How many batches with fewer rows left it takes until filtering first pays off, because it needs more kernels.
const ENOUGH: usize = 32;

/// If fewer than one in this many rows pass a filter, the version of the code for that is better for the next batch. If
/// one in 10 rows passes, it's slower.
const FEW_PASS: usize = 64;

/// With fewer rows, a lookup doesn't ask for codes.
const ENOUGH_FOR_CODES: usize = 64;

/// Something that rows have to pass.
enum Filter<'a> {
    Condition(BatchKernel<'a>),
    /// With its number among all lookups.
    Lookup(usize, Lookup<'a>),
    /// Rows whose match could be on disk wait until it's loaded. All others go on. That's about some of the [matches](Deferring::matches), and with the columns that are needed again.
    Wait(Vec<usize>, Vec<usize>),
}

/// Where rows wait.
enum Waits<'a> {
    First(Deferring<'a>),
    /// These rows have waited before, for this combination.
    Again(&'a Deferring<'a>, usize),
}

impl<'a> Waits<'a> {
    /// That, and which combination is loaded.
    fn get(&self) -> (&Deferring<'a>, usize) {
        match self {
            Waits::First(deferring) => (deferring, 0),
            Waits::Again(deferring, combination) => (deferring, *combination),
        }
    }
}

/// A thread's end of it.
enum Keeping<'a> {
    First(Deferred<'a, 'a>),
    Again(&'a (dyn DefersAgain + 'a)),
}

/// When rows go through the filters.
pub enum Pass<'a> {
    Only,
    /// Those with a match on disk have to wait. That's about the lookups with these numbers, and there are so many rounds in which each table is loaded.
    First { lookups: Vec<(usize, usize)>, room: Room<'a> },
    /// They have waited for this combination, and now their matches are there. Everything runs again that wasn't clear before. If the key of another match comes from one of them, they may have
    /// to wait again.
    Again(&'a Deferring<'a>, usize),
}

impl Filter<'_> {
    /// The columns that it needs.
    fn reads(&self) -> &[usize] {
        match self {
            Filter::Condition(kernel) => &kernel.reads,
            Filter::Lookup(_, lookup) => lookup.reads(),
            Filter::Wait(_, columns) => columns,
        }
    }
}

/// A value from a stored table, for filters that compare several tables. See [`JoinedColumn`](compiler::JoinedColumn).
pub enum Joined {
    /// One of all values of a column, given the position of the rows.
    Row { rows: usize, values: ColumnBatch, ty: ColumnType },
    Comparison(Comparison, [usize; 2]),
}

/// The filters of a scan, which all threads share.
pub struct Filters<'a> {
    filters: Vec<Filter<'a>>,
    waits: Option<Waits<'a>>,
    /// Which columns are needed after all filters.
    needed_after: Vec<bool>,
    /// For each column, whether everything else that's calculated from the same one of the table is only read once. Then nothing needs it in more rows than there are left at any time.
    others_once: Vec<bool>,
    /// For each lookup, whether something needs to know which keys match. For others, it's enough that there is one.
    needs_matches: Vec<bool>,
    /// For each lookup, the only column that its key needs, if that's one of the table itself.
    only_columns: Vec<Option<(usize, ColumnType)>>,
    /// How many of the first ones can run in any order, and what's known about them.
    any_order: usize,
    order: Shared,
    /// Which of them only do something once there's a bound, see [`Scan::with_bound`].
    with_bound: Vec<bool>,
    comparisons: Vec<Option<TextComparison>>,
    made: Vec<Option<MadeKernel<'a>>>,
    /// Lists of which only some values are needed, and for each column that's one of these, which list that is.
    items: Vec<Items<'a>>,
    items_of: Vec<Option<usize>>,
    /// Those of text that is calculated from other columns. Whoever reads the table does all others.
    functions: TextKernels<'a>,
    /// All columns that one is calculated from, also through others.
    sources: Vec<Vec<usize>>,
    /// These come after all columns and lookups.
    joined: &'a [Joined],
    filtering: Filtering,
    /// Whether filters only come first because the scan has texts, which are expensive to read.
    is_first_for_texts: bool,
    /// How many batches had few rows left so far, on all threads.
    few_left: AtomicUsize,
}

// The pointers are to stored tables, which nobody changes.
unsafe impl Sync for Filters<'_> {}
unsafe impl Send for Filters<'_> {}

/// A column that is calculated from two others.
struct TextComparison {
    op: Comparison,
    columns: [usize; 2],
    kernel: OnceLock<Kernel>,
}

/// Values of the lists in a column, if nothing needs any more than these.
struct Items<'a> {
    /// The position of that column.
    list: usize,
    wanted: Vec<WantedItem<'a>>,
}

/// One value of each list.
struct WantedItem<'a> {
    place: &'a Expr,
    /// Calculates the places.
    kernel: BatchKernel<'a>,
    /// If they're a column themselves, the position of that.
    column: Option<usize>,
    /// The columns that are this value, or that say whether there's one.
    values: Vec<usize>,
    flags: Vec<usize>,
}

impl<'a> Items<'a> {
    /// `is_read` says which columns something else needs.
    fn all(columns: &'a [PipelineColumn], is_read: &dyn Fn(usize) -> bool) -> Vec<Items<'a>> {
        let mut all: Vec<Items> = vec![];
        for (column, ListItem { list, place, places, is_has }) in columns.iter().enumerate().filter_map(|(column, of)| Some((column, of.made.as_ref()?.item.as_ref()?))) {
            if is_read(*list) {
                continue;
            }
            let items = all.iter().position(|items| items.list == *list).unwrap_or_else(|| {
                all.push(Items { list: *list, wanted: vec![] });
                all.len() - 1
            });
            let wanted = &mut all[items].wanted;
            let number = wanted.iter().position(|wanted| wanted.place == place).unwrap_or_else(|| {
                let kernel = BatchKernel::new(places);
                let column = if let ExprKind::Column(_) = place.kind { kernel.reads.first().copied() } else { None };
                wanted.push(WantedItem { place, kernel, column, values: vec![], flags: vec![] });
                wanted.len() - 1
            });
            if *is_has { &mut wanted[number].flags } else { &mut wanted[number].values }.push(column);
        }
        all
    }
}

/// What a thread needs for these.
#[derive(Default)]
struct ItemBuffers {
    /// For each of them, the places in all rows, and whether there's a value.
    places: Vec<Vec<i64>>,
    flags: Vec<Vec<i32>>,
    numbers: Vec<i64>,
    valid: Vec<u64>,
}

/// A column that is made from others.
struct MadeKernel<'a> {
    made: &'a Made,
    kernel: BatchKernel<'a>,
    /// If it's a function.
    function: OnceLock<Kernel>,
    /// If that's one of patterns, which have kernels of their own.
    patterns: Option<Patterns>,
    /// If it's something for each value of a list.
    each_value: Option<Box<EachValueKernels<'a>>>,
    reduce: Option<Box<ReduceKernels<'a>>>,
}

impl<'a> MadeKernel<'a> {
    fn new(made: &'a Made, memory: &'a QueryMemory) -> Self {
        let each_value = if let MadeOf::Values(of) = &made.how { Some(Box::new(EachValueKernels::new(of, memory))) } else { None };
        let reduce = if let MadeOf::Reduced(of) = &made.how { Some(Box::new(ReduceKernels::new(of, memory))) } else { None };
        let patterns = if let MadeOf::Function(function) = made.how { Patterns::new(function) } else { None };
        MadeKernel { made, kernel: BatchKernel::new(&made.pipeline), function: OnceLock::new(), patterns, each_value, reduce }
    }
}

impl TextComparison {
    fn new((op, columns): (Comparison, [usize; 2])) -> Self {
        TextComparison { op, columns, kernel: OnceLock::new() }
    }
}

impl<'a> Filters<'a> {
    /// `pipelines` are all that go through the table afterwards.
    pub fn new(scan: &'a Scan, pipelines: impl IntoIterator<Item = &'a OverTable>, filtering: Filtering, memory: &'a QueryMemory) -> Self {
        let needed = pipelines.into_iter().flat_map(|pipeline| pipeline.left.reads());
        // Text is so expensive to read that everything else hardly matters.
        let has_text = scan.columns.iter().any(|column| column.function.is_some() || column.ty == ColumnType::Text);
        // These columns are made before a pipeline runs, so only a filter that has run before can keep them from failing.
        let can_fail = scan.columns.iter().filter_map(|column| column.made.as_ref()).any(|made| made.can_fail());
        let is_first_for_texts = has_text && filtering == Filtering::Adaptive;
        let filtering = if can_fail && filtering == Filtering::Together || is_first_for_texts { Filtering::First } else { filtering };
        Filters { is_first_for_texts: is_first_for_texts && !can_fail, ..Filters::with_lookups(scan, vec![], &[], needed, filtering, memory) }
    }

    /// `needed_after` are the columns that something needs after all filters, and the matches of lookups, which are numbered
    /// after them. With lookups, filtering always comes first.
    pub fn with_lookups(scan: &'a Scan, lookups: Vec<Lookup<'a>>, joined: &'a [Joined], needed_after: impl IntoIterator<Item = usize>, filtering: Filtering, memory: &'a QueryMemory) -> Self {
        Filters::in_pass(scan, lookups, joined, needed_after, filtering, Pass::Only, memory)
    }

    /// The same for rows that may have to wait for a match, or that have.
    pub fn in_pass(scan: &'a Scan, lookups: Vec<Lookup<'a>>, joined: &'a [Joined], needed_after: impl IntoIterator<Item = usize>, filtering: Filtering, pass: Pass<'a>, memory: &'a QueryMemory) -> Self {
        let all_sources = |column: usize| {
            let (mut all, mut next) = (vec![], vec![column]);
            while let Some(column) = next.pop() {
                let number = column.checked_sub(scan.columns.len() + lookups.len());
                let sources = match (scan.columns.get(column), number.map(|number| &joined[number])) {
                    (Some(column), _) => column.sources(&scan.columns),
                    (_, Some(Joined::Comparison(_, sides))) => sides.to_vec(),
                    _ => vec![],
                };
                next.extend(&sources);
                all.extend(sources);
            }
            all
        };
        let sources: Vec<Vec<usize>> = (0..scan.columns.len() + lookups.len() + joined.len()).map(all_sources).collect();
        let needed_after: Vec<usize> = needed_after.into_iter().collect();
        let mut is_read = vec![false; sources.len()];
        let of_joined = joined.iter().flat_map(|joined| match joined {
            Joined::Row { rows, .. } => vec![*rows],
            Joined::Comparison(_, sides) => sides.to_vec(),
        });
        // Apart from the lists that single values are from, if nothing else needs them.
        let of_columns = scan.columns.iter().flat_map(|column| {
            let list = column.made.as_ref().and_then(|made| made.item.as_ref()).map(|item| item.list);
            column.sources(&scan.columns).into_iter().filter(move |source| Some(*source) != list)
        });
        let of_filters = scan.filters.iter().flat_map(Pipeline::reads).chain(lookups.iter().flat_map(|lookup| lookup.reads().to_vec()));
        needed_after.iter().copied().chain(of_joined).chain(of_columns).chain(of_filters).for_each(|column| is_read[column] = true);
        let items = Items::all(&scan.columns, &|column| is_read[column]);
        let items_of: Vec<Option<usize>> = (0..scan.columns.len()).map(|column| items.iter().position(|items| items.wanted.iter().any(|wanted| wanted.values.contains(&column) || wanted.flags.contains(&column)))).collect();
        let mut needed = vec![false; sources.len()];
        for column in needed_after {
            needed[column] = true;
            sources[column].iter().for_each(|source| needed[*source] = true);
        }
        let count = lookups.len();
        let is_own = |column: &usize| scan.columns.get(*column).is_some_and(|own| own.function.is_none() && !own.is_calculated(&scan.columns));
        let only_columns = lookups.iter().map(|lookup| lookup.only_column().filter(is_own).map(|column| (column, scan.columns[column].ty))).collect();
        let is_match_read = |position: usize| joined.iter().any(|joined| matches!(joined, Joined::Row { rows, .. } if *rows == position));
        let first_match = scan.columns.len();
        let on_disk = |number: usize| match &pass {
            Pass::Only => false,
            Pass::First { lookups, .. } => lookups.iter().any(|(lookup, _)| *lookup == number),
            Pass::Again(deferring, _) => deferring.matches.iter().any(|found| found.position == first_match + number),
        };
        let levels = if matches!(pass, Pass::Only) { vec![0; count] } else { levels(&lookups, first_match, joined, &on_disk) };
        // The match also says whether a row has to wait.
        let waits = |number: usize| match &pass {
            Pass::Again(deferring, combination) => levels[number] > 0 && deferring.matches.iter().any(|found| found.position == first_match + number && found.round_in(*combination) == 0),
            _ => on_disk(number),
        };
        let needs_matches: Vec<bool> = (0..count).map(|number| needed[scan.columns.len() + number] || is_match_read(scan.columns.len() + number) || waits(number)).collect();
        // The first ones only look at columns of the table, so all rows have passed them before they wait.
        let passed = if matches!(pass, Pass::Again(..)) { scan.any_order } else { 0 };
        let own_any_order = scan.any_order - passed;
        let mut filters: Vec<Filter> = scan.filters[passed..].iter().map(|filter| Filter::Condition(BatchKernel::new(filter))).collect();
        // Those that keep all rows come last, when the fewest are left. If nothing needs what they find, they aren't necessary at all.
        let is_needed = |number: &usize, lookup: &Lookup| lookup.is_filter() || needs_matches[*number];
        let lookups = lookups.into_iter().enumerate().filter(|(number, lookup)| is_needed(number, lookup));
        // But the key of a match on disk may come from one of them.
        let (lookups, last): (Vec<_>, Vec<_>) = lookups.partition(|(_, lookup)| lookup.is_filter() || !matches!(pass, Pass::Only));
        // Those with a key from a match in another table have to wait for that.
        let (first, late): (Vec<_>, Vec<_>) = lookups.into_iter().partition(|(number, lookup)| lookup.is_filter() && !waits(*number) && lookup.reads().iter().all(|position| *position < scan.columns.len()));
        let any_order = own_any_order + first.len();
        let mut with_bound: Vec<bool> = (passed..scan.filters.len()).map(|number| scan.with_bound.contains(&number)).collect();
        let of_lookup = |(number, lookup)| Filter::Lookup(number, lookup);
        let mut of_lookups: Vec<Filter> = first.into_iter().map(of_lookup).collect();
        let waits_at = match pass {
            Pass::Only => None,
            Pass::Again(deferring, combination) => Some(Waits::Again(deferring, combination)),
            Pass::First { ref lookups, room } => {
                let matches: Vec<(usize, usize, usize)> = lookups.iter().map(|(lookup, rounds)| (first_match + lookup, *rounds, levels[*lookup])).collect();
                let of_lookups = of_lookups.iter().flat_map(Filter::reads).copied().chain(late.iter().flat_map(|(_, lookup)| lookup.reads().to_vec()));
                let rest = scan.filters[scan.any_order..].iter().flat_map(Pipeline::reads);
                let of_joined = joined.iter().flat_map(|joined| if let Joined::Comparison(_, sides) = joined { sides.to_vec() } else { vec![] });
                let needed = of_lookups.chain(rest).chain(of_joined).chain((0..needed.len()).filter(|column| needed[*column]));
                let needed: BTreeSet<usize> = needed.flat_map(|column| sources[column].iter().copied().chain([column])).collect();
                let is_read = |column: &usize| *column < scan.columns.len() && scan.columns[*column].sources(&scan.columns).is_empty();
                Some(Waits::First(Deferring::new(room, &scan.columns, needed.into_iter().filter(is_read).collect(), &matches)))
            }
        };
        // Whoever has to wait is ruled out by everything else first that can be known by then.
        let mut late = late;
        late.sort_by_key(|(number, _)| (levels[*number], waits(*number)));
        let mut late = late.into_iter().peekable();
        while let Some((number, lookup)) = late.next() {
            of_lookups.push(Filter::Lookup(number, lookup));
            let is_last = late.peek().is_none_or(|(other, _)| levels[*other] > levels[number]);
            if is_last && waits(number) {
                let (deferring, _) = waits_at.as_ref().expect("that's where they wait").get();
                let of_level = |found: &usize| deferring.matches[*found].level == levels[number] && waits(deferring.matches[*found].position - first_match);
                of_lookups.push(Filter::Wait((0..deferring.matches.len()).filter(of_level).collect(), deferring.columns.clone()));
            }
        }
        with_bound.splice(own_any_order..own_any_order, of_lookups.iter().map(|_| false));
        filters.splice(own_any_order..own_any_order, of_lookups);
        // Conditions about what the last ones find have to wait for that.
        let found: Vec<usize> = last.iter().map(|(number, _)| first_match + number).collect();
        let is_before = |filter: &Filter| !filter.reads().iter().any(|column| is_from(*column, &found, first_match + count, joined));
        let (mut before, after): (Vec<_>, Vec<_>) = filters.into_iter().zip(with_bound).partition(|(filter, _)| is_before(filter));
        before.extend(last.into_iter().map(|lookup| (of_lookup(lookup), false)));
        let (filters, with_bound): (Vec<Filter>, Vec<bool>) = before.into_iter().chain(after).unzip();
        let time = |filter: &Filter| {
            let reads = filter.reads().iter().map(|column| guess(&scan.columns[*column])).sum::<f64>();
            reads + if let Filter::Lookup(_, lookup) = filter { lookup.guess() } else { 0.0 }
        };
        let order = Shared::new(filters[..any_order].iter().map(time));
        let of_joined = |joined: &Joined| if let Joined::Comparison(op, columns) = joined { Some((*op, *columns)) } else { None };
        let comparisons = scan.columns.iter().map(|column| column.comparison).chain((0..count).map(|_| None)).chain(joined.iter().map(of_joined));
        let mut readers: Vec<usize> = needed.iter().map(|needed| *needed as usize).collect();
        for filter in &filters {
            let reads: BTreeSet<usize> = filter.reads().iter().flat_map(|column| sources[*column].iter().chain([column])).copied().collect();
            reads.into_iter().for_each(|column| readers[column] += 1);
        }
        let mut others_once = vec![false; readers.len()];
        for (_, outputs) in stored_columns(&scan.columns) {
            // Single values of a list can be read in other ways.
            if outputs.iter().all(|output| items_of.get(*output).is_none_or(|list| list.is_none())) {
                outputs.iter().for_each(|column| others_once[*column] = outputs.iter().all(|other| other == column || readers[*other] <= 1));
            }
        }
        Filters {
            filters,
            waits: waits_at,
            needed_after: needed,
            others_once,
            needs_matches,
            only_columns,
            any_order,
            order,
            with_bound,
            comparisons: comparisons.map(|comparison| comparison.map(TextComparison::new)).collect(),
            made: scan.columns.iter().map(|column| column.made.as_ref().map(|made| MadeKernel::new(made, memory))).collect(),
            items,
            items_of,
            functions: TextKernels::new(&scan.columns, memory),
            sources,
            joined,
            filtering,
            is_first_for_texts: false,
            few_left: Default::default(),
        }
    }

    /// If rows have to wait for a match for the first time, where they do.
    pub fn deferring(&self) -> Option<&Deferring<'a>> {
        if let Some(Waits::First(deferring)) = &self.waits { Some(deferring) } else { None }
    }

    /// What a thread needs for a lookup, given its number.
    fn buffers(&'a self, number: usize) -> Option<LookupBuffers<'a>> {
        self.filters.iter().find_map(|filter| if let Filter::Lookup(other, lookup) = filter { (*other == number).then(|| LookupBuffers::new(lookup)) } else { None })
    }

    /// For each column, the position of the last filter that reads it if they run in this order, or how many filters there
    /// are if something after them does.
    fn last(&self, order: &[usize]) -> Vec<usize> {
        let mut last: Vec<usize> = self.needed_after.iter().map(|needed| if *needed { order.len() } else { 0 }).collect();
        for (position, filter) in order.iter().enumerate() {
            for &column in self.filters[*filter].reads() {
                last[column] = last[column].max(position);
                self.sources[column].iter().for_each(|source| last[*source] = last[*source].max(position));
            }
        }
        last
    }
}

/// For each lookup, how many matches in tables on disk have to be known before its key is, one after the other. Matches have numbers from `first` on, and columns of stored tables come after them.
fn levels(lookups: &[Lookup], first: usize, joined: &[Joined], is_on_disk: &dyn Fn(usize) -> bool) -> Vec<usize> {
    let of_joined = first + lookups.len();
    let matches_behind = |lookup: &Lookup| {
        let (mut next, mut matches) = (lookup.reads().to_vec(), BTreeSet::new());
        while let Some(column) = next.pop() {
            match column.checked_sub(of_joined).map(|number| &joined[number]) {
                Some(Joined::Row { rows, .. }) => next.push(*rows),
                Some(Joined::Comparison(_, sides)) => next.extend(sides),
                None if column >= first => _ = matches.insert(column - first),
                None => {}
            }
        }
        matches
    };
    let behind: Vec<BTreeSet<usize>> = lookups.iter().map(matches_behind).collect();
    let mut levels = vec![0; lookups.len()];
    // A chain of them can't be any longer than that.
    for _ in 0..lookups.len() {
        levels = behind.iter().map(|matches| matches.iter().map(|other| levels[*other] + is_on_disk(*other) as usize).max().unwrap_or(0)).collect();
    }
    levels
}

/// Whether a column is one of these, or read from a row that one of them says. `first` is the number of the first joined one.
fn is_from(column: usize, others: &[usize], first: usize, joined: &[Joined]) -> bool {
    others.contains(&column) || match column.checked_sub(first).map(|number| &joined[number]) {
        Some(Joined::Row { rows, .. }) => is_from(*rows, others, first, joined),
        Some(Joined::Comparison(_, sides)) => sides.iter().any(|side| is_from(*side, others, first, joined)),
        None => false,
    }
}

/// Roughly how many nanoseconds it takes to read a value, only for the first few batches.
fn guess(column: &PipelineColumn) -> f64 {
    match (&column.function, column.comparison) {
        _ if let Some(made) = &column.made => if matches!(made.how, MadeOf::Function(RowFunction::Regex(_) | RowFunction::Json(_))) { 100.0 } else { 10.0 },
        (Some(TextFunction::Like(_)), _) => 10.0,
        (Some(TextFunction::Regex(_)), _) => 30.0,
        (Some(_), _) | (_, Some(_)) => 4.0,
        _ => 1.0,
    }
}

/// Copies the values at some positions to the start of a buffer, which needs room for 7 more.
///
/// # Safety
/// There have to be values at all of these positions.
pub unsafe fn gather(ty: ColumnType, from: *const u8, positions: &[u32], to: &mut [u8]) {
    let kernel = decode(Decoder::Gather { ty });
    let (groups, rest) = positions.as_chunks::<ROWS_PER_STEP>();
    let (many, last) = to.split_at_mut(groups.len() * ROWS_PER_STEP * ty.width());
    if !groups.is_empty() {
        unsafe { kernel(from, groups.len(), groups.as_ptr().cast_mut().cast(), many.as_mut_ptr()) };
    }
    if let Some(first) = rest.first() {
        // The kernel always takes 8 of them.
        let mut group = [*first; ROWS_PER_STEP];
        group[..rest.len()].copy_from_slice(rest);
        assert!(last.len() >= ROWS_PER_STEP * ty.width());
        unsafe { kernel(from, 1, group.as_mut_ptr().cast(), last.as_mut_ptr()) };
    }
}

/// Values that were picked from others.
#[derive(Default)]
pub struct Picked {
    values: Vec<u8>,
    valid: Vec<u8>,
}

impl Picked {
    /// Takes other numbers, but not more than a batch.
    pub fn numbers(&mut self, numbers: impl Iterator<Item = i32>) -> ColumnBatch {
        self.values.clear();
        numbers.for_each(|number| self.values.extend(number.to_le_bytes()));
        self.values.resize((BATCH + ROWS_PER_STEP) * size_of::<i32>(), 0);
        ColumnBatch { values: self.values.as_ptr(), valid: null() }
    }

    /// Picks the values at some positions.
    pub fn pick(&mut self, from: ColumnBatch, ty: ColumnType, positions: &[u32]) -> ColumnBatch {
        self.values.resize((BATCH + ROWS_PER_STEP) * ty.width(), 0);
        unsafe { gather(ty, from.values, positions, &mut self.values) };
        if from.valid.is_null() {
            return ColumnBatch { values: self.values.as_ptr(), valid: null() };
        }
        unsafe { pick_bits(from.valid, positions, &mut self.valid) };
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ptr() }
    }

    /// The opposite: puts values at some positions of a batch. There's anything at the others.
    fn put_back(&mut self, from: ColumnBatch, ty: ColumnType, positions: &[u32]) -> ColumnBatch {
        let width = ty.width();
        self.values.resize((BATCH + ROWS_PER_STEP) * width, 0);
        let values = unsafe { from_raw_parts(from.values, positions.len() * width) };
        for (value, at) in values.chunks_exact(width).zip(positions) {
            self.values[*at as usize * width..][..width].copy_from_slice(value);
        }
        if from.valid.is_null() {
            return ColumnBatch { values: self.values.as_ptr(), valid: null() };
        }
        self.valid.clear();
        self.valid.resize(BATCH.div_ceil(64) * 8, 0);
        for (i, at) in positions.iter().enumerate() {
            let bit = unsafe { *from.valid.add(i / 8) } >> (i % 8) & 1;
            self.valid[*at as usize / 8] |= bit << (at % 8);
        }
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ptr() }
    }

    /// Compares two columns with text.
    fn compare(&mut self, TextComparison { op, kernel, .. }: &TextComparison, sides: [ColumnBatch; 2], rows: usize) -> ColumnBatch {
        const WIDTH: usize = size_of::<i32>();
        self.values.resize((BATCH + ROWS_PER_STEP) * WIDTH, 0);
        let kernel = kernel.get_or_init(|| compile(|| compare_columns(*op)));
        let compare = unsafe { kernel.function::<CompareFn>() };
        let texts = sides.map(|side| side.values.cast::<Bytes>());
        if sides.iter().all(|side| side.valid.is_null()) {
            unsafe { compare(texts[0], texts[1], rows, self.values.as_mut_ptr()) };
            return ColumnBatch { values: self.values.as_ptr(), valid: null() };
        }
        // What's in place of a null can have an address without a string, so only the others are compared.
        self.valid.clear();
        self.valid.resize(rows.div_ceil(64) * 8, 0xff);
        for side in sides.iter().filter(|side| !side.valid.is_null()) {
            let valid = unsafe { from_raw_parts(side.valid, self.valid.len()) };
            self.valid.iter_mut().zip(valid).for_each(|(all, valid)| *all &= valid);
        }
        let present: Vec<usize> = (0..rows).filter(|row| self.valid[row / 8] >> (row % 8) & 1 == 1).collect();
        let texts = texts.map(|texts| present.iter().map(|row| unsafe { *texts.add(*row) }).collect::<Vec<Bytes>>());
        let mut results = vec![[0; WIDTH]; present.len()];
        unsafe { compare(texts[0].as_ptr(), texts[1].as_ptr(), present.len(), results.as_mut_ptr().cast()) };
        let values = self.values.as_chunks_mut::<WIDTH>().0;
        present.into_iter().zip(results).for_each(|(row, result)| values[row] = result);
        ColumnBatch { values: self.values.as_ptr(), valid: self.valid.as_ptr() }
    }
}

/// A column that was made from others, or a function of that.
#[derive(Default)]
struct Calculated {
    /// What its own function needs of each row, if it has one.
    arguments: Vec<u64>,
    /// The values, whatever their type is.
    values: Vec<u64>,
    valid: Vec<u64>,
    /// New strings are in there.
    work: WorkBuffers,
    /// Or here, if it's a function of patterns.
    patterns: Option<Box<PatternBuffers>>,
}

/// Whether it's worth it to run the filters that need a bound. If they remove only a few rows, adding all of them to their groups is faster.
struct BoundFilters {
    /// How many rows they got, and how many they have removed.
    rows: usize,
    removed: usize,
    /// How many batches to wait before they are tried again, because the bound may be a better one by then.
    wait: usize,
    /// If they remove some rows, but not most, it depends on what comes after them. So whole batches are measured, and this is when the current one has started.
    is_unclear: bool,
    choice: Choice,
    start: Option<Instant>,
}

/// After this many rows, it's clear enough how many they remove. They aren't worth it if it's fewer than one in `FEWEST_REMOVED`, and always if it's more than one in
/// `MANY_REMOVED`.
const TRIED_ROWS: usize = 16 * BATCH;
const FEWEST_REMOVED: usize = 8;
const MANY_REMOVED: usize = 2;
/// For how many batches they aren't used then.
const PAUSE: usize = 256;
/// In between, so many batches are measured with and without them, once in each interval.
const MEASURED_BATCHES: usize = 16;
const MEASURE_AGAIN: usize = 1024;

impl BoundFilters {
    fn new() -> Self {
        BoundFilters { rows: 0, removed: 0, wait: 0, is_unclear: false, choice: Choice::new(MEASURED_BATCHES, MEASURE_AGAIN), start: None }
    }

    /// Whether they are used for the next batch.
    fn start(&mut self, state: &GroupState) -> bool {
        let is_known = !state.bound.is_null() && unsafe { *state.bound } < u64::MAX;
        self.wait = self.wait.saturating_sub(is_known as usize);
        self.start = (is_known && self.is_unclear).then(Instant::now);
        is_known && self.wait == 0 && (!self.is_unclear || self.choice.uses_second())
    }

    /// Tells that a batch of this many rows is done.
    fn end(&mut self, rows: usize) {
        if let Some(start) = self.start.take() {
            self.choice.measure(rows, start.elapsed());
        }
    }

    fn measure(&mut self, before: usize, left: usize) {
        self.rows += before;
        self.removed += before - left;
        if self.rows >= TRIED_ROWS {
            let are_few = self.removed * FEWEST_REMOVED < self.rows;
            self.wait = if are_few { PAUSE } else { 0 };
            self.is_unclear = !are_few && self.removed * MANY_REMOVED < self.rows;
            (self.rows, self.removed) = (0, 0);
        }
    }
}

/// A thread's current batch.
pub struct Batch<'a> {
    filters: &'a Filters<'a>,
    types: Vec<ColumnType>,
    /// The filters in the order in which they run, how the first ones of them are chosen if there's a choice, and
    /// [`Filters::last`] for that.
    order: Vec<usize>,
    choice: Option<Order<'a>>,
    last: Vec<usize>,
    bound: BoundFilters,
    /// Whether the next batch has another order.
    is_new_order: bool,
    /// Whether to filter the next batch first.
    filter_first: bool,
    /// See [`Self::expect_numbers`].
    expects_numbers: bool,
    /// Whether any column of this batch was read for only some of the rows, and whether that was so when it was last tried.
    has_read_some: bool,
    can_read_some: bool,
    /// For each filter, and for all of them together, whether few rows passed the last time.
    few_pass: Vec<bool>,
    /// Whether a row that fails only means that there are no more rows after it, and its error, if there was one.
    ends_at_errors: bool,
    failed: Option<Error>,
    /// If a column couldn't be calculated for all rows that are left, how many come before the first one that failed.
    works: usize,

    rows: usize,
    is_filtered: bool,
    /// The rows that are left, unless it's all of them. They are followed by some zeros.
    left: Option<Vec<u32>>,
    /// What the next pipeline gets, by column. Only those that were loaded since rows were filtered out.
    columns: Vec<ColumnBatch>,
    is_loaded: Vec<bool>,
    /// Columns that were read for all rows, and whether they were read for only some.
    whole: Vec<Option<ColumnBatch>>,
    is_partial: Vec<bool>,
    picked: Vec<Picked>,
    /// Those that were only read for some rows, but are needed again.
    put_back: Vec<Picked>,
    calculated: Vec<Calculated>,
    items: Vec<ItemBuffers>,
    /// For those with something for each value of a list.
    each_value: Vec<Option<Box<EachValueBuffers<'a>>>>,
    reduce: Vec<Option<Box<ReduceBuffers<'a>>>>,
    lookups: Vec<Option<Box<LookupBuffers<'a>>>>,
    /// Rows that have to wait for their match.
    deferred: Option<Keeping<'a>>,
    /// Output of a filter.
    numbers: Vec<u32>,
    unused: Vec<u32>,
}

// The pointers are only used by the thread that reads the batch.
unsafe impl Send for Batch<'_> {}

const NOT_LOADED: ColumnBatch = ColumnBatch { values: null(), valid: null() };

/// Room for what generated code writes after the last number of a row.
const SLACK: usize = ROWS_PER_STEP;

/// What all threads need for one of the tables that a query reads. All of them share it.
pub struct OfTable<'a, K> {
    /// The code for its batches.
    pub kernels: K,
    pub filters: Filters<'a>,
    pub columns: &'a [PipelineColumn],
}

impl<'a, K> OfTable<'a, K> {
    /// `pipelines` are all that the kernels are for.
    pub fn new(scan: &'a Scan, kernels: K, pipelines: impl IntoIterator<Item = &'a OverTable>, filtering: Filtering, memory: &'a QueryMemory) -> Self {
        OfTable { kernels, filters: Filters::new(scan, pipelines, filtering, memory), columns: &scan.columns }
    }

    pub fn batch(&'a self) -> Batch<'a> {
        Batch::new(&self.filters, self.columns)
    }
}

impl<'a> Batch<'a> {
    pub fn new(filters: &'a Filters<'a>, columns: &[PipelineColumn]) -> Self {
        let lookups = filters.needs_matches.len();
        let count = columns.len() + lookups + filters.joined.len();
        let of_joined = |joined: &Joined| if let Joined::Row { ty, .. } = joined { *ty } else { ColumnType::Int32 };
        let mut batch = Batch {
            filters,
            types: columns.iter().map(|column| column.ty).chain((0..lookups).map(|_| ColumnType::Int32)).chain(filters.joined.iter().map(of_joined)).collect(),
            order: (0..filters.filters.len()).collect(),
            choice: (filters.any_order > 1 && filters.filtering != Filtering::AnyOrder).then(|| Order::new(&filters.order)),
            last: vec![],
            bound: BoundFilters::new(),
            is_new_order: false,
            filter_first: false,
            expects_numbers: false,
            has_read_some: false,
            can_read_some: true,
            few_pass: vec![false; filters.filters.len() + 1],
            ends_at_errors: false,
            failed: None,
            works: usize::MAX,
            rows: 0,
            is_filtered: false,
            left: None,
            columns: vec![NOT_LOADED; count],
            is_loaded: vec![false; count],
            whole: vec![None; count],
            is_partial: vec![false; count],
            picked: (0..count).map(|_| Picked::default()).collect(),
            put_back: (0..count).map(|_| Picked::default()).collect(),
            calculated: columns.iter().map(|_| Calculated::default()).collect(),
            items: filters.items.iter().map(|_| ItemBuffers::default()).collect(),
            each_value: filters.made.iter().map(|made| made.as_ref()?.each_value.as_ref().map(|each_value| Box::new(each_value.buffers()))).collect(),
            reduce: filters.made.iter().map(|made| made.as_ref()?.reduce.as_ref().map(|reduce| Box::new(reduce.buffers()))).collect(),
            lookups: (0..lookups).map(|number| filters.buffers(number).map(Box::new)).collect(),
            deferred: filters.deferring().map(|deferring| Keeping::First(Deferred::new(deferring))),
            numbers: vec![0; BATCH + SLACK],
            unused: vec![],
        };
        batch.reorder();
        batch
    }

    /// From now on, batches end before the first row that fails.
    pub fn ending_at_errors(self) -> Self {
        Batch { ends_at_errors: true, ..self }
    }

    /// The rows that have to wait for their match.
    pub fn take_deferred(&mut self) -> Option<Deferred<'a, 'a>> {
        if let Some(Keeping::First(deferred)) = self.deferred.take() { Some(deferred) } else { None }
    }

    /// Rows that have to wait again go there.
    pub fn deferring_to(self, deferred: &'a Mutex<Deferred>) -> Self {
        Batch { deferred: Some(Keeping::Again(deferred)), ..self }
    }

    /// Why the last batch ended before its last row, if it did.
    pub fn take_error(&mut self) -> Option<Error> {
        self.failed.take()
    }

    fn reorder(&mut self) {
        let any_order = &mut self.order[..self.filters.any_order];
        match &self.choice {
            Some(choice) => any_order.copy_from_slice(&choice.filters),
            None if any_order.len() > 1 => any_order.rotate_left(1),
            None => {}
        }
        self.last = self.filters.last(&self.order);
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
        self.is_partial.fill(false);
        self.has_read_some = false;
        self.works = usize::MAX;
        self.is_filtered = match self.filters.filtering {
            Filtering::Adaptive => self.filter_first,
            Filtering::First if self.filters.is_first_for_texts && self.expects_numbers => self.filter_first,
            Filtering::First | Filtering::AnyOrder => true,
            Filtering::Together => false,
        };
        self.is_filtered = self.is_filtered || !self.order.is_empty() && !source.can_read_all();
        // These are only there as a filter that comes first.
        let is_bounded = self.filters.with_bound.contains(&true) && self.filters.filtering != Filtering::Together && self.bound.start(state);
        self.is_filtered |= is_bounded;
        if self.is_filtered {
            if std::mem::take(&mut self.is_new_order) || self.filters.filtering == Filtering::AnyOrder {
                self.reorder();
            }
            let (first, start) = (self.order.first().copied(), self.choice.is_some().then(Instant::now));
            for position in 0..self.order.len() {
                let (needs_bound, before) = (self.filters.with_bound[self.order[position]], self.count());
                if needs_bound && !is_bounded {
                    continue;
                }
                unsafe { self.filter_or_wait(source, position, state)? };
                if needs_bound {
                    self.bound.measure(before, self.count());
                }
                if position == 0 && let (Some(choice), Some(start)) = (&mut self.choice, start) {
                    // If the first one had to wait for others, it took time, but hasn't removed anything.
                    let has_waited = first != Some(self.order[0]);
                    let passed = self.left.as_ref().filter(|_| !has_waited).map_or(rows, |left| left.len());
                    self.is_new_order = choice.measure(rows, passed, start.elapsed()) || has_waited;
                }
                if self.count() == 0 {
                    break;
                }
            }
        }
        Ok(self.count())
    }

    /// The dictionary of a column in the rows that are left after all filters, if they have codes for it.
    pub fn dictionary(&self, source: &mut dyn Columns, column: usize) -> Result<Option<NumberDictionary>> {
        // Numbers can't be read twice.
        let is_known = self.types[column] != ColumnType::Text && (self.is_loaded[column] || self.is_partial[column] || self.whole[column].is_some());
        if is_known { Ok(None) } else { source.dictionary(column, self.left.as_deref()) }
    }

    /// Loads its codes for the pipeline that runs after that, as another column.
    pub fn load_codes(&mut self, source: &mut dyn Columns, (column, codes): (usize, usize)) -> Result<()> {
        self.columns[codes] = source.codes(column, self.left.as_deref())?;
        self.is_loaded[codes] = true;
        Ok(())
    }

    /// The rows that are left, by their numbers in the batch. `None` if it's all of them.
    pub fn left_rows(&self) -> Option<&[u32]> {
        self.left.as_deref()
    }

    fn count(&self) -> usize {
        self.left.as_ref().map_or(self.rows, |left| left.len())
    }

    /// Tells whether nothing will need any text of the next batch, although the scan has some. Then it doesn't have to be filtered first because of them.
    pub fn expect_numbers(&mut self, are_enough: bool) {
        self.expects_numbers = are_enough;
    }

    /// Tells how many rows of the batch were needed in the end.
    pub fn end(&mut self, needed: usize) {
        self.bound.end(self.rows);
        if self.is_filtered && needed > 0 {
            self.can_read_some = self.has_read_some;
        }
        let few_left = needed == 0 || self.can_read_some && needed * MANY_LEFT < self.rows;
        self.filter_first = few_left && (self.is_filtered || self.filters.few_left.fetch_add(1, Relaxed) >= ENOUGH);
        *self.few_pass.last_mut().unwrap() = needed * FEW_PASS < self.rows;
    }

    /// Runs the filter at a position. If it fails and could also come later, others go first, because they may rule out the rows for which it
    /// does. So whether the query fails never depends on the order.
    unsafe fn filter_or_wait(&mut self, source: &mut dyn Columns, position: usize, state: &GroupState) -> Result<()> {
        let could_wait = position < self.filters.any_order;
        let mut failed: Option<(usize, Error)> = None;
        for _ in position..self.filters.any_order.max(position + 1) {
            let number = self.order[position];
            match unsafe { self.filter(source, position, state) } {
                Err(Error::Compiler(error)) if could_wait && error.is_about_row() => {
                    self.postpone(position);
                    if failed.as_ref().is_none_or(|(other, _)| number < *other) {
                        failed = Some((number, error.into()));
                    }
                }
                result => return result,
            }
        }
        Err(failed.expect("all of them have failed").1)
    }

    /// Moves a filter behind all others that can run in any order, only for this batch.
    fn postpone(&mut self, position: usize) {
        self.order[position..self.filters.any_order].rotate_left(1);
        self.is_new_order = true;
        self.last = self.filters.last(&self.order);
        // It's going to need its columns again, and maybe in fewer rows. But nothing is read twice.
        if let Some(left) = &self.left {
            for column in (0..self.columns.len()).filter(|column| self.is_loaded[*column]) {
                if std::mem::take(&mut self.is_partial[column]) {
                    self.whole[column] = Some(self.put_back[column].put_back(self.columns[column], self.types[column], left));
                }
            }
        }
        self.is_loaded.fill(false);
    }

    unsafe fn filter(&mut self, source: &mut dyn Columns, position: usize, state: &GroupState) -> Result<()> {
        let (filters, number) = (self.filters, self.order[position]);
        if !matches!(filters.filters[number], Filter::Wait(..) | Filter::Lookup(..)) {
            self.load(source, filters.filters[number].reads(), position)?;
        }
        let kept = match &filters.filters[number] {
            Filter::Condition(kernel) => {
                let numbers = self.numbers.as_mut_ptr();
                let (before, state) = unsafe { self.run_kernel(kernel, self.few_pass[number], |_| GroupState { rows: numbers, ..*state })? };
                self.few_pass[number] = state.passed as usize * FEW_PASS < before;
                state.buffered as usize
            }
            Filter::Lookup(lookup_number, lookup) => {
                let needs_matches = filters.needs_matches[*lookup_number];
                let mut buffers = self.lookups[*lookup_number].take().expect("it's one of the filters");
                let kept = unsafe { self.look_up(source, position, (lookup, filters.only_columns[*lookup_number]), needs_matches, &mut buffers) };
                let buffers = self.lookups[*lookup_number].insert(buffers);
                let kept = kept?;
                // From here on, this is like a column that was read for all rows.
                let matches = ColumnBatch { values: buffers.matches.as_ptr().cast(), valid: null() };
                self.whole[self.types.len() - filters.joined.len() - self.lookups.len() + lookup_number] = Some(matches);
                kept
            }
            Filter::Wait(matches, columns) => {
                let (deferring, combination) = filters.waits.as_ref().expect("that's where they wait").get();
                matches.iter().try_for_each(|number| self.load(source, &[deferring.matches[*number].position], position))?;
                let mut deferred = self.deferred.take().expect("rows still go through the filters");
                let (columns_now, count) = (&self.columns, self.count());
                let kept = match &mut deferred {
                    Keeping::First(own) => unsafe { own.find(matches, combination, columns_now, count, &mut self.numbers) },
                    Keeping::Again(all) => unsafe { all.find(matches, combination, columns_now, count, &mut self.numbers) },
                };
                if kept < count {
                    self.load(source, columns, position)?;
                    match &mut deferred {
                        Keeping::First(own) => unsafe { own.keep(&self.columns)? },
                        Keeping::Again(all) => unsafe { all.keep(&self.columns)? },
                    }
                }
                self.deferred = Some(deferred);
                kept
            }
        };
        if kept == self.count() {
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
        self.works = usize::MAX;
        Ok(())
    }

    /// Runs a lookup, by code if its key is a column that has some.
    unsafe fn look_up(&mut self, source: &mut dyn Columns, position: usize, (lookup, only): (&Lookup<'a>, Option<(usize, ColumnType)>), needs_matches: bool, buffers: &mut LookupBuffers<'a>) -> Result<usize> {
        let (count, entries) = (self.count(), &mut buffers.entries);
        // Numbers can't be read again after that. A text can, but then it has to be there for all rows.
        let is_last = |column: usize| self.last[column] <= position && lookup.only_needs_key();
        let only = only.filter(|(column, ty)| *ty == ColumnType::Text || is_last(*column));
        let mut has_codes = false;
        if let Some((column, ty)) = only
            && count >= ENOUGH_FOR_CODES
            && entries.need_codes()
            && !self.is_loaded[column]
            && self.whole[column].is_none()
        {
            let dictionary = source.dictionary(column, self.left.as_deref().filter(|_| is_last(column)))?;
            has_codes = dictionary.is_some();
            if entries.are_worth_it(dictionary.as_ref(), count)
                && let Some(dictionary) = dictionary
            {
                let start = (!entries.are_known()).then(Instant::now);
                let are_known = unsafe { lookup.look_up_entries(&dictionary, (column, ty), &mut self.columns, &mut self.numbers, buffers) };
                if position == 0 && let (Some(choice), Some(start)) = (&mut self.choice, start) {
                    choice.leave_out(start.elapsed());
                }
                if are_known && buffers.entries.are_used() {
                    let start = buffers.entries.are_measured().then(Instant::now);
                    let matches = source.read_as(column, self.left.as_deref(), buffers.entries.matches())?;
                    self.load(source, lookup.other_reads(), position)?;
                    let kept = unsafe { lookup.run_by_code(matches, &mut self.columns, count, self.left.as_deref(), &mut self.numbers, needs_matches, buffers) };
                    buffers.entries.measure(count, start);
                    return kept;
                }
            }
        }
        let start = (has_codes && buffers.entries.are_measured()).then(Instant::now);
        self.load(source, lookup.reads(), position)?;
        let kept = unsafe { lookup.run(&mut self.columns, count, self.left.as_deref(), &mut self.numbers, needs_matches, buffers) };
        if has_codes { buffers.entries.measure(count, start) } else { buffers.entries.pass() }
        kept
    }

    /// Makes sure that these columns are there for the rows that are left. `position` is the one of the filter that reads
    /// them, or how many there are.
    fn load(&mut self, source: &mut dyn Columns, columns: &[usize], position: usize) -> Result<()> {
        for &column in columns {
            if self.is_loaded[column] {
                continue;
            }
            self.is_loaded[column] = true;
            if let Some(comparison) = &self.filters.comparisons[column] {
                self.load(source, &comparison.columns, position)?;
                let (sides, rows) = (comparison.columns.map(|side| self.columns[side]), self.count());
                self.columns[column] = self.picked[column].compare(comparison, sides, rows);
                continue;
            }
            if let Some(Some(items)) = self.filters.items_of.get(column).copied()
                && (self.whole[column].is_some() || self.load_items(source, items, position)?)
            {
                let whole = self.whole[column].expect("it was just read");
                self.columns[column] = match &self.left {
                    None => whole,
                    Some(rows) => self.picked[column].pick(whole, self.types[column], rows),
                };
                continue;
            }
            if let Some(Some(made)) = self.filters.made.get(column) {
                self.load(source, &made.kernel.reads, position)?;
                self.make(made, column)?;
                continue;
            }
            if let Some(Some(of)) = self.filters.functions.columns.get(column).map(|function| function.of)
                && self.filters.functions.columns[of].is_calculated(self.filters.functions.columns)
            {
                self.load(source, &[of], position)?;
                let (texts, count, Calculated { values, work, .. }) = (self.columns[of], self.count(), &mut self.calculated[column]);
                values.resize((BATCH + ROWS_PER_STEP) * self.types[column].width() / 8, 0);
                let function = self.filters.functions.get(column).expect("it's a function");
                unsafe { function.run(texts.values.cast(), count, values.as_mut_ptr().cast(), work)? };
                self.columns[column] = ColumnBatch { values: values.as_ptr().cast(), ..texts };
                continue;
            }
            let first_joined = self.types.len() - self.filters.joined.len();
            if let Some(Joined::Row { rows, values, ty }) = column.checked_sub(first_joined).map(|number| &self.filters.joined[number]) {
                self.load(source, &[*rows], position)?;
                // Nobody else looks at these while the slice exists.
                let rows = unsafe { from_raw_parts(self.columns[*rows].values.cast::<u32>(), self.count()) };
                self.columns[column] = self.picked[column].pick(*values, *ty, rows);
                continue;
            }
            debug_assert!(!self.is_partial[column], "nothing is read twice");
            self.columns[column] = match &self.left {
                None => whole(&mut self.whole[column], source, column)?,
                Some(rows) => {
                    // If a later filter leaves even fewer, these are picked from all values again.
                    let is_last = self.last[column] <= position;
                    let are_last = position == self.order.len() || self.filters.others_once[column];
                    let some = if is_last && self.whole[column].is_none() { source.some(column, rows, are_last)? } else { None };
                    self.is_partial[column] = some.is_some();
                    self.has_read_some |= some.is_some();
                    match some {
                        Some(some) => some,
                        None => {
                            let whole = whole(&mut self.whole[column], source, column)?;
                            self.picked[column].pick(whole, self.types[column], rows)
                        }
                    }
                }
            };
        }
        Ok(())
    }

    /// Reads all values that are needed of the lists in a column, for the rows that are left. Returns whether that's possible without the lists.
    fn load_items(&mut self, source: &mut dyn Columns, number: usize, position: usize) -> Result<bool> {
        let Items { list, wanted } = &self.filters.items[number];
        let mut found = vec![];
        for wanted in wanted {
            let Some(beside) = wanted.column.map(|places| source.beside(*list, places)).transpose()?.flatten() else { break };
            found.push(beside);
        }
        if found.len() == wanted.len() {
            self.set_items(number, found);
            return Ok(true);
        }
        if !source.has_items(*list) {
            return Ok(false);
        }
        wanted.iter().try_for_each(|wanted| self.load(source, &wanted.kernel.reads, position))?;
        let (count, rows, ItemBuffers { places, numbers, valid, .. }) = (self.count(), self.rows, &mut self.items[number]);
        places.resize_with(wanted.len(), Vec::new);
        for (wanted, places) in wanted.iter().zip(&mut *places) {
            numbers.resize(BATCH + ROWS_PER_STEP, 0);
            valid.clear();
            valid.resize(count.div_ceil(64), u64::MAX);
            let mut state = GroupState { output: numbers.as_mut_ptr().cast(), valid: valid.as_mut_ptr(), ..NO_STATE };
            unsafe { wanted.kernel.run(&mut self.columns, count, false, &raw mut state)? };
            places.clear();
            places.resize(rows, 0);
            let row_of = |number: usize| self.left.as_ref().map_or(number, |left| left[number] as usize);
            (0..count).filter(|number| valid[number / 64] >> (number % 64) & 1 == 1).for_each(|number| places[row_of(number)] = numbers[number]);
        }
        let found = source.items(*list, places, self.left.as_deref())?;
        self.set_items(number, found);
        Ok(true)
    }

    fn set_items(&mut self, number: usize, found: Vec<ColumnBatch>) {
        let (rows, wanted, flags) = (self.rows, &self.filters.items[number].wanted, &mut self.items[number].flags);
        flags.resize_with(wanted.len(), Vec::new);
        for ((wanted, found), flags) in wanted.iter().zip(found).zip(flags) {
            wanted.values.iter().for_each(|column| self.whole[*column] = Some(found));
            if !wanted.flags.is_empty() {
                flags.clear();
                flags.extend((0..rows).map(|row| (found.valid.is_null() || unsafe { *found.valid.add(row / 8) } >> (row % 8) & 1 == 1) as i32));
                flags.resize(BATCH + ROWS_PER_STEP, 0);
                wanted.flags.iter().for_each(|column| self.whole[*column] = Some(ColumnBatch { values: flags.as_ptr().cast(), valid: null() }));
            }
        }
    }

    /// Makes a column from others, for the rows that are left. These are there already.
    fn make(&mut self, MadeKernel { made, kernel, function, patterns, each_value, reduce }: &'a MadeKernel<'a>, column: usize) -> Result<()> {
        let (count, columns) = (self.count(), &mut self.columns);
        let Calculated { arguments, values, valid, work, patterns: pattern_buffers } = &mut self.calculated[column];
        values.resize((BATCH + ROWS_PER_STEP) * 2, 0);
        valid.clear();
        valid.resize(count.div_ceil(64), u64::MAX);
        let results = values.as_mut_ptr();
        let (output, width) = match &made.how {
            MadeOf::Parts { bytes, texts } => {
                let len = |of: usize, row: usize| {
                    let ColumnBatch { values, valid } = columns[of];
                    let is_valid = valid.is_null() || unsafe { *valid.add(row / 8) } >> (row % 8) & 1 == 1;
                    if is_valid { unsafe { &*values.cast::<Bytes>().add(row) }.len() } else { 0 }
                };
                let part = |of: &Vec<usize>, rows: Range<usize>| match of[..] {
                    [only] => rows.map(|row| len(only, row)).sum::<usize>(),
                    _ => rows.map(|row| of.iter().map(|of| len(*of, row)).max().unwrap_or(0)).sum(),
                };
                let all = |rows: Range<usize>| bytes * rows.len() + texts.iter().map(|of| part(of, rows.clone())).sum::<usize>();
                let bytes = all(0..count);
                if bytes > LONGEST_TEXT && (0..count).any(|row| all(row..row + 1) > LONGEST_TEXT) {
                    return Err(Error::TextTooLong);
                }
                work.reserve(WorkSize { strings: bytes + CONCAT_SLACK, ..WorkSize::default() }, self.filters.functions.memory);
                (&mut *values, 2)
            }
            MadeOf::Function(function) => {
                arguments.resize(arguments.len().max(count * function.width() + TEXT_SLACK / 8), 0);
                (&mut *arguments, function.width())
            }
            MadeOf::Values(_) | MadeOf::Reduced(_) => {
                let width = made.how.width();
                arguments.resize(arguments.len().max(count * width + TEXT_SLACK / 8), 0);
                (&mut *arguments, width)
            }
        };
        let (output_at, valid_at, strings) = (output.as_mut_ptr().cast(), valid.as_mut_ptr(), work.strings.as_mut_ptr());
        let (each_buffers, reduce_buffers) = (&mut self.each_value[column], &mut self.reduce[column]);
        let mut run = |rows: usize| {
            let mut state = GroupState { output: output_at, valid: valid_at, strings, ..NO_STATE };
            if rows == 0 {
                return Ok(());
            }
            unsafe { kernel.run(columns, rows, false, &raw mut state)? };
            if let (Some(reduce), Some(buffers)) = (reduce, &mut *reduce_buffers) {
                return unsafe { reduce.run(from_raw_parts(output_at.cast(), rows * width), buffers, results.cast(), valid_at) };
            }
            let (Some(each_value), Some(buffers)) = (each_value, &mut *each_buffers) else { return Ok(()) };
            unsafe { each_value.run(from_raw_parts(output_at.cast(), rows * width), buffers, results.cast(), work) }
        };
        if self.ends_at_errors {
            let works = run_until_error(count, &mut self.failed, run)?.0;
            self.works = self.works.min(works);
            // Other columns can be made from this one in all rows, so there must not be anything from an earlier batch.
            output[works * width..count * width].fill(0);
        } else {
            run(count)?;
        }
        if let Some(patterns) = patterns {
            let buffers = pattern_buffers.get_or_insert_with(|| Box::new(PatternBuffers::new()));
            let mut works = count.min(self.works);
            let failed = unsafe { patterns.run(&arguments[..works * width], works, valid, values.as_mut_ptr().cast(), buffers, self.filters.functions.memory) };
            if let Some((row, error)) = failed {
                if !self.ends_at_errors {
                    return Err(error);
                }
                works = row;
                (self.works, self.failed) = (row, Some(error));
            }
            if made.expr.ty.is_text() {
                // As above.
                values[2 * works..2 * count].fill(0);
            }
        } else if let MadeOf::Function(of_row) = &made.how {
            let size = of_row.work_size(&arguments[..count * width]);
            if size.strings > LONGEST_TEXT && of_row.is_too_long(&arguments[..count * width]) {
                return Err(if matches!(of_row, RowFunction::Json(_)) { Error::TextTooLong } else { Error::ListTooLong });
            }
            let mut work = work.reserve(size, self.filters.functions.memory);
            let kernel = unsafe { function.get_or_init(|| compile(|| of_row.generate())).function::<RowFn>() };
            unsafe { run_rows(*of_row, kernel, &arguments[..count * width], count, values.as_mut_ptr().cast(), &mut work) };
        }
        let is_all = |(i, bits): (usize, &u64)| bits | u64::MAX.checked_shl((count - i * 64) as u32).unwrap_or(0) == u64::MAX;
        let has_nulls = !valid.iter().enumerate().all(is_all);
        self.columns[column] = ColumnBatch { values: values.as_ptr().cast(), valid: if has_nulls { valid.as_ptr().cast() } else { null() } };
        Ok(())
    }

    /// A column in the rows that are left after all filters.
    pub fn column(&mut self, source: &mut dyn Columns, column: usize) -> Result<ColumnBatch> {
        self.load(source, &[column], self.order.len())?;
        Ok(self.columns[column])
    }

    /// Runs something over the rows that are left after all filters, which gets these columns.
    pub fn with_columns<T>(&mut self, source: &mut dyn Columns, columns: &[usize], run: impl FnOnce(&mut [ColumnBatch]) -> Result<T>) -> Result<T> {
        self.load(source, columns, self.order.len())?;
        run(&mut self.columns)
    }

    /// Runs a pipeline over the rows that are left.
    ///
    /// # Safety
    /// The state has to be what the pipeline needs.
    pub unsafe fn run<S>(&mut self, source: &mut dyn Columns, kernel: &TableKernel, state: *mut S) -> Result<()> {
        let (all, rows) = (self.filters.filters.len(), self.count());
        let (kernel, few_pass) = if self.is_filtered { (&kernel.left, false) } else { (&kernel.all, self.few_pass[all]) };
        self.load(source, &kernel.reads, all)?;
        unsafe { kernel.run(&mut self.columns, rows, few_pass, state) }
    }

    /// The same for rows of the result, which can end at an error. Takes the state for a number of rows.
    ///
    /// # Safety
    /// See [`Batch::run`].
    pub unsafe fn run_rows(&mut self, source: &mut dyn Columns, kernel: &TableKernel, state: impl Fn(usize) -> GroupState) -> Result<GroupState> {
        let all = self.filters.filters.len();
        let (kernel, few_pass) = if self.is_filtered { (&kernel.left, false) } else { (&kernel.all, self.few_pass[all]) };
        self.load(source, &kernel.reads, all)?;
        Ok(unsafe { self.run_kernel(kernel, few_pass, state)? }.1)
    }

    /// Runs a kernel over the rows that are left, or those before the first error. Returns how many rows these are.
    unsafe fn run_kernel(&mut self, kernel: &BatchKernel, few_pass: bool, state: impl Fn(usize) -> GroupState) -> Result<(usize, GroupState)> {
        let (rows, columns) = (self.count().min(self.works), &mut self.columns);
        let mut run = |rows: usize| {
            let mut state = state(rows);
            if rows > 0 {
                unsafe { kernel.run(columns, rows, few_pass, &raw mut state)? };
            }
            Ok(state)
        };
        if self.ends_at_errors { run_until_error(rows, &mut self.failed, run) } else { Ok((rows, run(rows)?)) }
    }
}

/// Takes something that works with some of the first rows, or fails if there's a row among them that does. Runs it for all
/// rows before the first one of these, and returns how many they are.
fn run_until_error<T>(rows: usize, failed: &mut Option<Error>, mut run: impl FnMut(usize) -> Result<T>) -> Result<(usize, T)> {
    match run(rows) {
        Err(error @ Error::Compiler(_)) => *failed = Some(error),
        result => return Ok((rows, result?)),
    }
    // It always works without any rows.
    let (mut works, mut fails) = (0, rows);
    while fails - works > 1 {
        let middle = (works + fails) / 2;
        match run(middle) {
            Ok(_) => works = middle,
            Err(error) => (fails, *failed) = (middle, Some(error)),
        }
    }
    Ok((works, run(works)?))
}

/// A column in all rows, which is only read once.
fn whole(known: &mut Option<ColumnBatch>, source: &mut dyn Columns, column: usize) -> Result<ColumnBatch> {
    if known.is_none() {
        *known = Some(source.all(column)?);
    }
    Ok(known.unwrap())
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Whatever a buffer has, it's counted, also if it has more than what's needed.
    #[test]
    fn buffers_are_counted() {
        let limit = 1 << 30;
        let memory = QueryMemory::new(limit);
        let mut buffers = WorkBuffers::default();
        for (strings, stack) in [(68, 0), (72, 5), (192, 700), (100, 701), (320, 1), (5000, 1500), (5001, 1501)] {
            buffers.reserve(WorkSize { strings, stack, ..WorkSize::default() }, &memory);
            let size = buffers.strings.capacity() + buffers.stack.capacity() + buffers.bitmap.capacity();
            assert!(buffers.strings.capacity() >= strings && buffers.stack.capacity() >= stack);
            assert!(memory.reserve(limit - size).is_ok(), "more than {size} bytes are counted");
            assert!(memory.reserve(limit - size + 1).is_err(), "fewer than {size} bytes are counted");
        }
    }
}
