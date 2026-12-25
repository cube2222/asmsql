//! Marks the rows of a stored table that have a match in one that's read after it. So the smaller side of a join can be stored even if the
//! query is about its rows.

use super::{
    check::{Check, Checker},
    joined::{Combinations, Matches},
    table::{StoredColumn, StoredTable},
};
use crate::{
    Result,
    batch::{Batch, Columns},
    limit::{QueryMemory, Reservation},
    sink::{BATCH, NO_STATE, Sink},
};
use std::{
    ops::Range,
    slice::from_raw_parts,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

/// One for each row that has a match. If it's enough to have the same key, for each key.
pub struct Marks<'m> {
    marks: Vec<AtomicU32>,
    of_keys: bool,
    /// Also for a number for each row, once all marks are there.
    pub reservation: Reservation<'m>,
}

impl<'m> Marks<'m> {
    /// `for_rows` says whether rows with the same key can differ.
    pub fn new(table: &StoredTable, for_rows: bool, memory: &'m QueryMemory) -> Result<Self> {
        let of_keys = !for_rows && table.starts().is_some();
        let count = if of_keys { table.no_match() as usize } else { table.rows };
        let reservation = memory.reserve((count + table.rows) * size_of::<u32>())?;
        Ok(Marks { marks: (0..count).map(|_| AtomicU32::new(0)).collect(), of_keys, reservation })
    }

    /// Marks all rows with these keys, apart from the number that stands for no match.
    pub fn add(&self, keys: &[u32], no_match: u32) {
        for key in keys.iter().filter(|key| **key != no_match) {
            self.add_row(*key);
        }
    }

    /// Without looking first, all threads would take the same memory from each other all the time.
    pub fn add_row(&self, row: u32) {
        let mark = &self.marks[row as usize];
        if mark.load(Relaxed) == 0 {
            mark.store(1, Relaxed);
        }
    }

    fn has(&self, row: u32) -> bool {
        self.marks[row as usize].load(Relaxed) == 1
    }

    /// For each row of the table, 1 if it's marked and 0 if it isn't.
    fn of_rows(&self, table: &StoredTable) -> Vec<u32> {
        let marks = |key: &AtomicU32| key.load(Relaxed);
        match table.starts().filter(|_| self.of_keys) {
            None => self.marks.iter().map(marks).collect(),
            Some(starts) => {
                let mut rows = vec![0; table.rows];
                for (key, _) in self.marks.iter().enumerate().filter(|(_, mark)| marks(mark) == 1) {
                    rows[starts[key] as usize..starts[key + 1] as usize].fill(1);
                }
                rows
            }
        }
    }

    /// The same as a column of the table, and how many rows are marked.
    pub fn column(&self, table: &StoredTable) -> (StoredColumn, usize) {
        let marks = self.of_rows(table);
        (StoredColumn::of_marks(&marks), marks.iter().sum::<u32>() as usize)
    }

    /// The rows without a mark.
    pub fn missing(&self, table: &StoredTable) -> Vec<u32> {
        self.of_rows(table).into_iter().enumerate().filter(|(_, mark)| *mark == 0).map(|(row, _)| row as u32).collect()
    }
}

/// Splits rows that have to be added into tasks for the threads.
pub fn parts(rows: usize) -> impl ExactSizeIterator<Item = Range<usize>> {
    const PART: usize = 32 * BATCH;
    (0..rows.div_ceil(PART)).map(move |i| i * PART..((i + 1) * PART).min(rows))
}

/// What all threads that read the other table share.
pub struct Marking<'a> {
    pub table: &'a StoredTable<'a>,
    /// The position of the matches in the scan.
    pub matches: usize,
    pub check: Option<Check<'a>>,
    pub marks: &'a Marks<'a>,
}

impl Marking<'_> {
    /// What is needed after all filters, by its position in the scan.
    pub fn reads(&self) -> Vec<usize> {
        [self.matches].into_iter().chain(self.check.iter().flat_map(|check| check.reads())).collect()
    }
}

pub struct Worker<'a> {
    shared: &'a Marking<'a>,
    batch: Batch<'a>,
    checker: Option<Checker<'a>>,
    /// The rows that may match, and their keys. Then the pairs of them.
    rows: Vec<u32>,
    keys: Vec<u32>,
    matches: Matches,
    pairs: Combinations,
    left: Vec<u32>,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Marking<'a>, batch: Batch<'a>) -> Self {
        let pairs = Combinations { rows: vec![vec![]], ..Combinations::default() };
        Worker { shared, batch, checker: shared.check.as_ref().map(Checker::new), rows: vec![], keys: vec![], matches: Matches::default(), pairs, left: vec![] }
    }

    fn add(&mut self, source: &mut dyn Columns, count: usize) -> Result<()> {
        let Marking { table, matches, marks, .. } = self.shared;
        let keys = self.batch.column(source, *matches)?.values.cast::<u32>();
        let keys = unsafe { from_raw_parts(keys, count) };
        if self.checker.is_none() {
            marks.add(keys, u32::MAX);
            return Ok(());
        }
        // Without those whose rows are all marked. They are often the same ones again.
        self.rows.clear();
        self.keys.clear();
        let rows_of = |key: u32| table.starts().map_or(key..key + 1, |starts| starts[key as usize]..starts[key as usize + 1]);
        for (row, key) in keys.iter().enumerate().filter(|(_, key)| !rows_of(**key).all(|row| marks.has(row))) {
            self.rows.push(row as u32);
            self.keys.push(*key);
        }
        let mut checker = self.checker.take().expect("there's something to check");
        let mut scanned = Combinations { count: self.rows.len(), scanned: Some(std::mem::take(&mut self.rows)), rows: vec![vec![]], without_scanned: false };
        let (keys, starts) = checker.candidates(&mut |position| self.batch.column(source, position), &scanned, &self.keys)?;
        let (keys, starts) = (keys.to_vec(), starts.map(|starts| starts.to_vec()));
        self.checker = Some(checker);
        self.rows = scanned.scanned.take().expect("it was there just now");
        match &starts {
            None => {
                let rows = std::mem::take(&mut self.rows);
                self.check(source, &rows, &keys)?;
                self.rows = rows;
            }
            Some(starts) => {
                self.matches.start(&keys, starts);
                while self.matches.next(&keys, starts) {
                    let Matches { copies, rows, .. } = &mut self.matches;
                    let own: Vec<u32> = copies.iter().map(|copy| self.rows[*copy as usize]).collect();
                    let rows = std::mem::take(rows);
                    self.check(source, &own, &rows)?;
                    self.matches.rows = rows;
                }
            }
        }
        Ok(())
    }

    /// Marks the rows of all pairs that pass. `rows` are those of the scan, and `stored` those of the table.
    fn check(&mut self, source: &mut dyn Columns, rows: &[u32], stored: &[u32]) -> Result<()> {
        let Worker { shared: Marking { marks, .. }, batch, checker, pairs, left, .. } = self;
        left.clear();
        left.extend((0..rows.len() as u32).filter(|i| !marks.has(stored[*i as usize])));
        if left.is_empty() {
            return Ok(());
        }
        pairs.count = left.len();
        let scanned = pairs.scanned.get_or_insert_default();
        scanned.clear();
        scanned.extend(left.iter().map(|i| rows[*i as usize]));
        pairs.rows[0].clear();
        pairs.rows[0].extend(left.iter().map(|i| stored[*i as usize]));
        let checker = checker.as_mut().expect("otherwise, there's nothing to check");
        for passed in checker.run(&mut |position| batch.column(source, position), pairs)? {
            marks.add_row(pairs.rows[0][*passed as usize]);
        }
        Ok(())
    }
}

impl Sink for Worker<'_> {
    unsafe fn batch(&mut self, columns: &mut dyn Columns, rows: usize) -> Result<()> {
        let left = unsafe { self.batch.start(columns, rows, &NO_STATE)? };
        if left > 0 {
            self.add(columns, left)?;
        }
        self.batch.end(left);
        Ok(())
    }
}
