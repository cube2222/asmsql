//! A table of which only some rows are needed, and it's known which ones: the best row of each group, see [`Origin::Chosen`](compiler::Origin::Chosen). Nothing is
//! read for the parts of the table that don't have any of them. The others are read like after a filter, only that nobody has to look at any column for that.

use crate::{
    Result, Table,
    batch::{Columns, Picked},
    file_table::{Contents, FileTable},
    sink::{BATCH, Sink},
};
use compiler::{ColumnBatch, ColumnType, Facts, PLACES_IN_MORSEL, PipelineColumn, ROWS_PER_STEP};
use std::{ops::Range, sync::{Arc, atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed}}};

pub struct ChosenTable {
    /// Where the rows are from. It isn't made of others.
    pub table: Arc<Table>,
    pub rows: ChosenRows,
}

impl ChosenTable {
    /// See [`ChosenRows::new`].
    pub fn new(table: Arc<Table>, places: &[&[[u8; 8]]], threads: usize) -> Self {
        let rows = match &*table {
            Table::Memory(table) => ChosenRows::new(places, table.morsels(None, 1).map(|(_, rows)| rows.len()), threads),
            Table::Files(FileTable { contents: Contents::Parquet(table), .. }) => ChosenRows::new(places, table.sizes(), threads),
            _ => unreachable!("only these can be read again fast enough"),
        };
        ChosenTable { table, rows }
    }

    pub fn facts(&self) -> Facts {
        let facts = self.table.facts();
        Facts { most_rows: self.rows.count.min(facts.most_rows), estimated_rows: compiler::Estimate(self.rows.count), ..facts }
    }
}

/// The rows of a table that are needed.
pub struct ChosenRows {
    count: usize,
    /// A bit for each row of the table. Those of a morsel start at one of these words, and after the last one, there's the end.
    bits: Vec<AtomicU64>,
    starts: Vec<usize>,
}

/// With fewer rows, other threads would take longer to start than what they save.
const MANY: usize = 100_000;

impl ChosenRows {
    /// `places` are the [places](compiler::ExprKind::Place) of different rows in several pieces, in any order. `morsels` says how many rows each morsel has.
    pub fn new(places: &[&[[u8; 8]]], morsels: impl Iterator<Item = usize>, threads: usize) -> Self {
        let mut starts = vec![0];
        morsels.for_each(|rows| starts.push(starts[starts.len() - 1] + rows.div_ceil(64)));
        let bits: Vec<AtomicU64> = (0..starts[starts.len() - 1]).map(|_| AtomicU64::new(0)).collect();
        let count = places.iter().map(|places| places.len()).sum();
        let next = AtomicUsize::new(0);
        let set = || while let Some(places) = places.get(next.fetch_add(1, Relaxed)) {
            for place in places.iter().map(|place| u64::from_le_bytes(*place)) {
                let (morsel, row) = ((place >> PLACES_IN_MORSEL) as usize, (place & ((1 << PLACES_IN_MORSEL) - 1)) as usize);
                bits[starts[morsel] + row / 64].fetch_or(1 << (row % 64), Relaxed);
            }
        };
        std::thread::scope(|scope| {
            let others = if count < MANY { 0 } else { threads.min(places.len()) - 1 };
            (0..others).for_each(|_| _ = scope.spawn(set));
            set();
        });
        ChosenRows { count, bits, starts }
    }

    /// Of morsels that come right after each other. All but the last one of these have whole words.
    fn bits(&self, morsels: Range<usize>) -> &[AtomicU64] {
        &self.bits[self.starts[morsels.start]..self.starts[morsels.end]]
    }

    /// Whether anything of these morsels is needed.
    pub fn has_any(&self, morsels: Range<usize>) -> bool {
        self.bits(morsels).iter().any(|word| word.load(Relaxed) != 0)
    }

    /// The parts of some morsels with chosen rows, and with few others in between. They start at whole words. `rows` is how many there are in total.
    pub fn stretches(&self, morsels: Range<usize>, rows: usize) -> impl Iterator<Item = Range<usize>> {
        /// Nothing is gained from skipping fewer words than this, because pages have thousands of rows.
        const FEWEST: usize = 16;
        let bits = self.bits(morsels);
        let mut words = (0..bits.len()).filter(|word| bits[*word].load(Relaxed) != 0).peekable();
        std::iter::from_fn(move || {
            let start = words.next()?;
            let mut end = start + 1;
            while let Some(word) = words.next_if(|word| *word < end + FEWEST) {
                end = word + 1;
            }
            Some(64 * start..rows.min(64 * end))
        })
    }

    /// `columns` are those of the scan.
    pub fn of_morsels<'a>(&'a self, morsels: Range<usize>, columns: &'a [PipelineColumn]) -> OfMorsel<'a> {
        OfMorsel { bits: self.bits(morsels), rows: vec![], columns, picked: columns.iter().map(|_| Picked::default()).collect() }
    }
}

/// Those of some morsels, while they're read.
pub struct OfMorsel<'a> {
    bits: &'a [AtomicU64],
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
    pub unsafe fn batch(&mut self, place: Range<usize>, columns: &mut dyn Columns, sink: &mut dyn Sink) -> Result<()> {
        debug_assert!(place.start.is_multiple_of(64) && place.len() <= BATCH);
        self.rows.clear();
        let words = self.bits.iter().enumerate().take(place.end.div_ceil(64)).skip(place.start / 64);
        for (number, word) in words {
            let (first, mut word) = (number * 64 - place.start, word.load(Relaxed));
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

    fn places(&mut self, rows: Option<&[u32]>, places: &mut Vec<i64>) {
        match rows {
            None => self.columns.places(Some(self.rows), places),
            Some(rows) => {
                self.some.clear();
                self.some.extend(rows.iter().map(|row| self.rows[*row as usize]));
                self.columns.places(Some(&self.some), places);
            }
        }
    }

    fn has_list_values(&self, _: usize) -> bool {
        // These would be the ones of all rows.
        false
    }
}
