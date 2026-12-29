//! Rows that are put together from several tables. Such a row is a list of numbers, one for each table. The columns are only put
//! together when something asks for them.

use super::{Stored, find, table::{StoredTable, size_of_values}};
use crate::{
    Result,
    batch::{Columns, Picked, TextKernels, WorkBuffers, gather},
    kernels::match_copier,
    limit::{QueryMemory, Reservation},
    sink::BATCH,
};
use compiler::{ColumnBatch, ColumnSource, ColumnType, CopyState, ROWS_PER_STEP};
use std::ops::Range;

/// Some rows. Each number is one of a row in one table.
#[derive(Default)]
pub struct Combinations {
    pub count: usize,
    /// In the table that is scanned, among the rows that are left after filtering. `None` if they are the same as here.
    pub scanned: Option<Vec<u32>>,
    /// Whether there's no row of the scanned table.
    pub without_scanned: bool,
    /// See [`ColumnSource::Sign`].
    pub sign: i32,
    /// The rows of each stored table that's looked up. The one after its last row stands for no match.
    pub rows: Vec<Vec<u32>>,
}

/// Replaces a list by numbers from another one, given their positions.
///
/// # Safety
/// There have to be numbers at all of these positions.
pub unsafe fn pick(list: &mut Vec<u32>, from: *const u32, positions: &[u32]) {
    list.resize(BATCH + ROWS_PER_STEP, 0);
    unsafe { gather(ColumnType::Int32, from.cast(), positions, list.align_to_mut().1) };
    list.truncate(positions.len());
}

impl Combinations {
    /// Replaces these by some of others, given their positions. Only the first tables have rows so far.
    pub fn pick(&mut self, from: &Combinations, positions: &[u32], tables: Range<usize>) {
        self.count = positions.len();
        (self.without_scanned, self.sign) = (from.without_scanned, from.sign);
        let scanned = self.scanned.get_or_insert_default();
        match &from.scanned {
            None => {
                scanned.clear();
                scanned.extend_from_slice(positions);
            }
            Some(from) => unsafe { pick(scanned, from.as_ptr(), positions) },
        }
        for table in tables {
            unsafe { pick(&mut self.rows[table], from.rows[table].as_ptr(), positions) };
        }
    }

    /// Only keeps those at some positions.
    pub fn keep(&mut self, positions: &[u32], tables: Range<usize>, unused: &mut Vec<u32>) {
        match &mut self.scanned {
            None => self.scanned = Some(positions.to_vec()),
            Some(scanned) => {
                unsafe { pick(unused, scanned.as_ptr(), positions) };
                std::mem::swap(scanned, unused);
            }
        }
        for table in tables {
            unsafe { pick(unused, self.rows[table].as_ptr(), positions) };
            std::mem::swap(&mut self.rows[table], unused);
        }
        self.count = positions.len();
    }
}

/// Makes a list of all rows with some keys, a part of it at a time.
#[derive(Default)]
pub struct Matches {
    /// The key that comes next, and its next row.
    at: u64,
    row: u64,
    /// For each row of a match, which of the keys it's for, and the row.
    pub copies: Vec<u32>,
    pub rows: Vec<u32>,
}

impl Matches {
    pub fn start(&mut self, keys: &[u32], starts: &[u32]) {
        self.at = 0;
        self.row = keys.first().map_or(0, |key| starts[*key as usize] as u64);
    }

    /// All of them at once, for keys that have the numbers of their rows.
    pub fn of_rows(&mut self, keys: &[u32]) {
        self.copies.clear();
        self.copies.extend(0..keys.len() as u32);
        self.rows.clear();
        self.rows.extend_from_slice(keys);
    }

    /// Leaves out the row that stands for no match. A condition about pairs could fail for it.
    pub fn leave_out(&mut self, no_row: u32) {
        if !self.rows.contains(&no_row) {
            return;
        }
        // The CPU couldn't predict which of them these are.
        let mut len = 0;
        for i in 0..self.rows.len() {
            (self.copies[len], self.rows[len]) = (self.copies[i], self.rows[i]);
            len += (self.rows[i] != no_row) as usize;
        }
        for list in [&mut self.copies, &mut self.rows] {
            list.truncate(len);
        }
    }

    /// Finds the next rows, but not more than a batch. Returns false if there are none left.
    pub fn next(&mut self, keys: &[u32], starts: &[u32]) -> bool {
        if self.at as usize >= keys.len() {
            return false;
        }
        for list in [&mut self.copies, &mut self.rows] {
            list.resize(BATCH + ROWS_PER_STEP, 0);
        }
        let mut state = CopyState {
            keys: keys.as_ptr(),
            count: keys.len() as u64,
            at: self.at,
            row: self.row,
            starts: starts.as_ptr(),
            copies: self.copies.as_mut_ptr(),
            rows: self.rows.as_mut_ptr(),
            room: BATCH as u64,
        };
        let len = unsafe { match_copier()(&mut state) } as usize;
        (self.at, self.row) = (state.at, state.row);
        for list in [&mut self.copies, &mut self.rows] {
            list.truncate(len);
        }
        true
    }

    /// Goes on with the next key if the current one is among those that aren't interesting anymore.
    pub fn skip(&mut self, keys: &[u32], starts: &[u32], is_done: impl Fn(usize) -> bool) {
        while (self.at as usize) < keys.len() && is_done(self.at as usize) {
            self.at += 1;
            self.row = keys.get(self.at as usize).map_or(0, |key| starts[*key as usize] as u64);
        }
    }
}

/// Where the columns of joined rows come from.
pub struct Sources<'a> {
    sources: Vec<Source>,
    types: Vec<ColumnType>,
    /// Results of functions of text, for all rows of a table.
    _results: Vec<(Vec<u8>, WorkBuffers)>,
    _reservations: Vec<Reservation<'a>>,
}

// The pointers are to the results, and to columns of the stored tables.
unsafe impl Sync for Sources<'_> {}
unsafe impl Send for Sources<'_> {}

enum Source {
    /// The position in the scan.
    Scan(usize),
    /// The values for all rows of a table, given its number among those that have rows.
    Table(usize, ColumnBatch),
    /// Whether there's a row of the scanned table, or of another one, which has the row with this number if there isn't.
    PresentInScan,
    Sign,
    Present(usize, u32),
    /// The number of the row.
    Row(usize),
    /// Nobody asks for it.
    None,
}

impl<'a> Sources<'a> {
    /// `functions` has the columns. `lookups` is the position of the first lookup in the scan, and `tables` are those that have rows.
    pub fn new(sources: &[ColumnSource], functions: &TextKernels, lookups: usize, tables: &[usize], stored: &Stored, memory: &'a QueryMemory) -> Result<Self> {
        let (mut all, mut results, mut reservations): (Vec<Source>, Vec<(Vec<u8>, WorkBuffers)>, _) = (vec![], vec![], vec![]);
        let number = |table: usize| tables.iter().position(|other| *other == table);
        // Some are functions of others, wherever those are.
        let steps = |position: usize| std::iter::successors(Some(position), |position| functions.columns[*position].of).count();
        let mut positions: Vec<usize> = (0..sources.len()).collect();
        positions.sort_by_key(|position| steps(*position));
        all.resize_with(sources.len(), || Source::None);
        for position in positions {
            all[position] = match sources[position] {
                ColumnSource::Scan(position) => Source::Scan(position),
                ColumnSource::Lookup(number) => Source::Scan(lookups + number),
                ColumnSource::Calculated => Source::None,
                ColumnSource::Sign => Source::Sign,
                ColumnSource::Present(table) => match number(table) {
                    Some(number) => Source::Present(number, find(stored, table).rows as u32),
                    None => Source::PresentInScan,
                },
                ColumnSource::Row(table) => {
                    let number = number(table).expect("a table whose rows are numbered is needed");
                    find(stored, table).same_rows.as_ref().map_or(Source::Row(number), |rows| Source::Table(number, rows.all()))
                }
                ColumnSource::Mark { table, link } => {
                    let marks = find(stored, table).marks.iter().find(|(other, _)| *other == link);
                    Source::Table(number(table).expect("a table with marks is needed"), marks.expect("it's stored").1.all())
                }
                ColumnSource::Stored { table, column } => {
                    let of: &StoredTable = find(stored, table);
                    let values = match functions.get(position) {
                        None => of.column(column).all(),
                        // This way, it's only calculated once for each row, however often that matches.
                        Some(function) => {
                            let texts = functions.columns[position].of.map_or(of.column(column).all(), |of| match &all[of] {
                                Source::Table(_, texts) => *texts,
                                _ => unreachable!("it's about the same column"),
                            });
                            // Also for the one that stands for no match.
                            let rows = of.rows + 1;
                            let size = size_of_values(rows, functions.columns[position].ty);
                            reservations.push(memory.reserve(size)?);
                            let (mut values, mut work) = (vec![0; size], WorkBuffers::default());
                            unsafe { function.run(texts.values.cast(), rows, values.as_mut_ptr(), &mut work)? };
                            results.push((values, work));
                            ColumnBatch { values: results.last().expect("it was just added").0.as_ptr(), ..texts }
                        }
                    };
                    Source::Table(number(table).expect("a table with columns is needed"), values)
                }
            };
        }
        let types = functions.columns.iter().map(|column| column.ty).collect();
        Ok(Sources { sources: all, types, _results: results, _reservations: reservations })
    }

    pub fn len(&self) -> usize {
        self.sources.len()
    }

    /// What is needed of the scan, by its position.
    pub fn reads(&self) -> impl Iterator<Item = usize> {
        self.sources.iter().filter_map(|source| if let Source::Scan(position) = source { Some(*position) } else { None })
    }
}

/// A batch of joined rows. `scan` gets a column of the table that is scanned, by its position.
pub struct JoinedBatch<'b, 'a> {
    pub sources: &'b Sources<'a>,
    pub scan: &'b mut dyn FnMut(usize) -> Result<ColumnBatch>,
    pub rows: &'b Combinations,
    pub picked: &'b mut [Picked],
    pub positions: &'b mut Vec<u32>,
}

/// Values for rows that don't have one. Strings take the most room.
#[repr(align(16))]
struct Zeros([u8; (BATCH + ROWS_PER_STEP) * 16]);
static ZEROS: Zeros = Zeros([0; (BATCH + ROWS_PER_STEP) * 16]);
const NOTHING: ColumnBatch = ColumnBatch { values: ZEROS.0.as_ptr(), valid: ZEROS.0.as_ptr() };

impl JoinedBatch<'_, '_> {
    /// The values of a column in some of the rows, or in all of them.
    fn read(&mut self, column: usize, some: Option<&[u32]>) -> Result<ColumnBatch> {
        let row = |i: usize| some.map_or(i, |some| some[i] as usize);
        let count = some.map_or(self.rows.count, |some| some.len());
        let (values, rows) = match &self.sources.sources[column] {
            Source::Scan(_) if self.rows.without_scanned => return Ok(NOTHING),
            Source::Scan(position) => ((self.scan)(*position)?, self.rows.scanned.as_ref()),
            Source::Table(table, values) => (*values, Some(&self.rows.rows[*table])),
            Source::Sign => {
                static SIGNS: [[i32; BATCH + ROWS_PER_STEP]; 3] = [[-1; _], [0; _], [1; _]];
                return Ok(ColumnBatch { values: SIGNS[(self.rows.sign + 1) as usize].as_ptr().cast(), valid: std::ptr::null() });
            }
            Source::PresentInScan => return Ok(self.picked[column].numbers((0..count).map(|_| !self.rows.without_scanned as i32))),
            Source::Present(table, without) => {
                let rows = &self.rows.rows[*table];
                return Ok(self.picked[column].numbers((0..count).map(|i| (rows[row(i)] != *without) as i32)));
            }
            Source::Row(table) => {
                let rows = &self.rows.rows[*table];
                return Ok(self.picked[column].numbers((0..count).map(|i| rows[row(i)] as i32)));
            }
            Source::None => unreachable!("calculated columns aren't read"),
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
        Ok(self.picked[column].pick(values, self.sources.types[column], positions))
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
