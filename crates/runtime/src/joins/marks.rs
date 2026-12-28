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
use compiler::Bounds;
use std::{
    ops::Range,
    slice::from_raw_parts,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

/// Which rows of a table have a match.
pub struct Marks<'m> {
    marks: Vec<AtomicU32>,
    kind: Kind,
    /// If rows are marked one by one, the first one of each key that may not be marked yet, or the end of the key.
    next: Vec<AtomicU32>,
    /// Also for a number for each row, once all marks are there.
    pub reservation: Reservation<'m>,
}

/// What the marks are.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// 1 for each key with a match, if that's enough for all rows with that key.
    Keys,
    /// 1 for each row with a match.
    Rows,
    /// If all rows in some ranges have a match: for each row, where the longest range that starts there ends. So it doesn't matter how
    /// many rows are in them.
    Ranges,
}

impl<'m> Marks<'m> {
    /// `check` is what a row and a match need apart from having the same key.
    pub fn new(table: &StoredTable, check: Option<&Check>, memory: &'m QueryMemory) -> Result<Self> {
        let kind = match (check, table.starts()) {
            (None, Some(_)) => Kind::Keys,
            (Some(check), _) if !check.has_gaps() => Kind::Ranges,
            _ => Kind::Rows,
        };
        let count = if kind == Kind::Keys { table.no_match() as usize } else { table.rows };
        let starts = table.starts().filter(|_| kind == Kind::Rows).map_or(&[][..], |starts| &starts[..table.no_match() as usize]);
        let reservation = memory.reserve((count + starts.len() + table.rows) * size_of::<u32>())?;
        let next = starts.iter().map(|start| AtomicU32::new(*start)).collect();
        Ok(Marks { marks: (0..count).map(|_| AtomicU32::new(0)).collect(), kind, next, reservation })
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

    /// Marks a key, and returns whether it's the first time. All rows have to have a match.
    pub fn is_first(&self, key: u32) -> bool {
        let mark = &self.marks[key as usize];
        mark.load(Relaxed) == 0 && mark.swap(1, Relaxed) == 0
    }

    /// Marks all rows in a range.
    pub fn add_range(&self, start: u32, end: u32) {
        if start < end && self.marks[start as usize].load(Relaxed) < end {
            self.marks[start as usize].fetch_max(end, Relaxed);
        }
    }

    fn has(&self, row: u32) -> bool {
        self.marks[row as usize].load(Relaxed) == 1
    }

    /// Whether all rows with a key are marked.
    fn has_all(&self, key: u32, starts: Option<&[u32]>) -> bool {
        let Some(starts) = starts else { return self.has(key) };
        let (next, end) = (&self.next[key as usize], starts[key as usize + 1]);
        let before = next.load(Relaxed);
        let first = (before..end).find(|row| !self.has(*row)).unwrap_or(end);
        if first > before {
            next.fetch_max(first, Relaxed);
        }
        first == end
    }

    /// For each row of the table, 1 if it's marked and 0 if it isn't.
    fn of_rows(&self, table: &StoredTable) -> Vec<u32> {
        let marks = self.marks.iter().map(|mark| mark.load(Relaxed));
        match self.kind {
            Kind::Rows => marks.collect(),
            Kind::Keys => {
                let (mut rows, starts) = (vec![0; table.rows], table.starts().expect("otherwise, there's a mark for each row"));
                for (key, _) in marks.enumerate().filter(|(_, mark)| *mark == 1) {
                    rows[starts[key] as usize..starts[key + 1] as usize].fill(1);
                }
                rows
            }
            Kind::Ranges => {
                let mut last_end = 0;
                let is_inside = |(row, end): (usize, u32)| {
                    last_end = end.max(last_end);
                    (row < last_end as usize) as u32
                };
                marks.enumerate().map(is_inside).collect()
            }
        }
    }

    /// The same as a column of the table, and how many rows are marked.
    pub fn column(&self, table: &StoredTable) -> (StoredColumn, usize) {
        let marks = self.of_rows(table);
        (StoredColumn::of_numbers(&marks, Bounds::new(0, 1)), marks.iter().sum::<u32>() as usize)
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
    passed_rows: Vec<u32>,
}

impl<'a> Worker<'a> {
    pub fn new(shared: &'a Marking<'a>, batch: Batch<'a>) -> Self {
        let pairs = Combinations { rows: vec![vec![]], ..Combinations::default() };
        Worker { shared, batch, checker: shared.check.as_ref().map(Checker::new), rows: vec![], keys: vec![], matches: Matches::default(), pairs, left: vec![], passed_rows: vec![] }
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
        for (row, key) in keys.iter().enumerate().filter(|(_, key)| marks.kind == Kind::Ranges || !marks.has_all(**key, table.starts())) {
            self.rows.push(row as u32);
            self.keys.push(*key);
        }
        let mut checker = self.checker.take().expect("there's something to check");
        let mut scanned = Combinations { count: self.rows.len(), scanned: Some(std::mem::take(&mut self.rows)), rows: vec![vec![]], without_scanned: false };
        let own_keys = std::mem::take(&mut self.keys);
        let in_range = checker.candidates(&mut |position| self.batch.column(source, position), &scanned, &own_keys)?;
        let (keys, starts) = in_range.as_ref().map_or((&own_keys[..], table.starts()), |found| (&found.keys[..], Some(&found.starts[..])));
        self.checker = Some(checker);
        self.rows = scanned.scanned.take().expect("it was there just now");
        match starts {
            None => {
                let rows = std::mem::take(&mut self.rows);
                self.check(source, &rows, keys)?;
                self.rows = rows;
            }
            Some(starts) if marks.kind == Kind::Ranges => {
                keys.iter().for_each(|key| marks.add_range(starts[*key as usize], starts[*key as usize + 1]));
            }
            Some(starts) => {
                self.matches.start(keys, starts);
                while self.checker.as_mut().expect("there's something to check").next(&mut self.matches, keys, starts, |_| false) {
                    let Matches { copies, rows, .. } = &mut self.matches;
                    let own: Vec<u32> = copies.iter().map(|copy| self.rows[*copy as usize]).collect();
                    let rows = std::mem::take(rows);
                    self.check(source, &own, &rows)?;
                    self.matches.rows = rows;
                }
            }
        }
        self.keys = own_keys;
        Ok(())
    }

    /// Marks the rows of all pairs that pass. `rows` are those of the scan, and `stored` those of the table.
    fn check(&mut self, source: &mut dyn Columns, rows: &[u32], stored: &[u32]) -> Result<()> {
        let Worker { shared: Marking { marks, .. }, batch, checker, pairs, left, passed_rows, .. } = self;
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
        passed_rows.clear();
        for passed in checker.run(&mut |position| batch.column(source, position), pairs)? {
            let row = pairs.rows[0][*passed as usize];
            marks.add_row(row);
            passed_rows.push(row);
        }
        passed_rows.iter().for_each(|row| checker.remove(*row));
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
