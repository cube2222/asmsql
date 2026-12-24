//! Makes the rows of a join: every combination of a row of the last table and its matches in the stored ones. They go to the rest
//! of the query in batches, like the rows of a single table that has the columns of all.
//!
//! A row is a list of numbers, one for each table. The columns are only put together when something asks for them.

use super::{Stored, find, table::{StoredColumn, StoredTable, size_of_values}};
use crate::{
    Result,
    batch::{Batch, Columns, Picked, TextKernels, WorkBuffers},
    kernels::{decode, match_copier},
    limit::{QueryMemory, Reservation},
    schedule::Stop,
    sink::{BATCH, NO_STATE, Sink},
};
use compiler::{ColumnBatch, ColumnSource, ColumnType, CopyState, Decoder, LastStage, ROWS_PER_STEP, Stage};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

/// What all threads share.
pub struct Copies<'a> {
    /// The tables whose rows are needed, in the order in which their matches are copied.
    branches: Vec<Branch<'a>>,
    /// Where each column of the query comes from.
    sources: Vec<Source>,
    types: Vec<ColumnType>,
    /// How many rows there were so far, if there mustn't be more than some number.
    most_rows: Option<usize>,
    count: AtomicUsize,
    /// Results of functions of text, for all rows of a table.
    _results: Vec<(Vec<u8>, WorkBuffers)>,
    _reservations: Vec<Reservation<'a>>,
}

// The pointers are to the results, and to columns of the stored tables.
unsafe impl Sync for Copies<'_> {}

struct Branch<'a> {
    table: &'a StoredTable<'a>,
    first: First<'a>,
}

/// Where the number of the key is that matches in a table.
#[derive(Clone, Copy)]
enum First<'a> {
    /// The scan has it at this position.
    Scan(usize),
    /// Another table has stored it, given the number of its branch.
    Branch(usize, &'a StoredColumn),
}

enum Source {
    /// The position in the scan.
    Scan(usize),
    /// The values for all rows of a table, given the number of its branch.
    Branch(usize, ColumnBatch),
    /// Nobody asks for it.
    None,
}

impl<'a> Copies<'a> {
    /// `functions` are those of the query after the joins.
    pub fn new(plan: &LastStage, last: &Stage, functions: &TextKernels, stored: &'a Stored, memory: &'a QueryMemory) -> Result<Self> {
        let LastStage { scan, sources, most_rows, .. } = plan;
        // The tables that are looked up by those that have a branch.
        let mut next: Vec<(usize, First)> = last.lookups.iter().enumerate().map(|(i, table)| (*table, First::Scan(scan.columns.len() + i))).collect();
        next.retain(|(table, _)| find(stored, *table).is_needed());
        let (mut branches, mut tables): (Vec<Branch>, Vec<usize>) = (vec![], vec![]);
        // Those with the fewest matches first, so that there are fewer rows for as long as possible.
        while let Some(best) = (0..next.len()).min_by(|a, b| {
            let matches = |i: usize| find(stored, next[i].0).matches_per_key();
            matches(*a).total_cmp(&matches(*b))
        }) {
            let (number, first) = next.remove(best);
            let table = find(stored, number);
            next.extend(table.matches.iter().map(|(other, column)| (*other, First::Branch(branches.len(), column))));
            branches.push(Branch { table, first });
            tables.push(number);
        }

        let (mut all, mut results, mut reservations): (Vec<Source>, Vec<(Vec<u8>, WorkBuffers)>, _) = (vec![], vec![], vec![]);
        for (position, source) in sources.iter().enumerate() {
            let source = match *source {
                ColumnSource::Scan(position) => Source::Scan(position),
                ColumnSource::Comparison => Source::None,
                ColumnSource::Stored { table, column } => {
                    let branch = tables.iter().position(|other| *other == table).expect("a table with columns is needed");
                    let StoredTable { rows, .. } = *branches[branch].table;
                    let stored = branches[branch].table.column(column).all();
                    let values = match functions.get(position) {
                        None => stored,
                        // This way, it's only calculated once for each row, however often that matches.
                        Some(function) => {
                            let texts = functions.columns[position].of.map_or(&stored, |of| match &all[of] {
                                Source::Branch(_, texts) => texts,
                                _ => unreachable!("it's about the same column"),
                            });
                            let size = size_of_values(rows, functions.columns[position].ty);
                            reservations.push(memory.reserve(size)?);
                            let (mut values, mut work) = (vec![0; size], WorkBuffers::default());
                            unsafe { function.run(texts.values.cast(), rows, values.as_mut_ptr(), &mut work) };
                            results.push((values, work));
                            ColumnBatch { values: results.last().expect("it was just added").0.as_ptr(), ..stored }
                        }
                    };
                    Source::Branch(branch, values)
                }
            };
            all.push(source);
        }
        let types = functions.columns.iter().map(|column| column.ty).collect();
        Ok(Copies { branches, sources: all, types, most_rows: *most_rows, count: AtomicUsize::new(0), _results: results, _reservations: reservations })
    }

    /// What is needed after all filters, by its position in the scan.
    pub fn reads(&self) -> Vec<usize> {
        let firsts = self.branches.iter().filter_map(|branch| if let First::Scan(position) = branch.first { Some(position) } else { None });
        firsts.chain(self.sources.iter().filter_map(|source| if let Source::Scan(position) = source { Some(*position) } else { None })).collect()
    }
}

/// Some rows of the join, as far as their matches are copied. All lists have room for a batch, and end with some zeros.
#[derive(Default)]
struct Combinations {
    count: usize,
    /// The number of the row in the scan, among those that are left after filtering. `None` if it's the same as here.
    scanned: Option<Vec<u32>>,
    /// The rows of each branch.
    rows: Vec<Vec<u32>>,
}

/// Replaces a list by numbers from another one, given their positions. There are some zeros after them, which kernels can read.
///
/// # Safety
/// Numbers have to be there at these positions, and at position 0. After the positions come 7 more that are 0.
unsafe fn pick(list: &mut Vec<u32>, from: *const u32, positions: &[u32]) {
    list.resize(BATCH + ROWS_PER_STEP, 0);
    let groups = positions.len().div_ceil(ROWS_PER_STEP);
    unsafe { decode(Decoder::Gather { ty: ColumnType::Int32 })(from.cast(), groups, positions.as_ptr().cast_mut().cast(), list.as_mut_ptr().cast()) };
    end_with_zeros(list, positions.len());
}

/// The same for the first numbers of the other list.
///
/// # Safety
/// There have to be this many.
unsafe fn copy(list: &mut Vec<u32>, from: *const u32, count: usize) {
    list.resize(BATCH + ROWS_PER_STEP, 0);
    unsafe { list.as_mut_ptr().copy_from_nonoverlapping(from, count) };
    end_with_zeros(list, count);
}

/// Kernels can read a few numbers after the last one. These have to be the positions of something that exists.
fn end_with_zeros(list: &mut Vec<u32>, len: usize) {
    list[len..len + ROWS_PER_STEP].fill(0);
    list.truncate(len);
}

/// A thread's end of the scan of the last table. The rest of the query is behind another sink.
pub struct Worker<'a, S> {
    shared: &'a Copies<'a>,
    batch: Batch<'a>,
    stop: &'a Stop,
    morsel: usize,
    /// The combinations before the matches of each branch are copied, and after all of them.
    steps: Vec<Combinations>,
    /// For each branch, the numbers of the keys that these match.
    keys: Vec<Vec<u32>>,
    /// Which combination each of the next ones is a copy of.
    copies: Vec<u32>,
    picked: Vec<Picked>,
    positions: Vec<u32>,
    pub inner: S,
}

impl<'a, S: Sink> Worker<'a, S> {
    pub fn new(shared: &'a Copies<'a>, batch: Batch<'a>, stop: &'a Stop, inner: S) -> Self {
        let branches = shared.branches.len();
        let steps = (0..=branches).map(|_| Combinations { rows: vec![vec![]; branches], ..Default::default() }).collect();
        let picked = shared.sources.iter().map(|_| Picked::default()).collect();
        Worker { shared, batch, stop, morsel: 0, steps, keys: vec![vec![]; branches], copies: vec![], picked, positions: vec![], inner }
    }

    /// Copies the matches of a branch and of all after it. If there are many, this happens in several parts, so that each step never
    /// has more than a batch.
    fn copy(&mut self, source: &mut dyn Columns, number: usize) -> Result<()> {
        let Some(Branch { table, first }) = self.shared.branches.get(number) else { return self.pass_on(source) };
        self.find_keys(source, number, *first)?;
        let count = self.steps[number].count;
        let Some(starts) = table.starts() else {
            // Keys have the numbers of their rows.
            let [before, after] = &mut self.steps[number..number + 2] else { unreachable!("there's a step after each branch") };
            std::mem::swap(before, after);
            std::mem::swap(&mut after.rows[number], &mut self.keys[number]);
            return self.copy(source, number + 1);
        };
        let kernel = match_copier();
        let (mut at, mut row) = (0, starts[self.keys[number][0] as usize] as u64);
        while at < count && !self.is_done() {
            let [before, after] = &mut self.steps[number..number + 2] else { unreachable!("there's a step after each branch") };
            let rows = &mut after.rows[number];
            for list in [&mut self.copies, rows] {
                list.resize(BATCH + ROWS_PER_STEP, 0);
            }
            let mut state = CopyState {
                keys: self.keys[number].as_ptr(),
                count: count as u64,
                at: at as u64,
                row,
                starts: starts.as_ptr(),
                copies: self.copies.as_mut_ptr(),
                rows: rows.as_mut_ptr(),
                room: BATCH as u64,
            };
            let len = unsafe { kernel(&mut state) } as usize;
            (at, row) = (state.at as usize, state.row);
            for list in [&mut self.copies, rows] {
                end_with_zeros(list, len);
            }
            after.count = len;
            let scanned = after.scanned.get_or_insert_default();
            match &before.scanned {
                None => unsafe { copy(scanned, self.copies.as_ptr(), len) },
                Some(before) => unsafe { pick(scanned, before.as_ptr(), &self.copies) },
            }
            for (to, from) in after.rows.iter_mut().zip(&before.rows).take(number) {
                unsafe { pick(to, from.as_ptr(), &self.copies) };
            }
            self.copy(source, number + 1)?;
        }
        Ok(())
    }

    /// Whether no more rows of the morsel are needed.
    fn is_done(&self) -> bool {
        self.stop.is_stopped() || !self.stop.needs(self.morsel)
    }

    fn find_keys(&mut self, source: &mut dyn Columns, number: usize, first: First) -> Result<()> {
        let Combinations { count, scanned, rows } = &self.steps[number];
        let keys = &mut self.keys[number];
        match first {
            First::Scan(position) => {
                let matches = self.batch.column(source, position)?.values.cast::<u32>();
                match scanned {
                    Some(scanned) => unsafe { pick(keys, matches, scanned) },
                    None => unsafe { copy(keys, matches, *count) },
                }
            }
            First::Branch(other, column) => unsafe { pick(keys, column.all().values.cast(), &rows[other]) },
        }
        Ok(())
    }

    fn pass_on(&mut self, source: &mut dyn Columns) -> Result<()> {
        let Worker { shared, batch, steps, picked, positions, inner, .. } = self;
        let rows = steps.last().expect("there's always one");
        if let Some(most) = shared.most_rows
            && shared.count.fetch_add(rows.count, Relaxed) + rows.count > most
        {
            return Err(compiler::Error::Unsupported(format!("this query if there are more than {most} rows after joining")).into());
        }
        let mut joined = JoinedBatch { shared, batch, source, rows, picked, positions };
        unsafe { inner.batch(&mut joined, rows.count) }
    }
}

/// A batch with the columns of all tables.
struct JoinedBatch<'a, 'b> {
    shared: &'b Copies<'a>,
    batch: &'b mut Batch<'a>,
    source: &'b mut dyn Columns,
    rows: &'b Combinations,
    picked: &'b mut [Picked],
    positions: &'b mut Vec<u32>,
}

impl JoinedBatch<'_, '_> {
    /// The values of a column in some of the rows, or in all of them.
    fn read(&mut self, column: usize, some: Option<&[u32]>) -> Result<ColumnBatch> {
        let (values, rows) = match &self.shared.sources[column] {
            Source::Scan(position) => (self.batch.column(self.source, *position)?, self.rows.scanned.as_ref()),
            Source::Branch(branch, values) => (*values, Some(&self.rows.rows[*branch])),
            Source::None => unreachable!("comparisons aren't read"),
        };
        let positions = match (some, rows) {
            (None, None) => return Ok(values),
            (None, Some(rows)) => rows,
            (Some(some), None) => some,
            (Some(some), Some(rows)) => {
                unsafe { pick(self.positions, rows.as_ptr(), some) };
                &*self.positions
            }
        };
        Ok(self.picked[column].pick(values, self.shared.types[column], positions))
    }
}

impl Columns for JoinedBatch<'_, '_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        self.read(column, None)
    }

    fn some(&mut self, column: usize, rows: &[u32], _: bool) -> Result<Option<ColumnBatch>> {
        self.read(column, Some(rows)).map(Some)
    }
}

impl<S: Sink> Sink for Worker<'_, S> {
    fn start_morsel(&mut self, number: usize) {
        self.morsel = number;
        self.inner.start_morsel(number);
    }

    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            self.steps[0].count = left;
            self.steps[0].scanned = None;
            self.copy(columns, 0)?;
        }
        self.batch.end(left);
        Ok(())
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
