//! A table of which only some rows are needed, and it's known which ones: the best row of each group, see [`Origin::Chosen`](compiler::Origin::Chosen). Nothing is
//! read for the parts of the table that don't have any of them. The others are read like after a filter, only that nobody has to look at any column for that.

use crate::{
    Result, Table,
    batch::{Columns, ListValues, Picked},
    sink::{BATCH, Sink},
};
use compiler::{ColumnBatch, ColumnType, Facts, PLACES_IN_MORSEL, PipelineColumn, ROWS_PER_STEP};
use std::{collections::HashMap, ops::Range, sync::Arc};

pub struct ChosenTable {
    /// Where the rows are from. It isn't made of others.
    pub table: Arc<Table>,
    pub rows: ChosenRows,
}

impl ChosenTable {
    pub fn facts(&self) -> Facts {
        let facts = self.table.facts();
        Facts { most_rows: self.rows.count.min(facts.most_rows), estimated_rows: compiler::Estimate(self.rows.count), ..facts }
    }
}

/// The rows of a table that are needed.
pub struct ChosenRows {
    count: usize,
    /// For each morsel that has some, a bit for each of its rows, up to the last one that's needed.
    morsels: HashMap<usize, Vec<u64>>,
}

impl ChosenRows {
    /// Takes the [places](compiler::ExprKind::Place) of different rows, in any order.
    pub fn new(places: impl Iterator<Item = u64>) -> Self {
        let mut rows = ChosenRows { count: 0, morsels: HashMap::new() };
        for place in places {
            let (morsel, row) = ((place >> PLACES_IN_MORSEL) as usize, (place & ((1 << PLACES_IN_MORSEL) - 1)) as usize);
            let bits = rows.morsels.entry(morsel).or_default();
            if bits.len() <= row / 64 {
                bits.resize((row / 64 + 1).next_power_of_two(), 0);
            }
            bits[row / 64] |= 1 << (row % 64);
            rows.count += 1;
        }
        rows
    }

    pub fn count(&self) -> usize {
        self.count
    }

    /// Whether anything of a morsel is needed.
    pub fn has_any(&self, morsel: usize) -> bool {
        self.morsels.contains_key(&morsel)
    }

    /// `columns` are those of the scan.
    pub fn of_morsel<'a>(&'a self, morsel: usize, columns: &'a [PipelineColumn]) -> OfMorsel<'a> {
        OfMorsel { bits: self.morsels.get(&morsel).map_or(&[], |bits| bits), rows: vec![], columns, picked: columns.iter().map(|_| Picked::default()).collect() }
    }
}

/// Those of a single morsel, while it's read.
pub struct OfMorsel<'a> {
    bits: &'a [u64],
    /// Their numbers in the current batch, followed by some zeros.
    rows: Vec<u32>,
    columns: &'a [PipelineColumn],
    picked: Vec<Picked>,
}

impl OfMorsel<'_> {
    /// Passes the ones among these rows on, which start at a multiple of 64.
    ///
    /// # Safety
    /// See [`Sink::batch`].
    pub unsafe fn batch(&mut self, place: Range<usize>, columns: &mut dyn Columns, sink: &mut impl Sink) -> Result<()> {
        debug_assert!(place.start.is_multiple_of(64) && place.len() <= BATCH);
        self.rows.clear();
        let words = self.bits.iter().enumerate().take(place.end.div_ceil(64)).skip(place.start / 64);
        for (number, word) in words {
            let (first, mut word) = (number * 64 - place.start, *word);
            while word != 0 {
                self.rows.push((first + word.trailing_zeros() as usize) as u32);
                word &= word - 1;
            }
        }
        let count = self.rows.len();
        if count == place.len() {
            return unsafe { sink.batch(columns, count) };
        }
        if count == 0 {
            return Ok(());
        }
        self.rows.extend([0; ROWS_PER_STEP]);
        self.rows.truncate(count);
        unsafe { sink.batch(&mut ChosenBatch { columns, types: self.columns, rows: &self.rows, picked: &mut self.picked, some: vec![] }, count) }
    }
}

/// Some rows of a batch, as a batch where that's all there is.
struct ChosenBatch<'a> {
    columns: &'a mut dyn Columns,
    types: &'a [PipelineColumn],
    rows: &'a [u32],
    picked: &'a mut [Picked],
    some: Vec<u32>,
}

impl Columns for ChosenBatch<'_> {
    fn all(&mut self, column: usize) -> Result<ColumnBatch> {
        // No other column needs any of the other rows.
        if let Some(some) = self.columns.some(column, self.rows, true)? {
            return Ok(some);
        }
        let ty: ColumnType = self.types[column].ty;
        let all = self.columns.all(column)?;
        Ok(self.picked[column].pick(all, ty, self.rows))
    }

    fn can_read_all(&mut self) -> bool {
        self.columns.can_read_all()
    }

    fn some(&mut self, column: usize, rows: &[u32], are_last: bool) -> Result<Option<ColumnBatch>> {
        self.some.clear();
        self.some.extend(rows.iter().map(|row| self.rows[*row as usize]));
        self.some.extend([0; ROWS_PER_STEP]);
        self.some.truncate(rows.len());
        self.columns.some(column, &self.some, are_last)
    }

    fn list_values(&mut self, _: usize, _: Option<&mut [u32]>) -> Result<Option<ListValues>> {
        // These would be the ones of all rows.
        Ok(None)
    }
}
