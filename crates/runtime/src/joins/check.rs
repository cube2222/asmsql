//! Conditions about a row and its match in another table, apart from their keys. See [`PairFilter`].

use super::{Stored, joined::{Combinations, JoinedBatch, Matches, Sources}};
use crate::{
    Result,
    batch::{Batch, Filtering, Filters, Picked, TextKernels},
    limit::QueryMemory,
    sink::{BATCH, NO_STATE},
};
use compiler::{ColumnBatch, PairFilter, PipelineColumn, Scan};

/// What all threads share.
pub struct Check<'a> {
    filters: Filters<'a>,
    columns: &'a [PipelineColumn],
    sources: Sources<'a>,
    /// The number of tables that have rows.
    tables: usize,
}

impl<'a> Check<'a> {
    /// `scan` is the one that the rows are from, and `tables` are those that their matches are from.
    pub fn new(pairs: &'a PairFilter, scan: &Scan, tables: &[usize], stored: &Stored, memory: &'a QueryMemory) -> Result<Self> {
        let columns = &pairs.scan.columns[..];
        let sources = Sources::new(&pairs.sources, &TextKernels::new(columns), scan.columns.len(), tables, stored, memory)?;
        let filters = Filters::with_lookups(&pairs.scan, vec![], &[], [], Filtering::First);
        Ok(Check { filters, columns, sources, tables: tables.len() })
    }

    /// What is needed of the scan, by its position.
    pub fn reads(&self) -> impl Iterator<Item = usize> {
        self.sources.reads()
    }
}

/// What a thread needs for that.
pub struct Checker<'a> {
    check: &'a Check<'a>,
    batch: Batch<'a>,
    picked: Vec<Picked>,
    positions: Vec<u32>,
    /// All of them.
    every: Vec<u32>,
    /// For rows that are looked up.
    pairs: Combinations,
    matches: Matches,
    /// Whether each of these has a match.
    has_match: Vec<bool>,
}

impl<'a> Checker<'a> {
    pub fn new(check: &'a Check<'a>) -> Self {
        let picked = (0..check.sources.len()).map(|_| Picked::default()).collect();
        let pairs = Combinations { rows: vec![vec![]; check.tables], ..Combinations::default() };
        Checker { check, batch: Batch::new(&check.filters, check.columns), picked, positions: vec![], every: vec![], pairs, matches: Matches::default(), has_match: vec![] }
    }

    /// Returns which of these rows pass, by their positions.
    pub fn run(&mut self, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &Combinations) -> Result<&[u32]> {
        let Checker { check, batch, picked, positions, every, .. } = self;
        let mut joined = JoinedBatch { sources: &check.sources, scan, rows, picked, positions };
        let left = unsafe { batch.start(&mut joined, rows.count, &NO_STATE)? };
        batch.end(left);
        if left == rows.count {
            if every.len() < BATCH {
                *every = (0..BATCH as u32).collect();
            }
            return Ok(&every[..left]);
        }
        Ok(batch.left_rows().map_or(&[], |rows| &rows[..left]))
    }

    /// Finds out which rows have a match that passes. Each one has a position in the scan, and the number of the key that it matches in a
    /// stored table. `starts` says where the rows of each key are, unless they all have one row with the same number.
    pub fn any(&mut self, scan: &mut dyn FnMut(usize) -> Result<ColumnBatch>, rows: &[u32], keys: &[u32], starts: Option<&[u32]>) -> Result<&[bool]> {
        let (mut pairs, mut matches, mut has_match) = (std::mem::take(&mut self.pairs), std::mem::take(&mut self.matches), std::mem::take(&mut self.has_match));
        has_match.clear();
        has_match.resize(rows.len(), false);
        // Often, the first row with the key already is a match.
        let mut check = |checker: &mut Self, count: usize, copies: Option<&[u32]>, of_table: &mut dyn FnMut(&mut Vec<u32>), has_match: &mut [bool]| {
            let copy = |i: usize| copies.map_or(i, |copies| copies[i] as usize);
            pairs.count = count;
            let scanned = pairs.scanned.get_or_insert_default();
            scanned.clear();
            scanned.extend((0..count).map(|i| rows[copy(i)]));
            of_table(&mut pairs.rows[0]);
            for passed in checker.run(scan, &pairs)? {
                has_match[copy(*passed as usize)] = true;
            }
            Ok::<_, crate::Error>(())
        };
        let row = |key: u32| starts.map_or(key, |starts| starts[key as usize]);
        let mut first = |list: &mut Vec<u32>| {
            list.clear();
            list.extend(keys.iter().map(|key| row(*key)));
        };
        check(self, rows.len(), None, &mut first, &mut has_match)?;
        if let Some(starts) = starts {
            matches.start(keys, starts);
            matches.skip(keys, starts, |i| has_match[i]);
            while matches.next(keys, starts) {
                let Matches { copies, rows, .. } = &mut matches;
                check(self, copies.len(), Some(copies), &mut |list| std::mem::swap(list, rows), &mut has_match)?;
                matches.skip(keys, starts, |i| has_match[i]);
            }
        }
        (self.pairs, self.matches, self.has_match) = (pairs, matches, has_match);
        Ok(&self.has_match)
    }
}

